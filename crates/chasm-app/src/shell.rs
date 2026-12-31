//! The main window: connection banner, sidebar, the selected worktree's
//! tab strip and its selected tab's panes.
//!
//! What is selected comes from chasmd's `Workspace` topic: a click asks
//! chasmd to select, and the window follows once it has. The one exception
//! is an agent or shell outside every worktree, which no tab can show: it
//! shows in the main area by itself until something else is selected.

#[cfg(test)]
mod approval_tests;
mod archive;
#[cfg(test)]
mod archive_row_tests;
mod automation_commands;
mod automation_draft;
pub(crate) mod automation_editor;
mod automation_runs;
mod automation_tree;
mod automations;
#[cfg(test)]
mod automations_tests;
mod banners;
pub(crate) mod browser;
mod changes_split;
mod chosen;
#[cfg(test)]
mod chosen_tests;
mod command_popup;
mod commands;
#[cfg(test)]
mod compact_tests;
mod config_banner;
mod context_menu;
#[cfg(test)]
mod covered_keys_tests;
mod crash_banner;
mod debug_info;
#[cfg(target_os = "linux")]
mod desktop;
mod device;
mod diagnostics;
mod dimmed;
#[cfg(test)]
mod dimmed_tests;
#[cfg(test)]
mod ease_tests;
mod edit;
mod link_diff;
pub(crate) use automation_draft::Draft as AutomationDraft;
pub(crate) use device::{
    DeviceMark, Kind as DeviceKind, has_devices, init_replace as init_replace_device,
};
use device::{ReplaceDevice, ReplaceEvent};
pub(crate) use relaunch::{leave_typed, typed_in};
#[cfg(test)]
mod closing_tests;
#[cfg(test)]
mod comments_recipient_tests;
mod former;
mod found;
mod github;
#[cfg(test)]
mod heading_click_tests;
#[cfg(test)]
mod heading_tag_tests;
mod keys;
#[cfg(test)]
mod last_command_tests;
mod launch;
mod launch_logo;
mod leaving;
mod left_line;
#[cfg(test)]
mod machines_tests;
mod marks;
#[cfg(test)]
mod menu_bar_tests;
#[cfg(test)]
mod menu_command_tests;
mod menu_commands;
pub(crate) mod merge;
mod moving;
mod multi_sidebar;
mod navigation;
mod open_branch;
mod open_close;
mod open_file;
#[cfg(test)]
mod open_file_tests;
mod open_links;
mod opening;
#[cfg(test)]
mod opening_tests;
mod past_sessions;
mod peers;
mod popup;
mod port_links;
mod prefix_mode;
mod processes;
mod profiles;
#[cfg(test)]
mod project_icon_tests;
mod projects;
mod read_along;
mod rebase;
#[cfg(test)]
mod redraw_tests;
mod relaunch;
mod rename;
#[cfg(test)]
mod reopen_tests;
mod reopening;
mod replay;
mod run_command;
#[cfg(test)]
mod run_command_tests;
mod search_files;
#[cfg(test)]
mod search_files_tests;
mod server_ports;
mod session_commands;
mod setup;
mod side_chat;
mod sidebar_toggle;
#[cfg(not(test))]
mod sidebar_view;
#[cfg(test)]
pub(crate) mod sidebar_view;
mod snooze_time;
mod split;
mod start_page;
mod status_items;
#[cfg(test)]
mod subagent_tests;
mod support;
pub(crate) mod terminal_links;
mod terminal_to_chat;
mod themes;
mod toasts;
mod underway;
#[cfg(test)]
mod unread_worktrees_tests;
mod update_main;
mod usage;
#[cfg(test)]
mod view_file_tests;
#[cfg(test)]
mod watch_tests;
mod web_links;
#[cfg(test)]
mod worker_row_tests;
mod worktree_log;
#[cfg(test)]
mod worktree_tests;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use chasm_client::View;
use chasm_client::terminal::Status;
use chasm_config::Ui;
use chasm_core::channel::ChannelPaths;
use chasm_editor::Editor;
use chasm_model::{ActionId, Harness, ItemId, PaneId, RunSeq, SessionId, TerminalId, WindowId};
use chasm_protocol::layout::{Binding, LayoutAction, LayoutRev, PlaceResource, Placement};
use chasm_protocol::{
    ActResult, Action, Created, DaemonPhase, HistoryHit, Interaction, Key, ProjectId, ProjectKind,
    Rejection, Row, TerminalLifecycle, Topic, WorktreeRef,
};
use chasm_terminal_view::{TerminalPane, TerminalPaneEvent};
use chasm_ui::tip::Beside as _;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, EntityId, FocusHandle,
    Focusable, KeyBinding, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, Pixels, Point, Render, SharedString, StyleRefinement, Subscription, Task,
    WeakEntity, Window, actions, div, prelude::*, px, relative,
};

use crate::actions::Actions;
use crate::actions::draft::describe;
use crate::actions::focus::FocusOp;
use crate::chat::launch::Prefill;
use crate::chat::{self, ChatView, NoComposer, ReferInChat, Referred, ShowGitReference};
use crate::chooser::Opens;
use crate::cleanup::{Cleanup, CleanupEvent};
use crate::close_project::{CloseEvent, CloseProject};
use crate::history::delete::{DeleteEvent, DeleteHistory};
use crate::hosts::{HostChange, HostHandle, HostId, HostRegistry, HostStatus, Hosted};
use crate::icons::{Icon, Spinners, forget_spin_scope, icon, spin_scope};
use crate::keymap::Keymap;
use crate::menu_bar::{Command, SessionCommand};
use crate::prefix::{self, ArmPrefix, Held, Prefix, Run};
use crate::rebase_busy::{RebaseBusy, RebaseBusyEvent};
use crate::remove_worktree::{
    MergeFirst, RecentlyRemoved, RemoveEvent, RemoveWorktree, RestoreEvent,
};
use crate::sidebar::close::Closing;
use crate::sidebar::folds::Folds;
use crate::sidebar::menu::{self, MenuTarget};
use crate::sidebar::model::{AgentRow, ShellRow};
use crate::sidebar::peek::{self, HoverPeek};
use crate::sidebar::traversal;
use crate::sidebar::worktree_hover::WorktreeHover;
use crate::sidebar::{self, Mark, SidebarEvent, SidebarModel};
use crate::status_bar::{self, StatusBar};
use crate::style;
use crate::style::Typed as _;
use crate::sync::{Acked, AttentionEdge, AttentionEdges, Lease, SyncHub};
use crate::tabs::{self, CancelRename, CommitRename, TabEvent};
use crate::text_size::{self, TerminalSize, TextSize};
use crate::titlebar;
use crate::visits::{self, Resume, Visits};
use crate::workspace::{self, AgentIntent, LayoutOps, Outcome, Overlay, Place, Selection};
use automation_editor::{DiscardChanges, DiscardEvent};
#[cfg(target_os = "linux")]
pub(crate) use desktop::init as init_desktop;
use marks::Seen;
use opening::{ChatAhead, Spot};
use rename::{RenameTarget, Renaming};
use sidebar_view::{ActionsShown, Peekable, SidebarView};
use toasts::{ToastAction, ToastStack};

pub(crate) use crate::desktop::reveal;
pub(crate) use crate::link_policy;
pub(crate) use crate::window::edge;

actions!(
    shell,
    [Quit, RestartApp, TextLarger, TextSmaller, TextReset]
);

/// Binds the window's keys the config doesn't set: quitting and
/// restarting here, and the keys the armed prefix leaves to itself. A
/// config key on [`crate::keymap::RESTART_KEY`] binds in a context, so it
/// wins.
pub fn bind_static(cx: &mut App) {
    use chasm_config::QUIT_KEY as QUIT;
    browser::bind_keys(cx);
    device::bind_keys(cx);
    start_page::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new(QUIT, Quit, None),
        KeyBinding::new(crate::keymap::RESTART_KEY, RestartApp, None),
    ]);
    // The macOS editor binds undo outside every context; elsewhere the
    // shell does, but not over a terminal or a page, which take the key.
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([KeyBinding::new(
        "ctrl-z",
        chasm_editor::Undo,
        Some(&format!(
            "Shell && !{} && !{}",
            chasm_terminal_view::KEY_CONTEXT,
            browser::PAGE_CONTEXT
        )),
    )]);
    prefix::bind_keys(
        chasm_editor::by_platform!(
            &[QUIT, "cmd-z", "cmd-shift-z"],
            &[QUIT, crate::keymap::RESTART_KEY, "ctrl-z"]
        ),
        cx,
    );
}

/// Binds the browser pane's own keys, but none `taken` by the config, nor
/// its history keys where the config's `own` file binds them.
pub fn bind_browser_keys(taken: impl Fn(&str) -> bool, own: impl Fn(&str) -> bool, cx: &mut App) {
    browser::bind_page_keys(taken, own, cx)
}

/// Binds every key of the window: the built-in ones until chasmd publishes
/// the config, which [`crate::keymap::apply`] binds again.
pub fn init(cx: &mut App) {
    crate::keymap::apply(&Keymap::default(), cx);
    cx.set_global(crate::chat::device_call::DeviceMoments(device::then));
}

/// A shell's live view, kept while the shell is listed so switching back
/// to it keeps its screen, scrollback and connection.
struct Mounted {
    run: RunSeq,
    pane: Entity<TerminalPane>,
    _events: Subscription,
    /// A popup's: follows its pane so the popup ends when its shell does.
    _observe: Option<Subscription>,
}

/// What the banner says of the last thing that failed or was refused,
/// until dismissed: its text and what its button does. What went as asked
/// is a toast instead.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Notice {
    /// Something failed or was refused.
    Failed(String),
    /// Why the changes panel didn't do something to a branch. It goes as
    /// the panel does the next thing.
    Refused(String),
    /// A rebase stopped at a conflict, left in its worktree, where the
    /// banner offers a terminal.
    RebaseStopped { text: String, worktree: WorktreeRef },
    /// The own commits of a main checkout's branch conflict with those an
    /// update would put below them. Nothing changed; the banner offers an
    /// agent or a terminal there to do it.
    UpdateConflict(update_main::Conflict),
    /// A merge waits for the user to agree to a rebase under an agent at
    /// work; the banner offers the sheet that asks.
    RebaseBusy(merge::BusyMerge),
    /// An update of a main checkout waits for the user to agree to it
    /// under an agent at work.
    UpdateBusy(update_main::BusyUpdate),
}

impl Notice {
    fn into_text(self) -> String {
        match self {
            Notice::Failed(text) | Notice::Refused(text) | Notice::RebaseStopped { text, .. } => {
                text
            }
            Notice::RebaseBusy(asked) => asked.waiting(),
            Notice::UpdateBusy(asked) => asked.waiting(),
            Notice::UpdateConflict(conflict) => conflict.text(),
        }
    }
}

/// Which popup shell a popup shows.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PopupOf {
    /// The worktree's own, or a configured popup's command run over it.
    Worktree(WorktreeRef),
    /// A profile's global popup shell (`terminal.popup_scope: global`):
    /// the shown profile's, or chasmd's active one if the window hasn't
    /// learned which it shows.
    Global(Option<String>),
}

/// The popup shell over the window, shown or waiting for its shell.
struct Popup {
    of: PopupOf,
    /// What had focus when it opened, given back when it hides.
    restore: Option<FocusHandle>,
    /// The selection it opened over.
    over: Option<Selection>,
    /// The shell's run it shows, once it has one.
    shown: Option<(TerminalId, RunSeq)>,
    /// Holds the keys once the command failed, and where there is no
    /// `pane`.
    focus: FocusHandle,
    /// Takes the keys, and keeps what is typed, until the terminal it is
    /// for runs and takes it over.
    pane: Option<Entity<TerminalPane>>,
    /// The shown pane takes focus once.
    focus_pane: bool,
    /// The run that had ended when it opened: it waits for another.
    after: Option<(TerminalId, RunSeq)>,
    /// What a configured popup runs; the popup shell has none.
    command: Option<Box<command_popup::CommandRun>>,
    /// Runs until [`chasm_terminal_view::START_GRACE`] passes with nothing shown; while it
    /// does, the card says nothing about starting.
    start_grace: Option<Task<()>>,
}

/// An `EnsurePopup` waiting for its result.
#[derive(Clone, Copy)]
struct Ensuring {
    action: ActionId,
    /// The run that had ended when it was asked: rows of it, or older
    /// runs of its terminal, aren't the popup it starts.
    after: Option<(TerminalId, RunSeq)>,
}

/// A sheet a menu asked for.
enum PendingSheet {
    /// The picker of a project's branches and pull requests.
    Branches(ProjectId),
    /// The same, to fill in a chat's form of a new worktree, filtered by
    /// what was typed there.
    BranchForForm {
        chat: gpui::WeakEntity<ChatView>,
        project: ProjectId,
        query: String,
    },
    /// The remove sheet, merging the worktree into its base first if
    /// `merge`.
    Remove {
        worktree: WorktreeRef,
        merge: bool,
    },
    RecentlyRemoved(ProjectId),
    Recover(ProjectId, Box<HistoryHit>),
    /// Cleanup of every project's worktrees, one project's, or those
    /// chosen in the sidebar.
    Cleanup(crate::cleanup::Scope),
    /// Deleting a past session from History.
    DeleteHistory(Hosted<Box<HistoryHit>>),
    /// Closing `project`, after saying what that ends.
    CloseProject {
        project: ProjectId,
        plan: Box<chasm_protocol::ProjectClosePlan>,
        name: String,
        ends: Vec<String>,
    },
    /// Asking before the unsaved changes to the automation are dropped.
    DiscardAutomation(crate::workspace::AutomationKey),
    /// Asking before a merge rebases a branch under an agent at work.
    RebaseBusy(merge::BusyMerge),
    /// Asking before the worktree's device is deleted for one of another
    /// kind.
    ReplaceDevice {
        worktree: WorktreeRef,
        old: device::Replaced,
        new: DeviceKind,
    },
    /// The update sheet, or What's new.
    Update(crate::updates::Mode),
    /// Asking before a link opens a folder Chasm doesn't know, `changed`
    /// since the user was last asked.
    OpenFolder {
        checked: Box<open_links::Checked>,
        changed: bool,
    },
    /// Copy a local Git project from This Mac to a remote server.
    CopyFromLocal {
        server_id: crate::hosts::ServerId,
        continuation: Option<Box<crate::transfer::UseCurrentFilesContext>>,
    },
    /// Send current local worktree files to a remote server for a new task.
    UseCurrentFiles {
        server_id: crate::hosts::ServerId,
        prompt: String,
        agent: chasm_protocol::LaunchAgent,
        origin_session: SessionId,
        again: Option<Box<(ProjectId, crate::remote_launch::CurrentFiles)>>,
    },
    /// Resume `Use current files` with a pre-built context (after seed copy).
    UseCurrentFilesDirect {
        context: Box<crate::transfer::UseCurrentFilesContext>,
    },
    /// Bring a remote worktree's changes back into a new local review worktree.
    BringBack {
        worktree: WorktreeRef,
    },
}

/// A session menu open in the window.
/// A job the user asked chasmd to stop, until it answers.
struct StoppingJob {
    id: ActionId,
    pid: i32,
    start_us: u64,
    command: String,
}

struct OpenMenu {
    target: MenuTarget,
    /// Where, in window coordinates.
    at: Point<Pixels>,
    /// When it opened: its snooze times are from then.
    opened: chrono::DateTime<chrono::Local>,
    /// Which opening it is.
    key: usize,
    /// What its items do, as first shown.
    picks: Option<Vec<Option<menu::Pick>>>,
    /// The item it opens on, once back from the menu that item led to.
    start: Option<menu::Pick>,
    /// What is typed in the archived sessions' menu, and what it found.
    search: sidebar::archived::Search,
    /// What is typed as a snooze's time.
    time: snooze_time::Typed,
}

/// How soon what the app knows of a server is written after it changed.
const SAVE_KNOWN: Duration = Duration::from_secs(1);

/// What a chat's header opens the popover for.
enum MenuFor {
    Watch(chasm_protocol::WatchId),
    /// A wake-up, by its ID.
    Wakeup(String),
}

pub struct Shell {
    host: HostHandle,
    actions: Entity<Actions>,
    /// Whether this shell is the host currently shown in the window.
    active_host: bool,
    browsers: HashMap<SessionId, Entity<browser::Browser>>,
    browser_owner: Option<SessionId>,
    /// What the last window had beside a chat, until that chat shows.
    page_to_open: Option<crate::last_place::Page>,
    /// The automation to show once the window's views are in.
    place_to_open: Option<Selection>,
    browser_divider: browser::Divider,
    /// The browser or device shown over the tabs, if one is.
    beside_max: Option<browser::Maximised>,
    /// The devices open beside chats, by worktree.
    devices: device::Devices,
    hub: Entity<SyncHub>,
    paths: ChannelPaths,
    /// A press on the top rows' empty space, which moves the window.
    drag: titlebar::Drag,
    index: Lease,
    workspace: Lease,
    /// Shared with what the sidebar lists, which keeps the model it was
    /// found from: the rows of the profile shown alone.
    model: Rc<SidebarModel>,
    /// Every profile's rows, as the `Index` has them.
    all: Rc<SidebarModel>,
    /// The profile shown, as of the latest `Workspace`.
    profile: Option<String>,
    /// The last profile this window left, independent of chat navigation.
    previous_profile: Option<String>,
    /// The profile switcher, while open.
    switcher: Option<profiles::OpenSwitcher>,
    /// A `SetActiveProfile` on its way, and its profile.
    switching: Option<profiles::Switch>,
    /// What to show once the window shows its profile.
    pending_jump: Option<profiles::PendingJump>,
    /// The `MoveProjectProfile`s on their way, with what to say of each:
    /// "acme to Work".
    moving: HashMap<ActionId, String>,
    /// An agent's start chasmd rejected for its place having no profile,
    /// to ask the profile of in the next frame.
    unplaced: Option<profiles::Unplaced>,
    /// The `AssignPlaceProfile` on its way, and what goes again once done.
    assigning: Option<(ActionId, profiles::Unplaced)>,
    /// The place last given a profile here, whose start went again: a
    /// rejection of it there isn't asked of again, once.
    assigned: Option<String>,
    dimmed: dimmed::Dimmed,
    /// The `Index` view arrived at least once.
    loaded: bool,
    /// The `Workspace` view arrived at least once.
    workspace_loaded: bool,
    /// The selected worktree as shown: one picked shows before chasmd has
    /// the pick.
    worktree: Option<WorktreeRef>,
    /// chasmd's selected worktree, and its active tab's selected pane.
    recorded: (Option<WorktreeRef>, Option<Place>),
    /// The shown worktree's active tab's selected pane, as shown.
    place: Option<Place>,
    /// Its active tab.
    tab: Option<split::Tab>,
    /// The views of the active tab's leaves.
    slots: HashMap<PaneId, split::Slot>,
    /// A dragged divider, drawn where it was let go until chasmd has it.
    preview: Option<split::Preview>,
    /// Where the splits were laid out, and a divider pressed.
    dividers: split::Dividers,
    /// An agent or shell outside every worktree, shown instead of `place`.
    loose: Option<Selection>,
    /// Selections on their way to chasmd when `loose` was picked: where
    /// they move chasmd's selection to doesn't replace it. Each goes with
    /// its Ack, which follows its Workspace update.
    loose_after: Vec<ActionId>,
    /// The chat an agent was started from, until the agent's is shown.
    passing: Option<opening::Passing>,
    /// What the user last asked to bring into view, until another pick
    /// replaces it: a late refusal of an older ask doesn't override it.
    showing: Option<Selection>,
    ops: LayoutOps,
    renaming: Option<Renaming>,
    /// The conversation of an agent outside every worktree.
    loose_chat: Option<Entity<ChatView>>,
    /// What the page of an automation shows beside the `Index`.
    automations: automations::Automations,
    departures: HashMap<SessionId, chat::Departure>,
    /// The chat of the watch or wake-up chosen from the palette, whose
    /// popover opens once the chat is selected.
    menu_for: Option<(SessionId, MenuFor)>,
    /// The checkout recovery awaiting confirmation.
    recovery: Option<former::Recovery>,
    returning: Option<(Selection, WorktreeRef)>,
    /// Each terminal's one view, of its current run.
    terminals: HashMap<TerminalId, Mounted>,
    /// `ReopenTerminal`s waiting for their result, with the run they
    /// reopen.
    reopening: HashMap<ActionId, (TerminalId, RunSeq)>,
    /// Ended terminals whose directory is gone.
    cwd_gone: HashMap<TerminalId, split::CwdGone>,
    /// Each shell's marks.
    seen: HashMap<TerminalId, Seen>,
    /// The `Index` snapshot the marks last took as a baseline.
    index_snapshot: u64,
    window_active: bool,
    /// The window is on screen, not minimized or fully covered.
    window_visible: bool,
    /// The selection takes focus once its view exists.
    focus_selected: bool,
    /// What had the keys until it was no longer drawn, while the shell has
    /// them in its place.
    lost_focus: Option<gpui::WeakFocusHandle>,
    focus: FocusHandle,
    /// A `NewSession` on its way, kept for a possible profile retry.
    new_agent: Option<(ActionId, Action, AgentIntent)>,
    /// A worktree start given a profile while another loose start is in flight.
    worktree_retry: Option<Box<Action>>,
    /// Created sessions waiting for their blank Git composer to be active.
    pending_worktree_forms: HashSet<SessionId>,
    /// What created sessions' chats are filled in with once they show.
    pending_prefills: HashMap<SessionId, Rc<Prefill>>,
    /// Terminals' output on its way to chats' drafts.
    to_chat: terminal_to_chat::ToChat,
    run_splits: run_command::RunSplits,
    /// A session's subagent to open once that session's chat is the
    /// selected one; showing anything else drops it.
    pending_subagent: Option<crate::subagents::OpenSubagent>,
    /// A mentioned session's turn its chat scrolls to
    /// once it is the selected one.
    pending_turn: Option<(SessionId, chat::TurnAt)>,
    /// A search result's message its session's chat goes to once it is
    /// the selected one; showing anything else drops it.
    pending_message: Option<found::PendingMessage>,
    /// A search result to start a session for once the one starting is
    /// ready.
    next_hit: Option<chasm_protocol::HistoryHit>,
    /// A session menu's command waiting for that session's chat to be the
    /// selected one; showing anything else drops it.
    pending_cmd: Option<menu_commands::PendingCmd>,
    /// Session menu commands that have waited for their chat, counting
    /// the one waiting.
    pending_cmds: u64,
    /// The branches listed, or asked for, for a worktree's Change base.
    base_branches: Option<menu_commands::BaseBranches>,
    /// Forms dismissed before a creation result identifies its session.
    dismissed_worktree_forms: HashMap<ActionId, HashSet<SessionId>>,
    /// A `ForkSession` waiting for its session, to show it, and the chat
    /// whose reply it forks from.
    forking: Option<(ActionId, WeakEntity<ChatView>)>,
    /// A `HandOver` waiting for its session, to show it.
    handing_over: Option<ActionId>,
    /// The side chats whose panes were closed, to reopen.
    closed_side_chats: side_chat::ClosedSideChats,
    /// `CloseTerminal`s waiting for their result.
    closing: HashMap<ActionId, TerminalId>,
    leaving: leaving::Leaving,
    /// The lines [`leaving`] tells are gone.
    gone: sidebar::focus::Gone,
    /// Clicks on the sidebar's buttons that wait until the app can act.
    waiting_clicks: Vec<SidebarEvent>,
    /// A repository being registered, to open a shell or an agent in
    /// once it is.
    opening: Option<(ActionId, Opens)>,
    /// The folder project git is being set up in, which isn't asked for
    /// again meanwhile.
    setting_up: Option<ProjectId>,
    /// What the banner says of the last thing done or refused.
    notice: Option<Notice>,
    /// Holds the keys while [`Self::restart_cover`] shows.
    restart_focus: FocusHandle,
    /// Whether that cover shows, as of this frame.
    restart_covered: bool,
    /// The changes panel showed, with comments not sent, when an earlier
    /// process restarted into this one: it opens once a tab shows.
    reopen_changes: bool,
    /// The selected worktree, if it is gone.
    stale: Option<WorktreeRef>,
    /// The one of those already moved off, if any.
    left_stale: Option<WorktreeRef>,
    /// The rebases chasmd is running, by action.
    rebasing: HashMap<ActionId, rebase::Rebasing>,
    /// The merges chasmd is running, by action.
    merging: HashMap<ActionId, merge::Merging>,
    /// The main checkouts chasmd is updating.
    updating: HashMap<ActionId, update_main::Updating>,
    /// The config file's problems whose banner was dismissed.
    config_dismissed: config_banner::Dismissed,
    /// The last commands run from the palette, newest first.
    palette_recent: Vec<String>,
    /// Crash reports not seen yet, as of startup.
    crash: Option<crash_banner::CrashNotice>,
    /// The keys in force: the built-in ones with the config's over them.
    keymap: Keymap,
    /// The config's keys and popups the keymap was made from.
    interaction: Interaction,
    sheet: Option<(gpui::AnyView, Subscription)>,
    /// Confirmed removals shown in the workspace while their sheet is closed.
    background_removals: HashMap<WorktreeRef, (Entity<RemoveWorktree>, Subscription)>,
    /// The branches being opened, by the action that makes the worktree.
    branches_opening: HashMap<ActionId, open_branch::Opening>,
    /// The cleanup sheet, kept while its removals run hidden.
    cleanup: Option<(Entity<Cleanup>, Subscription)>,
    /// A sheet a menu asked for, opened at the next render, which has the
    /// window.
    pending_sheet: Option<PendingSheet>,
    /// An editor waiting for the window to open in a popup.
    edit_popup: Option<edit::EditPopup>,
    /// What was asked to open in the editor, at which line.
    #[cfg(test)]
    edited: Vec<(std::path::PathBuf, Option<u32>)>,
    /// The command the editor is, in place of one found on the system.
    #[cfg(test)]
    test_editor: Option<crate::open_in::Planned>,
    /// The editor commands that would have run for a server's files.
    #[cfg(test)]
    launched: Vec<String>,
    /// A session or project to rename once its surface renders, which holds
    /// the editor: focus given to an editor not yet drawn is lost.
    pending_rename: Option<rename::PendingRename>,
    submitted_titles: HashMap<SessionId, (ActionId, String)>,
    chooser: Option<keys::Open>,
    /// History, shown in the main area over what's selected.
    history: Option<keys::OpenHistory>,
    /// The settings page, shown in the main area as History is.
    settings: Option<keys::OpenSettings>,
    diagnostics: Option<diagnostics::Open>,
    /// The usage page, shown in the main area as History is.
    usage: Option<usage::Open>,
    /// A session to show in History in the next frame.
    history_wanted: Option<crate::search::SearchResults>,
    /// An archived session's transcript, shown in the main area as
    /// History is.
    archive: Option<archive::Open>,
    /// The archived session to show, once its profile shows.
    archive_wanted: Option<chasm_model::SessionMention>,
    /// The worktree whose review comments are to open, its profile being
    /// shown.
    review_wanted: Option<WorktreeRef>,
    /// What the app was asked to open from outside, being opened.
    opener: open_links::Opener,
    /// The changes panel, kept while hidden so its comments stay.
    changes: Option<keys::Changes>,
    /// A brief word shown in the prefix bar's place, until its task ends.
    hint: Option<(SharedString, Task<()>)>,
    /// What routine actions did, for a few seconds each.
    toasts: ToastStack,
    /// `next-theme` and `previous-theme`'s toast and unsaved step.
    theme_steps: themes::ThemeSteps,
    /// Where ⌃F Space last went.
    traversal: Option<traversal::Cursor>,
    /// Where the line of the session in view was as it was snoozed.
    left_line: Option<left_line::LeftLine>,
    prefix: Prefix,
    /// The selection the prefix was armed over.
    armed_over: Option<Selection>,
    popup: Option<Popup>,
    peek: Entity<HoverPeek>,
    /// What Chasm's processes use: the `Jobs` topic.
    jobs: Lease,
    /// The runaways the sidebar shows, as of the latest jobs.
    chips: crate::resources::Chips,
    /// The ports the sidebar's lines show, as of the latest jobs.
    ports: crate::resources::Ports,
    /// The lines of processes Chasm didn't start, as of the latest jobs.
    strays: crate::resources::Strays,
    /// What of [`Self::strays`] decides the sidebar's cards.
    stray_shape: crate::resources::StrayShape,
    /// `sidebar.outside_processes`: which of them get a line.
    outside_processes: chasm_config::OutsideProcesses,
    /// `sidebar.sort`, as the config says.
    sidebar_sort_config: chasm_config::SidebarSort,
    /// `sidebar.hide_project_chevrons`.
    hide_project_chevrons: bool,
    /// `sidebar.compact_worktrees`.
    pub(crate) compact_worktrees: bool,
    /// The sidebar sort button's choice, from the `display` state.
    sort_choice: Option<sidebar::SortChoice>,
    /// The activity the sidebar's order holds at while the pointer is
    /// over its rows, sorted by activity.
    sort_held: Option<Rc<crate::sidebar::focus::Held>>,
    /// The hover over worktree headings, whose card the shell draws.
    worktree_hover: Entity<WorktreeHover>,
    /// The Processes popover, while open.
    processes: Option<processes::Open>,
    /// The popover of a project's issues and pull requests, while open.
    github: Option<github::Open>,
    /// What this window last asked chasmd to sample often.
    jobs_watch: chasm_client::JobsWatch,
    /// What chasmd was last told this window shows.
    told_showing: Option<chasm_client::Showing>,
    ensuring: HashMap<PopupOf, Ensuring>,
    /// `RunPopup`s of popups closed before chasmd answered: the terminal each
    /// started is closed when it is named.
    orphaned_popups: Vec<ActionId>,
    /// A popup's result for a composer that isn't taking input yet.
    pending_insert: Option<command_popup::PendingInsert>,
    /// The sidebar's folds, kept in the `Workspace`'s `ui_state`.
    folds: Folds,
    /// The text size: `ui.text_size` from chasmd's config, and the offset
    /// ⌘= and ⌘- keep in the display state, the same for every profile.
    text_size: TextSize,
    /// `status_bar` from chasmd's config: what stands in the bar, and how
    /// it draws plan usage.
    bar_layout: chasm_config::BarLayout,
    usage_meters: chasm_config::UsageMeters,
    /// The terminals' size: `terminal.font_size`, and the offset ⌘= and ⌘-
    /// keep in the display state when a terminal has focus.
    terminal_size: TerminalSize,
    /// Where the user was in each project, kept in the `ui_state`.
    visits: Visits,
    /// The files opened lately in each worktree, kept in the `ui_state`.
    opened_files: crate::opened_files::OpenedFiles,
    /// The last search of a worktree's files.
    file_search: Rc<std::cell::RefCell<crate::file_search_window::Last>>,
    /// The project the user is in, as last noted in [`Self::visits`].
    visiting: Option<ProjectId>,
    /// The past sessions a worktree without tabs offers to continue.
    recent: Option<projects::Recent>,
    /// What the main area lists with nothing open.
    start_page: start_page::StartPage,
    /// The log of the worktree shown without tabs.
    worktree_log: Option<worktree_log::Shown>,
    /// Where the project being dragged in the sidebar would land, once
    /// seen over a row: `None` in it where it can't or would stay.
    project_drop: Option<Option<sidebar::folds::DropAt>>,
    /// Where the worktree being dragged in the sidebar would land, the
    /// same way.
    worktree_drop: Option<Option<sidebar::folds::WorktreeDropAt>>,
    /// Where the tab whose line or tab is dragged would land, the same
    /// way.
    tab_drop: Option<Option<sidebar::folds::TabDropAt>>,
    /// A confirmed close waiting for local draft saves.
    project_close: Option<(ProjectId, chasm_protocol::ProjectClosePlan)>,
    /// The projects last asked of chasmd to keep in the sidebar.
    keeping: Vec<ProjectId>,
    /// Folds, a visit or the files opened changed since last stored.
    ui_dirty: bool,
    /// A size changed since last stored.
    display_dirty: bool,
    /// The agent pane's width as last read or stored, which the chats'
    /// global follows.
    pane_width: chat::PaneWidth,
    /// The changes panel's tree's share, as dragged.
    tree_share: crate::changes::TreeShare,
    /// The changes panel's share of the window, and its line's drag.
    changes_split: changes_split::ChangesSplit,
    /// The changes panel's toolbar choices as last read or stored, which
    /// the panels' global follows.
    changes_prefs: crate::changes::ChangesPrefs,
    /// Whether the browser's pages are light or dark, as last read or
    /// stored, which the browsers' global follows.
    page_appearance: browser::PageAppearance,
    /// The `display` the sizes were last read from; `None` before the
    /// first `Workspace`.
    display_seen: Option<Option<String>>,
    /// The `SetDisplayState` storing them, while on its way.
    display_sent: Option<ActionId>,
    /// The `ui_state` the folds and text size were last read from; `None`
    /// before the first `Workspace`.
    ui_state_seen: Option<Option<String>>,
    /// The `SetUiState` storing them, while on its way.
    ui_sent: Option<ActionId>,
    /// Each `StopJob` chasmd hasn't answered, with the command it stops.
    stopping_jobs: Vec<StoppingJob>,
    /// The session menu open.
    menu: Option<OpenMenu>,
    /// How many menus were opened, each one's panel state its own.
    menus_opened: usize,
    /// The session debug info asked for, to copy once it comes.
    debug_info: Option<chasm_protocol::FetchId>,
    /// Support info being gathered, to copy once the diagnostics finish.
    support_info: Option<Task<()>>,
    /// Sessions restored here, shown once the Index has them back.
    restoring: HashSet<SessionId>,
    /// The sessions whose lines are chosen together, for a menu that acts
    /// on them all; see [`chosen`].
    chosen: chosen::Chosen<SessionId>,
    /// The worktrees whose branch rows are chosen together, never along
    /// with sessions; see [`chosen`].
    chosen_worktrees: chosen::Chosen<WorktreeRef>,
    /// Focus to give back once rendered.
    refocus: Option<FocusHandle>,
    /// The machine shown when the project picker, since moved to this one,
    /// was opened.
    picker_from: Option<HostId>,
    /// Turns that ended in a chat the user reads, by session.
    reading_along: HashMap<SessionId, read_along::ReadAlong>,
    underway: underway::Underway,
    /// The sidebar and the layer turning its spinners, created by the
    /// first render, which has the shell's entity.
    sidebar: Option<(Entity<SidebarView>, Entity<Spinners>)>,
    peekable: Peekable,
    /// What it keeps of the setups of new worktrees; see [`setup`].
    setups: setup::Setups,
    moves: moving::Moves,
    /// What was typed for shells that wait for their worktree's files,
    /// given to each once it runs.
    typed: HashMap<TerminalId, String>,
    /// The terminals asked for that aren't on screen yet, the newest last.
    openings: Vec<opening::Opening>,
    /// What was typed for a chat that couldn't be opened: the next new one
    /// gets it.
    unsent: Option<Entity<chat::new_chat::NewChat>>,
    /// Has this machine open things as a server does.
    #[cfg(test)]
    late_for_test: bool,
    last_opening: u64,
    /// What the branches opened for these sessions are.
    about: HashMap<SessionId, crate::branch_picker::About>,
    /// What the pane was last rendered for.
    pane_drawn: Option<PaneStamp>,
    /// Whether the chats and terminals in the pane, which is cached in
    /// some frames only, may replay their caches.
    pane_replay: replay::ReplayGuard,
    controls: titlebar::Controls,
    /// The sidebar's width as last drawn, in design px: 0 while hidden.
    sidebar_width: f32,
    /// The main area as last drawn is too narrow for a header's buttons
    /// beside those of a setup that stopped.
    main_narrow: bool,
    /// The window is too low for more than the main area's content needs.
    main_short: bool,
    /// The sidebar is hidden, its width given to the main area; kept in
    /// the `display` beside the sizes.
    sidebar_hidden: bool,
    /// The top edge of the tabs' column, across its width, as last
    /// painted; `None` while the changes panel covers it.
    main_edge: Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>,
    /// Counts the `Index` and `Workspace` views taken in.
    sidebar_rev: u64,
    pub(crate) project_icons: sidebar::project_icon::ProjectIcons,
    /// The window's bottom bar, drawn only when what it shows changes.
    status_bar: Entity<StatusBar>,
    /// This machine's chasmd, whichever host the shell is of: the status
    /// bar is of this machine.
    local_hub: Entity<SyncHub>,
    /// The user's own items in the status bar.
    status_topic: Lease,
    /// When a plan usage window next resets, and the wait for it.
    status_reset: Option<(i64, Task<()>)>,
    /// Whether the `Index` view last taken in was current, and its
    /// snapshot count.
    index_seen: (bool, u64),
    /// The window's other machines.
    peers: Rc<peers::Peers>,
    /// The server's connection While away was last summed up on. What its
    /// agents wait for from then on is known.
    summed_up: Option<u64>,
    /// Writes soon what is known of the server.
    saving_known: Option<Task<()>>,
    /// The archive revision used to build `all`.
    archive_revision: u64,
    index_sidebar_rev: u64,
    index_model_dirty: bool,
    /// What it showed of `Actions` when last notified by them.
    actions_shown: ActionsShown,
    _intercept: Subscription,
}

impl Shell {
    /// Creates a host-bound [`Shell`]. Only the primary (local) shell
    /// installs window-wide input and global-preference observers; activation
    /// and visibility are forwarded to every shell by [`Root`].
    pub(crate) fn new_for_host(
        host: HostHandle,
        paths: ChannelPaths,
        active_host: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let is_local = host.id().is_local();
        let hub = host.hub().clone();
        let actions = host.actions().clone();
        cx.subscribe_in(
            &hub,
            window,
            |this, _, open: &chasm_protocol::OpenBrowser, window, cx| {
                this.request_browser(open, window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &hub,
            window,
            |this, _, called: &crate::sync::state::BrowserCalled, window, cx| {
                this.browser_call(called, window, cx);
            },
        )
        .detach();
        cx.subscribe(
            &hub,
            |this: &mut Self, _, ended: &crate::sync::state::BrowserCallEnded, cx| {
                this.browser_call_ended(*ended, cx);
            },
        )
        .detach();
        cx.subscribe(&hub, |this: &mut Self, _, acked: &Acked, cx| {
            this.acked(acked, cx);
            this.settle_passing(cx);
        })
        .detach();
        cx.subscribe(&hub, |this: &mut Self, _, edges: &AttentionEdges, cx| {
            for edge in &edges.0 {
                if let AttentionEdge::WorktreeWarning { worktree, text } = edge {
                    this.warn_of_setup(worktree.clone(), text, cx);
                }
                if let AttentionEdge::WorktreeRemoved {
                    worktree,
                    branch,
                    pr,
                } = edge
                    && !this.tells_of(worktree)
                {
                    this.toast(
                        format!("Removed {branch} · PR #{pr} merged"),
                        Some(ToastAction::RecentlyRemoved(worktree.project.clone())),
                        cx,
                    );
                }
            }
        })
        .detach();
        let focus = cx.focus_handle();
        if is_local && active_host {
            window.focus(&focus, cx);
        }
        let local_hub = match HostRegistry::try_global(cx) {
            Some(hosts) if !is_local => hosts.read(cx).local().hub().clone(),
            _ => hub.clone(),
        };
        let status_topic = local_hub.update(cx, |hub, cx| hub.acquire(Topic::StatusBar {}, cx));
        if !is_local {
            cx.observe(&local_hub, |this, _, cx| this.status_items_changed(cx))
                .detach();
        }
        let shows_devices = is_local && device::has_devices(cx);
        let (index, workspace, jobs, devices) = hub.update(cx, |hub, cx| {
            (
                hub.acquire(Topic::Index {}, cx),
                hub.acquire(Topic::Workspace {}, cx),
                hub.acquire(Topic::Jobs {}, cx),
                shows_devices.then(|| hub.acquire(Topic::Devices {}, cx)),
            )
        });
        // Folds changed while chasmd was away are stored once it's back.
        cx.observe(&hub, |this, _, cx| {
            this.resume_checkout(cx);
            this.save_ui_state(cx);
            this.status_items_changed(cx);
            this.refresh_status(cx);
            this.take_waiting_clicks(cx);
            this.leave_stale(cx);
            this.settle_passing(cx);
            this.sync_remote_terminals(cx);
            this.follow_machines(cx);
            cx.notify()
        })
        .detach();
        if is_local {
            // A chat's agent pane dragged to another width is stored.
            cx.observe_global::<chat::PaneWidth>(|this, cx| {
                let width = *cx.global::<chat::PaneWidth>();
                if width != this.pane_width {
                    this.pane_width = width;
                    this.display_dirty = true;
                    this.save_display_state(cx);
                }
            })
            .detach();
            // The changes panel's tree dragged to another height is stored.
            cx.observe_global::<crate::changes::TreeShare>(|this, cx| {
                let share = *cx.global::<crate::changes::TreeShare>();
                if share != this.tree_share {
                    this.tree_share = share;
                    this.display_dirty = true;
                    this.save_display_state(cx);
                }
            })
            .detach();
            // A choice in a browser's toolbar is stored.
            cx.observe_global::<browser::PageAppearance>(|this, cx| {
                let choice = *cx.global::<browser::PageAppearance>();
                if choice != this.page_appearance {
                    this.page_appearance = choice;
                    this.display_dirty = true;
                    this.save_display_state(cx);
                }
            })
            .detach();
            // A choice in the changes panel's toolbar is stored.
            cx.observe_global::<crate::changes::ChangesPrefs>(|this, cx| {
                let prefs = *cx.global::<crate::changes::ChangesPrefs>();
                if prefs != this.changes_prefs {
                    this.changes_prefs = prefs;
                    this.display_dirty = true;
                    this.save_display_state(cx);
                }
            })
            .detach();
        }
        // The sidebar draws the card of an agent's line, and the frame
        // with it; the pane doesn't show it. The shell draws a nested
        // worker's, which tells of its worktree's processes.
        let peek = cx.new(|_| HoverPeek::new(hub.clone()));
        cx.observe(&peek, |this, _, cx| {
            if this.sync_jobs_watch(cx) || this.hovered_worker(cx).is_some() {
                cx.notify();
            }
        })
        .detach();
        // The pane's spinners are kept while the shell is.
        let scope = cx.entity_id();
        cx.on_release(move |_: &mut Self, cx| forget_spin_scope(scope, cx))
            .detach();
        // Typing changes a draft, which only its chat shows.
        cx.observe(&actions, |this, actions, cx| {
            let shown = ActionsShown::of(actions.read(cx));
            if shown != this.actions_shown {
                this.actions_shown = shown;
                this.update_leaving(cx);
                this.let_go_answered();
                cx.notify();
            }
            if this.delivering() {
                cx.notify();
            }
            this.prompts_changed(cx);
            // A close waiting on a draft goes once it is saved.
            this.send_layout(cx);
            this.send_project_close(cx);
        })
        .detach();
        cx.observe(index.cell(), |this, _, cx| this.index_changed(cx))
            .detach();
        cx.observe(workspace.cell(), |this, _, cx| this.workspace_changed(cx))
            .detach();
        cx.observe(jobs.cell(), |this, _, cx| this.jobs_changed(cx))
            .detach();
        cx.observe(status_topic.cell(), |this, _, cx| {
            this.status_items_changed(cx)
        })
        .detach();
        if let Some(devices) = &devices {
            cx.observe(devices.cell(), |this, _, cx| this.devices_changed(cx))
                .detach();
        }
        if is_local {
            // What the app is asked to open is opened in a frame.
            let queue = crate::open_links::Queue::global(cx);
            cx.observe(&queue, |_, _, cx| cx.notify()).detach();
        }
        let worktree_hover = cx.new(|_| WorktreeHover::new());
        cx.observe(&worktree_hover, |this, _, cx| {
            this.sync_jobs_watch(cx);
            cx.notify()
        })
        .detach();
        // Its views gone, the window asks for nothing to be sampled often.
        let owner = cx.entity_id();
        cx.on_release(move |this: &mut Self, cx| {
            this.hub.update(cx, |hub, _| {
                hub.watch_jobs(owner, chasm_client::JobsWatch::default())
            });
            if !this.host.id().is_local() {
                crate::resources::Latest::remove_host(this.host.id(), cx);
            }
        })
        .detach();
        // A key the prefix took doesn't repeat into what has focus now,
        // nor run what it's bound to there. Until it's released, its next
        // press is a repeat.
        let this = cx.entity().downgrade();
        let intercept = cx.intercept_keystrokes(move |event, _, cx| {
            let held = this.upgrade().is_some_and(|this| {
                let shell = this.read(cx);
                shell.active_host
                    && (shell.prefix.held.as_ref()).is_some_and(|h| h.is(&event.keystroke.key))
            });
            if held {
                cx.stop_propagation();
            }
        });
        // The layout can turn a bound key into another character (Shift+1
        // into !). Match repeats against the keystroke that ran the action.
        cx.observe_keystrokes(|this, event, window, _| {
            let ran = (event.action.as_deref())
                .and_then(|action| action.as_any().downcast_ref::<Run>())
                .map(|run| run.0);
            let once = match ran {
                Some(
                    prefix::Cmd::Script(_) | prefix::Cmd::ApproveRequest | prefix::Cmd::DenyRequest,
                ) => !this.keys_taken(),
                // It works in a popup too. Once the selection is sent the
                // key is the program's.
                Some(prefix::Cmd::TerminalSendToChat) => true,
                _ => false,
            };
            if this.active_host && once {
                this.prefix.held = Some(Held::new(&event.keystroke.key, window.modifiers()));
            }
        })
        .detach();
        cx.on_focus_lost(window, Self::focus_lost).detach();
        let prefix_focus = cx.focus_handle();
        // Focus went elsewhere: a click, or the window's own doing.
        cx.on_blur(&prefix_focus, window, |this, window, cx| {
            if this.prefix.disarm().is_some() {
                // Focus is told to have moved before the frame is over,
                // when a notification asks for no other.
                cx.defer_in(window, |_, _, cx| cx.notify());
            }
        })
        .detach();
        if is_local {
            // The desktop's setting moved the window's own buttons.
            let shell = cx.entity().downgrade();
            window
                .observe_button_layout_changed(move |_, cx| {
                    let _ = shell.update(cx, |_, cx| cx.notify());
                })
                .detach();
        }
        let crash = is_local
            .then(|| crash_banner::CrashNotice::scan(paths.crashes_dir()))
            .flatten();
        let status_bar = cx.new(StatusBar::new);
        cx.subscribe(&status_bar, |this: &mut Self, _, asked, cx| {
            this.status_bar_asked(asked, cx)
        })
        .detach();
        cx.subscribe_in(
            &status_bar,
            window,
            |this: &mut Self, _, e: &status_bar::OpenProcesses, window, cx| {
                this.toggle_processes(e.x, window, cx)
            },
        )
        .detach();
        cx.subscribe_in(
            &status_bar,
            window,
            |this: &mut Self, _, e: &status_bar::OpenUsage, window, cx| {
                this.open_usage(Some(e.0), window, cx)
            },
        )
        .detach();
        if is_local {
            cx.subscribe(&status_bar, |_, _, _: &status_bar::OpenUpdate, cx| {
                if let Some(updates) = crate::updates::Updates::try_global(cx) {
                    updates.update(cx, |u, cx| u.open(cx));
                }
            })
            .detach();
            if let Some(updates) = crate::updates::Updates::try_global(cx) {
                cx.observe(&updates, |this, _, cx| this.updates_changed(cx))
                    .detach();
            }
        }
        if let Some(relaunch) = crate::relaunch::Relaunch::try_global(cx) {
            cx.observe(&relaunch, |_, _, cx| cx.notify()).detach();
        }
        let actions_shown = ActionsShown::of(actions.read(cx));
        let reopen_changes = crate::kept::comments_were_open(host.id(), cx);
        let mut shell = Self {
            host,
            actions,
            active_host,
            hub,
            paths,
            drag: titlebar::Drag::default(),
            index,
            workspace,
            model: Rc::default(),
            all: Rc::default(),
            profile: None,
            switcher: None,
            previous_profile: None,
            switching: None,
            pending_jump: None,
            moving: HashMap::new(),
            unplaced: None,
            assigning: None,
            assigned: None,
            dimmed: dimmed::Dimmed::new(),
            loaded: false,
            workspace_loaded: false,
            worktree: None,
            recorded: (None, None),
            place: None,
            tab: None,
            slots: HashMap::new(),
            preview: None,
            dividers: split::Dividers::default(),
            loose: None,
            loose_after: Vec::new(),
            passing: None,
            showing: None,
            ops: LayoutOps::default(),
            renaming: None,
            loose_chat: None,
            automations: Default::default(),
            departures: HashMap::new(),
            menu_for: None,
            recovery: None,
            returning: None,
            terminals: HashMap::new(),
            reopening: HashMap::new(),
            cwd_gone: HashMap::new(),
            seen: HashMap::new(),
            index_snapshot: 0,
            window_active: window.is_window_active(),
            window_visible: crate::dev_control::shown(window),
            focus_selected: false,
            lost_focus: None,
            focus,
            new_agent: None,
            worktree_retry: None,
            pending_worktree_forms: HashSet::new(),
            pending_prefills: HashMap::new(),
            to_chat: Default::default(),
            run_splits: Default::default(),
            pending_subagent: None,
            pending_turn: None,
            pending_message: None,
            next_hit: None,
            pending_cmd: None,
            pending_cmds: 0,
            base_branches: None,
            dismissed_worktree_forms: HashMap::new(),
            forking: None,
            handing_over: None,
            closed_side_chats: Default::default(),
            browsers: HashMap::new(),
            browser_owner: None,
            page_to_open: None,
            place_to_open: None,
            browser_divider: Default::default(),
            beside_max: None,
            devices: device::Devices::new(devices),
            closing: HashMap::new(),
            leaving: Default::default(),
            gone: Default::default(),
            waiting_clicks: Vec::new(),
            opening: None,
            setting_up: None,
            notice: None,
            restart_focus: cx.focus_handle(),
            restart_covered: false,
            reopen_changes,
            stale: None,
            left_stale: None,
            rebasing: HashMap::new(),
            merging: HashMap::new(),
            updating: HashMap::new(),
            config_dismissed: config_banner::Dismissed::default(),
            palette_recent: Vec::new(),
            crash,
            keymap: Keymap::default(),
            interaction: Interaction::default(),
            sheet: None,
            background_removals: HashMap::new(),
            branches_opening: HashMap::new(),
            pending_sheet: None,
            edit_popup: None,
            #[cfg(test)]
            edited: Vec::new(),
            #[cfg(test)]
            test_editor: None,
            #[cfg(test)]
            launched: Vec::new(),
            cleanup: None,
            pending_rename: None,
            submitted_titles: HashMap::new(),
            chooser: None,
            history: None,
            settings: None,
            diagnostics: None,
            usage: None,
            history_wanted: None,
            archive: None,
            archive_wanted: None,
            review_wanted: None,
            opener: open_links::Opener::default(),
            changes: None,
            hint: None,
            toasts: ToastStack::default(),
            theme_steps: themes::ThemeSteps::default(),
            traversal: None,
            left_line: None,
            prefix: Prefix::new(prefix_focus),
            armed_over: None,
            popup: None,
            peek,
            jobs,
            chips: crate::resources::Chips::default(),
            ports: crate::resources::Ports::default(),
            strays: crate::resources::Strays::default(),
            stray_shape: Default::default(),
            outside_processes: Default::default(),
            sidebar_sort_config: Default::default(),
            hide_project_chevrons: false,
            compact_worktrees: false,
            sort_choice: None,
            sort_held: None,
            worktree_hover,
            processes: None,
            github: None,
            jobs_watch: chasm_client::JobsWatch::default(),
            told_showing: None,
            ensuring: HashMap::new(),
            orphaned_popups: Vec::new(),
            pending_insert: None,
            folds: Folds::default(),
            text_size: TextSize::default(),
            bar_layout: Default::default(),
            usage_meters: Default::default(),
            terminal_size: TerminalSize::default(),
            visits: Visits::default(),
            opened_files: Default::default(),
            file_search: Rc::default(),
            visiting: None,
            recent: None,
            start_page: Default::default(),
            worktree_log: None,
            project_drop: None,
            worktree_drop: None,
            tab_drop: None,
            project_close: None,
            keeping: Vec::new(),
            ui_dirty: false,
            display_dirty: false,
            pane_width: chat::PaneWidth::default(),
            tree_share: crate::changes::TreeShare::default(),
            changes_split: Default::default(),
            changes_prefs: Default::default(),
            page_appearance: Default::default(),
            display_seen: None,
            display_sent: None,
            ui_state_seen: None,
            ui_sent: None,
            stopping_jobs: Vec::new(),
            menu: None,
            menus_opened: 0,
            debug_info: None,
            support_info: None,
            restoring: HashSet::new(),
            chosen: Default::default(),
            chosen_worktrees: Default::default(),
            refocus: None,
            picker_from: None,
            reading_along: HashMap::new(),
            underway: Default::default(),
            sidebar: None,
            setups: setup::Setups::default(),
            moves: moving::Moves::default(),
            typed: HashMap::new(),
            openings: Vec::new(),
            unsent: None,
            #[cfg(test)]
            late_for_test: false,
            last_opening: 0,
            about: HashMap::new(),
            peekable: Peekable::default(),
            pane_drawn: None,
            pane_replay: replay::ReplayGuard::default(),
            controls: titlebar::Controls::default(),
            sidebar_width: sidebar::WIDTH,
            main_narrow: false,
            main_short: false,
            sidebar_hidden: false,
            main_edge: Rc::default(),
            sidebar_rev: 0,
            project_icons: Default::default(),
            status_bar,
            local_hub,
            status_topic,
            status_reset: None,
            index_seen: (false, 0),
            peers: Rc::default(),
            summed_up: None,
            saving_known: None,
            archive_revision: 0,
            index_sidebar_rev: 0,
            index_model_dirty: false,
            actions_shown,
            _intercept: intercept,
        };
        shell.begin_launch(cx);
        // A topic another view holds or that lingers already has its view.
        shell.index_changed(cx);
        shell.workspace_changed(cx);
        shell.jobs_changed(cx);
        shell.status_items_changed(cx);
        shell.sync_jobs_watch(cx);
        if is_local {
            shell.updates_changed(cx);
        } else {
            shell.follow_own_interaction(cx);
        }
        shell
    }

    /// Whether this host's content is currently shown in a visible window.
    pub(super) fn host_visible(&self) -> bool {
        self.active_host && self.window_visible
    }

    /// Takes the window as on screen, which a test's never is.
    #[cfg(test)]
    pub(crate) fn show_window_for_tests(&mut self) {
        self.window_visible = true;
    }

    /// Updates whether this shell's host is the one shown in the window.
    pub(crate) fn set_active_host(
        &mut self,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_host == active {
            return;
        }
        self.active_host = active;
        if !active {
            self.stop_typing_ahead(cx);
            self.worktree_hover.update(cx, |h, cx| h.dismiss(false, cx));
            self.cancel_prefix(window, cx);
            self.prefix.held = None;
            self.settle_preview(false);
            self.hide_browsers(cx);
            cx.stop_active_drag(window);
        } else {
            self.focus_selected = true;
            self.status_items_changed(cx);
            self.follow_machines(cx);
        }
        self.sync_showing(cx);
        self.sync_jobs_watch(cx);
        self.park_hidden(cx);
        self.park_devices(cx);
        cx.notify();
    }

    /// Clears reconnect read-ack suppression for `session`'s chat view after
    /// explicit user navigation.
    pub(crate) fn allow_mark_seen_for(&mut self, session: SessionId, cx: &mut Context<Self>) {
        if let Some(chat) = self
            .loose_chat
            .as_ref()
            .filter(|c| c.read(cx).session() == session)
        {
            chat.update(cx, |c, _| c.allow_mark_seen());
        }
        for slot in self.slots.values() {
            if let Some(chat) = slot
                .chat
                .as_ref()
                .filter(|c| c.read(cx).session() == session)
            {
                chat.update(cx, |c, _| c.allow_mark_seen());
            }
        }
    }

    pub(crate) fn host_id(&self) -> &HostId {
        self.host.id()
    }

    fn set_window_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        let was_active = self.window_active;
        self.window_active = active;
        if self.window_active && !was_active {
            self.hub.update(cx, |hub, _| hub.focused());
            // A reset passed while the Mac slept, which the timer's
            // clock didn't count, shows now.
            self.status_reset = None;
            self.refresh_status(cx);
        }
        if !self.window_active {
            // Another app's window may cover the heading without the
            // pointer leaving it.
            self.worktree_hover.update(cx, |h, cx| h.dismiss(false, cx));
            if self.active_host {
                self.cancel_prefix(window, cx);
                self.prefix.held = None;
                self.settle_preview(false);
                cx.stop_active_drag(window);
            }
        }
        cx.notify();
    }

    fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.window_visible = visible;
        // A hidden window may draw no frame to say so.
        self.park_hidden(cx);
        self.park_devices(cx);
        self.sync_jobs_watch(cx);
        self.sync_showing(cx);
        cx.notify();
    }

    /// Takes what the updater asks of the window: a sheet, a toast, and
    /// the status bar's item.
    fn updates_changed(&mut self, cx: &mut Context<Self>) {
        let Some(updates) = crate::updates::Updates::try_global(cx) else {
            return;
        };
        let (request, toast) = updates.update(cx, |u, _| (u.take_request(), u.take_toast()));
        if let Some(mode) = request {
            let open = self.sheet.as_ref().is_some_and(|(view, _)| {
                view.clone()
                    .downcast::<crate::updates::sheet::UpdateSheet>()
                    .is_ok_and(|v| *v.read(cx).mode() == mode)
            });
            if !open {
                self.pending_sheet = Some(PendingSheet::Update(mode));
            }
        }
        if let Some(toast) = toast {
            let action = toast.whats_new.then_some(ToastAction::WhatsNew);
            self.toast(toast.text, action, cx);
        }
        self.refresh_status(cx);
        cx.notify();
    }

    /// What the app knew this server's agents waited for when it was last
    /// connected. What they wait for now is known from here on.
    fn sum_up_away(&mut self, cx: &mut Context<Self>) -> Option<crate::hosts::Causes> {
        self.summed_up = Some(self.hub.read(cx).state().connection());
        self.note_causes(cx)
    }

    fn note_causes(&mut self, cx: &mut Context<Self>) -> Option<crate::hosts::Causes> {
        let id = self.host.id().remote_id()?.clone();
        let causes = crate::reconnect::causes(&self.all);
        HostRegistry::try_global(cx)?.update(cx, |reg, _| reg.note_causes(&id, causes))
    }

    /// Writes within [`SAVE_KNOWN`] what the app knows of its server, with
    /// how far the server's activity goes, which the user sees happen.
    fn save_known_soon(&mut self, cx: &mut Context<Self>) {
        if self.saving_known.is_some() {
            return;
        }
        self.saving_known = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_KNOWN).await;
            let _ = this.update(cx, |this, cx| {
                this.saving_known = None;
                this.save_known(cx);
            });
        }));
    }

    fn save_known(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.host.id().remote_id().cloned() else {
            return;
        };
        let connection = self.hub.read(cx).state().connection();
        if self.summed_up != Some(connection) {
            return;
        }
        let this = cx.weak_entity();
        let req = chasm_protocol::FetchReq::ActivitySince {
            after_seq: 0,
            limit: 0,
        };
        self.hub.clone().update(cx, |hub, _| {
            hub.fetch_then(req, this, move |shell: &mut Self, _, body, cx| {
                if shell.hub.read(cx).state().connection() != connection {
                    return;
                }
                let seq = match body {
                    Ok(chasm_protocol::FetchBody::ActivitySince { seq, .. }) => Some(seq),
                    _ => None,
                };
                if let Some(reg) = HostRegistry::try_global(cx) {
                    reg.update(cx, |reg, _| reg.save_known(&id, seq));
                }
            });
        });
    }

    fn index_changed(&mut self, cx: &mut Context<Self>) {
        self.update_leaving(cx);
        self.retry_automation();
        let hub = self.hub.read(cx);
        let Some((View::Index(rows), current)) = hub.view(&self.index) else {
            self.sidebar_rev += 1;
            self.refresh_status(cx);
            cx.notify();
            return;
        };
        let snapshot = hub.snapshots(&self.index);
        let sidebar_rev = hub.state().sidebar_revision();
        let away = !self.host.id().is_local() && !hub.state().connected();
        let seen = (current, snapshot);
        let remote_synced = (current && self.host.id().remote_id().is_some())
            .then(|| self.host.id().remote_id().cloned())
            .flatten();
        if self.loaded
            && self.index_seen == seen
            && self.restoring.is_empty()
            && self.index_sidebar_rev == sidebar_rev
            && !self.index_model_dirty
            && self.all.away == away
        {
            if let Some(server_id) = remote_synced
                && let Some(reg) = HostRegistry::try_global(cx)
            {
                let now_ms = sidebar::now_ms();
                reg.update(cx, |r, _| r.note_synced_in_memory(&server_id, now_ms));
            }
            // The daemon row's plan usage isn't in the model.
            self.refresh_status(cx);
            return;
        }
        let revision = hub.state().archive_revision();
        let connection = hub.state().connection();
        let reuse = self.loaded && self.archive_revision == revision;
        let read_along = self.read_along(rows.values(), cx);
        let unmarked: HashMap<&Key, Row> = (rows.iter())
            .filter_map(|(key, row)| Some((key, read_along::without_mark(row, &read_along)?)))
            .collect();
        let mut model = SidebarModel::rebuild(
            (rows.iter()).map(|(key, row)| unmarked.get(key).unwrap_or(row)),
            reuse.then_some(&self.all.archived),
        );
        self.set_reading_along(read_along, cx);
        self.follow_prompts(&model, cx);
        model.mark_underway(&self.underway.sessions);
        model.away = away;
        self.archive_revision = revision;
        self.index_sidebar_rev = sidebar_rev;
        self.index_model_dirty = false;
        if let Some(server_id) = remote_synced
            && let Some(reg) = HostRegistry::try_global(cx)
        {
            let now_ms = sidebar::now_ms();
            reg.update(cx, |r, _| r.note_synced_in_memory(&server_id, now_ms));
        }
        // The model keeps only what the app shows or acts on: a change to
        // nothing else, as a terminal's last output time, draws nothing.
        if self.loaded && self.index_seen == seen && self.restoring.is_empty() && model == *self.all
        {
            // The daemon row's plan usage isn't in the model.
            self.refresh_status(cx);
            return;
        }
        let fresh_snapshot = snapshot != self.index_seen.1;
        // Reopen the same session in its tab only if the checkout it was
        // shown under came back while the user was still reading it.
        let returning = self.former_checkout().and_then(|(project, f)| {
            Some((
                (self.loose).filter(|s| s.agent().is_some())?,
                WorktreeRef {
                    project: project.clone(),
                    path: f.path.clone(),
                },
            ))
        });
        self.index_seen = seen;
        // A keep can be refused by work that was closed before it arrived.
        // Changes to the Index can give a project new work worth keeping.
        self.keeping.clear();
        self.sidebar_rev += 1;
        if current {
            // A session can disappear before its chat is shown. A result
            // can also arrive before the first Index row for its session.
            let all = &self.all;
            let waits = |id: SessionId| match model.agent(id) {
                Some(agent) => {
                    !agent.archived()
                        && matches!(agent.status, chasm_protocol::SessionStatus::New {})
                }
                None => !fresh_snapshot && all.agent(id).is_none(),
            };
            self.pending_worktree_forms.retain(|&id| waits(id));
            self.pending_prefills.retain(|&id, _| waits(id));
            self.to_chat.retain(|id| match model.agent(id) {
                Some(agent) => !agent.archived(),
                None => !fresh_snapshot && all.agent(id).is_none(),
            });
        }
        // Only a change in a view that carried on shows as one: not the
        // first load, nor a fresh snapshot after a reconnect.
        if self.loaded && !fresh_snapshot && !cx.reduce_motion() {
            crate::status_fade::note_changes_for(self.host.id(), &self.all, &model);
        }
        let carried_on = self.loaded && current && !fresh_snapshot;
        let before_all = std::mem::replace(&mut self.all, Rc::new(model));
        if carried_on {
            self.offer_undo_of_deleted(&before_all, cx);
        }
        // Another connection's are news until While away summed them up.
        if current && self.summed_up == Some(connection) {
            self.note_causes(cx);
            self.save_known_soon(cx);
        }
        let before = self.model.setups.clone();
        let model = self.scoped(reuse.then_some(&self.model));
        self.note_left_line(&model, cx);
        self.model = model;
        self.setups_changed(&before, cx);
        self.moves_model_changed(cx);
        self.jobs_model_changed(cx);
        self.refresh_switcher(cx);
        self.loaded = true;
        // The selection may be a worktree this index no longer lists.
        if self.workspace_loaded {
            self.workspace_changed(cx);
        }
        self.follow_machines(cx);
        self.usage_model_changed(cx);
        if current {
            // Only chasmd's current word removes a shell: a stale view may
            // miss one created since, and its shim still answers.
            // Every profile's: the others' keep theirs while hidden.
            let runs: HashMap<TerminalId, RunSeq> = self
                .all
                .shells()
                .chain(self.all.popups.iter().filter(|p| p.is_live()))
                .chain(self.all.global_popups.values().filter(|p| p.is_live()))
                .chain(self.all.command_popups.iter())
                .map(|s| (s.id, s.run))
                .collect();
            // Let mount_terminal hand off focus before dropping the selected view.
            let selected = self.selected().and_then(Selection::terminal);
            self.terminals.retain(|id, mounted| {
                runs.get(id)
                    .is_some_and(|run| *run == mounted.run || Some(*id) == selected)
            });
            self.seen.retain(|id, _| runs.contains_key(id));
            self.run_splits.retain(|id| runs.contains_key(&id));
            self.cwd_gone
                .retain(|id, gone| runs.get(id) == Some(&gone.run));
            // A shell outside every worktree that is gone, or an agent
            // there that is archived, isn't shown.
            let gone = match self.loose {
                Some(Selection::Terminal(id)) => self.model.shell(id).is_none(),
                // Or of another profile now.
                Some(Selection::Agent(id)) => {
                    self.model.hidden.sessions.contains(&id)
                        || self.model.agent(id).is_some_and(AgentRow::archived)
                }
                Some(Selection::Automation { id, .. }) => {
                    self.model.automation(id).is_none() && !self.keeps_unsaved(id, cx)
                }
                None => false,
            };
            if let Some(Selection::Automation { id, .. }) = self.loose.filter(|_| gone) {
                self.close_gone_automation(id, cx);
            } else if gone {
                self.loose = None;
                self.focus_selected = true;
            }
            self.settle_automation();
            self.reopen_undone(cx);
            if let Some((pick, worktree)) = returning
                && self.model.selected_worktree(Some(pick)).as_ref() == Some(&worktree)
            {
                self.returning = Some((pick, worktree));
            }
            self.forget_gone_devices();
            self.resume_checkout(cx);
            // A restored session needs no pane to be back, so it is shown;
            // one still archived once nothing is on its way wasn't restored.
            let actions = self.actions.read(cx);
            let (back, keep): (Vec<_>, Vec<_>) = self
                .restoring
                .drain()
                .filter(|&id| {
                    self.model
                        .agent(id)
                        .is_some_and(|a| !a.archived() || actions.focus().is_pending(id))
                })
                .partition(|&id| self.model.agent(id).is_some_and(|a| !a.archived()));
            self.restoring.extend(keep);
            for id in back {
                self.show(Selection::Agent(id), cx);
            }
        }
        self.update_marks(current, snapshot);
        self.note_visit();
        self.keep_live_projects(cx);
        self.save_ui_state(cx);
        self.show_opened_branches(cx);
        // The project shown went to another profile: it stops showing.
        if (self.worktree.as_ref()).is_some_and(|w| !self.in_scope(&w.project)) {
            self.workspace_changed(cx);
        }
        self.launch_views_changed(cx);
        self.refresh_status(cx);
        cx.notify();
    }
}

/// Host-level status fields supplied from `HostId::Local` so the bottom-left
/// status bar stays scoped to this Mac while viewing a remote host.
struct LocalStatusOverride {
    conn: status_bar::Conn,
    launching: bool,
    channel: Option<String>,
    plugin_problem: Option<String>,
    disk_full: bool,
    layout: chasm_config::BarLayout,
}

/// Pure description of a connection banner for unit testing and rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConnBannerSpec {
    pub message: String,
    pub show_diagnose: bool,
    pub reconnect: bool,
    pub detail: Option<String>,
    pub connecting: bool,
}

/// Builds the connection banner copy and actions for a remote host when not
/// `Ready` / `Synchronizing` / `CrashLoop` or refused for its version.
pub(super) fn remote_connection_banner(
    host_name: &str,
    explicit: bool,
    state: &crate::sync::state::SyncState,
) -> ConnBannerSpec {
    if explicit {
        return ConnBannerSpec {
            message: format!(
                "Disconnected from {host_name}. Remote agents keep working on the server; cached \
                 chats and terminals are read-only until you reconnect."
            ),
            show_diagnose: false,
            reconnect: true,
            detail: None,
            connecting: false,
        };
    }
    if HostStatus::from_state(state) == HostStatus::InUse {
        return ConnBannerSpec {
            message: crate::hosts::in_use_text(host_name),
            show_diagnose: false,
            reconnect: true,
            detail: None,
            connecting: false,
        };
    }
    if !state.welcomed() && state.error().is_none() {
        return ConnBannerSpec {
            message: format!("Connecting to {host_name}…"),
            show_diagnose: false,
            reconnect: false,
            detail: None,
            connecting: true,
        };
    }
    ConnBannerSpec {
        message: format!(
            "Lost connection to {host_name}. Reconnecting; remote agents keep working on the \
             server."
        ),
        show_diagnose: false,
        reconnect: true,
        detail: state.error().map(str::to_owned),
        connecting: false,
    }
}

impl Shell {
    /// Brings the bottom bar up to date with the connection, the index and
    /// the worktree shown, and has it draw again if that changed what it
    /// shows. A plan usage window's reset changes it too: it is refreshed
    /// then.
    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        self.refresh_status_with_local(None, cx);
    }

    /// Refreshes the status bar. In multi-host mode, `local_override` supplies
    /// `This Mac`'s daemon connection, which the bar keeps to while viewing a
    /// remote host. Its memory is that of the host in view, and its agents
    /// are every connected machine's.
    fn refresh_status_with_local(
        &mut self,
        local_override: Option<LocalStatusOverride>,
        cx: &mut Context<Self>,
    ) {
        if !self.host.id().is_local() && local_override.is_none() {
            let (resources, open) = (self.memory_item(cx), self.processes.is_some());
            return (self.status_bar).update(cx, |bar, cx| bar.show_memory(resources, open, cx));
        }
        let now_ms = sidebar::now_ms();
        let hub = self.hub.read(cx);
        let daemon = hub.daemon();
        let usage = daemon.map_or(&[][..], |d| d.usage.as_slice());
        let worktree = self.selected_worktree();
        let machines = self.machines(cx);
        let mut state = status_bar::derive(&status_bar::Inputs {
            sync: hub.state(),
            launching: self.unloaded(),
            channel: hub.channel(),
            model: self.loaded.then_some(&*self.model),
            machines: &machines,
            worktree: worktree.as_ref(),
            usage,
            plugin_problem: daemon.and_then(|d| d.plugin_problem.as_deref()),
            disk_full: daemon.is_some_and(|d| d.disk_full),
            resources: self.memory_item(cx),
            processes_open: self.processes.is_some(),
            usage_meters: self.usage_meters,
            update: crate::updates::Updates::try_global(cx).and_then(|u| u.read(cx).item()),
            layout: &self.bar_layout,
            now_ms,
            host: self.host.id(),
        });
        if let Some(ov) = local_override {
            state.conn = ov.conn;
            state.launching = ov.launching;
            state.channel = ov.channel;
            state.plugin_problem = ov.plugin_problem;
            state.disk_full |= ov.disk_full;
            state.layout = ov.layout;
            state.update = crate::updates::Updates::try_global(cx)
                .and_then(|u| u.read(cx).item())
                .filter(|_| state.conn != status_bar::Conn::Superseded);
        }
        let reset = status_bar::next_reset(usage, now_ms);
        self.status_bar
            .update(cx, |bar, cx| bar.show(state, machines, cx));
        self.tell_focus(cx);
        if self.status_reset.as_ref().map(|(at, _)| *at) != reset {
            self.status_reset = reset.map(|at| {
                let wait = Duration::from_millis(u64::try_from(at - now_ms).unwrap_or(0));
                let task = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| {
                        this.status_reset = None;
                        if this.host.id().is_local() {
                            this.refresh_status(cx);
                        } else {
                            cx.emit(WindowEvent::RefreshStatus);
                        }
                    });
                });
                (at, task)
            });
        }
    }

    /// The memory of this shell's machine, once sampled.
    fn memory_item(&self, cx: &App) -> Option<crate::resources::StatusItem> {
        let host = self.host.id();
        let jobs = crate::resources::Latest::get_for(host, cx)?;
        let memory = crate::resources::Latest::memory_for(host, cx);
        Some(memory.status(host.clone(), jobs.host.pressure))
    }

    /// Follows the shells' bells and finished commands, marking those not
    /// in view. A stale view tells nothing new; a new snapshot, `snapshot`
    /// by count, is a baseline.
    fn update_marks(&mut self, current: bool, snapshot: u64) {
        if !current {
            return;
        }
        let fresh = snapshot != self.index_snapshot;
        self.index_snapshot = snapshot;
        let in_view = self.in_view();
        for shell in self.all.shells() {
            let visible = in_view.contains(&shell.id);
            self.seen
                .entry(shell.id)
                .and_modify(|seen| {
                    if fresh {
                        seen.rebase(shell);
                    }
                    seen.observe(shell, visible);
                })
                .or_insert_with(|| Seen::new(shell));
        }
    }

    /// The agents and terminals the user can see now: the leaves of the
    /// tab on screen, a read-only split pane's too, or what shows by
    /// itself; none under a sheet or the chooser, History, an automation's
    /// editor, or the changes panel or browser maximised, only the popup's
    /// terminal under the popup, and none while the window isn't key or is off
    /// screen.
    pub(crate) fn visible_leaves(&self) -> Vec<Selection> {
        // The popup shows over History and the changes panel.
        let overlay = match &self.popup {
            _ if self.hides_tabs() => Overlay::Sheet,
            Some(popup) => Overlay::Popup(popup.shown.map(|(id, _)| id)),
            None if self.panes_covered() || self.edits_page() => Overlay::Sheet,
            None => Overlay::None,
        };
        workspace::visible_leaves(
            self.tab.as_ref().map(|t| &t.window),
            self.loose.and(self.leaf_in_view()),
            overlay,
            self.window_active && self.host_visible(),
        )
    }

    /// The sessions whose chat is drawn in the main area, in the shown tab
    /// or one of its splits, whether or not the window is key.
    pub(super) fn drawn_chats(&self) -> Vec<SessionId> {
        if self.ghost().is_some()
            || self.hides_tabs()
            || self.popup.is_some()
            || self.panes_covered()
            || self.edits_page()
        {
            return Vec::new();
        }
        let mut sessions: Vec<SessionId> = match self.stage() {
            Some(opening::Stage::Tab) => self
                .drawn_selection()
                .and_then(|s| self.session_of(s))
                .into_iter()
                .collect(),
            _ => workspace::visible_leaves(
                self.tab.as_ref().map(|t| &t.window),
                self.loose.and(self.leaf_in_view()),
                Overlay::None,
                true,
            )
            .into_iter()
            .filter_map(Selection::agent)
            .collect(),
        };
        sessions.sort_unstable();
        sessions.dedup();
        sessions
    }

    /// Whether the window was key as of its last activation change, as
    /// its own events told it.
    pub(crate) fn window_active(&self) -> bool {
        self.window_active
    }

    /// Tells each terminal view whether the window draws it, so a hidden
    /// one stops taking frames a while after.
    fn park_hidden(&mut self, cx: &mut Context<Self>) {
        let mut drawn = Vec::new();
        if self.host_visible() {
            if !self.panes_covered() {
                drawn = self.visible_terminals();
            }
            drawn.extend(self.popup.as_ref().and_then(|p| p.shown).map(|(id, _)| id));
        }
        for (id, mounted) in &self.terminals {
            let shown = drawn.contains(id);
            mounted
                .pane
                .update(cx, |pane, cx| pane.set_shown(shown, cx));
        }
    }

    /// The terminals the user can see now.
    fn in_view(&self) -> Vec<TerminalId> {
        self.visible_leaves()
            .into_iter()
            .filter_map(Selection::terminal)
            .collect()
    }

    /// What is selected in the main area: the selected pane's content, or
    /// what shows by itself. It says where the user is, as the sidebar marks
    /// it and Back returns to it. What acts on a chat asks
    /// [`Self::chat_in_view`].
    pub(crate) fn selected(&self) -> Option<Selection> {
        self.loose.or(self.place.as_ref().map(|p| p.shows))
    }

    /// The session whose chat the selected place shows, if it shows one:
    /// what keys, commands and menus for a chat act on. A page or panel may
    /// cover it.
    pub(crate) fn chat_in_view(&self) -> Option<SessionId> {
        self.selected().and_then(|s| self.session_of(s))
    }

    /// The session whose chat `selection` shows: an agent's own, or that of
    /// an automation's run.
    fn session_of(&self, selection: Selection) -> Option<SessionId> {
        selection.agent().or_else(|| self.run_chat(selection))
    }

    /// The chat in view, else what is selected: what has the keys while
    /// nothing covers it.
    fn leaf_in_view(&self) -> Option<Selection> {
        (self.chat_in_view().map(Selection::Agent)).or(self.selected())
    }

    /// The worktree the main area is in: a popup shell's, a new agent's.
    fn selected_worktree(&self) -> Option<WorktreeRef> {
        match self.loose {
            Some(_) => self.model.selected_worktree(self.leaf_in_view()),
            None => self.worktree.clone(),
        }
    }

    /// Clears the marks of the shells in view.
    fn mark_seen(&mut self) {
        for id in self.in_view() {
            if let Some(seen) = self.seen.get_mut(&id) {
                seen.mark = Mark::None;
            }
        }
    }

    fn mark(&self, id: TerminalId) -> Mark {
        self.seen.get(&id).map_or(Mark::None, |s| s.mark)
    }

    fn workspace_changed(&mut self, cx: &mut Context<Self>) {
        self.update_leaving(cx);
        if let Some(open) = &self.diagnostics {
            let config = self.app_config(cx);
            open.view
                .update(cx, |page, cx| page.set_config(config.as_ref(), cx));
        }
        self.sidebar_rev += 1;
        if self.host.id().is_local()
            && let Some(config) = self.app_config(cx)
        {
            let editor = crate::open_in::EditorConfig(config.editor);
            if cx.try_global() != Some(&editor) {
                cx.set_global(editor);
            }
            let prompt = crate::actions::commit::CommitPrompt(config.commit_prompt);
            if cx.try_global() != Some(&prompt) {
                cx.set_global(prompt);
            }
            let prompt = crate::changes::ReviewPrompt(config.review_prompt);
            if cx.try_global() != Some(&prompt) {
                cx.set_global(prompt);
            }
        }
        let hub = self.hub.read(cx);
        let Some((View::Workspace(view), _)) = hub.view(&self.workspace) else {
            cx.notify();
            return;
        };
        // The first profile learned is no switch from another.
        let reprofiled = self.profile.is_some() && view.profile != self.profile;
        let rescoped = view.profile != self.profile;
        if rescoped {
            self.previous_profile = std::mem::replace(&mut self.profile, view.profile.clone());
            self.model = self.scoped(None);
        }
        let mut recorded = (
            workspace::selected_worktree(view).cloned(),
            workspace::selected_place(view),
        );
        // A selection in a project another profile took since isn't shown.
        if let Some(w) = &recorded.0
            && !self.in_scope(&w.project)
        {
            recorded = (None, None);
        }
        // One removed since, or by another process, isn't a place: chasmd
        // never forgets a removed worktree's selection or layout.
        let stale = (recorded.0)
            .clone()
            .filter(|w| self.loaded && workspace::gone(&self.model, w));
        if stale.is_some() {
            recorded = (None, None);
        }
        // What the user picked shows at once, not once chasmd's record of
        // it comes back.
        let picked = (self.ops.picked_worktree())
            .filter(|w| self.in_scope(&w.project) && !workspace::gone(&self.model, w))
            .cloned();
        let worktree = picked.or_else(|| recorded.0.clone());
        let tab = worktree.as_ref().and_then(|w| {
            let layout = self.ops.picked(view.layouts.get(w)?);
            Some(split::Tab {
                worktree: w.clone(),
                rev: layout.rev,
                window: layout.window(layout.active?)?.clone(),
            })
        });
        let place = tab.as_ref().and_then(|tab| {
            Some(Place {
                worktree: tab.worktree.clone(),
                window: tab.window.id,
                pane: tab.window.selected,
                shows: tab.window.root.binding(tab.window.selected)?.into(),
            })
        });
        // The stored folds and text size, first; then another's, unless
        // the app's own are on their way. An unchanged `ui_state` leaves
        // those the app couldn't store in it.
        // `terminal.theme: ghostty`'s colours, per OS appearance.
        let terminal_colors = view.config.as_ref().map(|c| {
            (c.ghostty.as_deref()).map(|g| {
                (
                    style::terminal_scheme(&g.dark),
                    style::terminal_scheme(&g.light),
                )
            })
        });
        let theme_config = view
            .config
            .as_ref()
            .map(|c| (c.theme, c.light_theme, c.dark_theme));
        let custom_themes = view.config.as_ref().map(|c| c.custom_themes.clone());
        let spinner_config = view.config.as_ref().map(|c| (c.spinner, c.spinner_color));
        let mut text_size = self.text_size;
        text_size.base = (view.config.as_ref()).map_or(Ui::DEFAULT_TEXT_SIZE, |c| c.text_size);
        let terminal_font = (view.config.as_ref())
            .map(|c| c.terminal_font.clone())
            .unwrap_or_default();
        let mut terminal_size = self.terminal_size;
        terminal_size.base = terminal_font.size;
        if let Some(config) = &view.config {
            self.config_dismissed.read(&config.diagnostics);
        }
        let terminal_settings = chasm_terminal_view::TerminalSettings {
            cursor_blink: view.config.as_ref().is_some_and(|c| c.cursor_blink),
            option_as_meta: view.config.as_ref().is_some_and(|c| c.option_as_meta),
            copy_on_select: view.config.as_ref().is_none_or(|c| c.copy_on_select),
            padding_color: (view.config.as_ref())
                .map(|c| c.padding_color)
                .unwrap_or_default(),
        };
        let inactive_pane_opacity = style::InactivePaneOpacity(
            (view.config.as_ref()).map_or(Ui::DEFAULT_INACTIVE_PANE_OPACITY, |c| {
                c.inactive_pane_opacity
            }),
        );
        let detailed_steps =
            chat::DetailedSteps(view.config.as_ref().is_some_and(|c| c.detailed_steps));
        let idle_stop = sidebar::IdleStop(view.config.as_ref().and_then(|c| c.idle_stop_secs));
        self.bar_layout = (view.config.as_ref())
            .map(|c| c.status_bar.clone())
            .unwrap_or_default();
        self.usage_meters = (view.config.as_ref())
            .map(|c| c.usage_meters)
            .unwrap_or_default();
        let outside_processes = (view.config.as_ref())
            .map(|c| c.outside_processes)
            .unwrap_or_default();
        self.hide_project_chevrons =
            (view.config.as_ref()).is_some_and(|c| c.hide_project_chevrons);
        self.compact_worktrees = (view.config.as_ref()).is_some_and(|c| c.compact_worktrees);
        (self.project_icons).set_on(view.config.as_ref().is_none_or(|c| c.project_icons));
        (self.project_icons).set_side(
            (view.config.as_ref()).map_or(Ui::DEFAULT_PROJECT_ICON_SIZE, |c| c.project_icon_size),
        );
        let sidebar_sort = view.config.as_ref().map(|c| c.sidebar_sort);
        let interaction = (view.config.as_ref())
            .map(|c| (*c.interaction).clone())
            .unwrap_or_default();
        let new_keys = (interaction != self.interaction).then_some(interaction);
        if self.ui_state_seen.as_ref() != Some(&view.ui_state) || reprofiled {
            // Another profile's are another's entirely.
            let first = self.ui_state_seen.is_none() || reprofiled;
            self.ui_state_seen = Some(view.ui_state.clone());
            if first || (self.ui_sent.is_none() && !self.ui_dirty) {
                self.folds = Folds::parse(view.ui_state.as_deref());
                self.visits = Visits::parse(view.ui_state.as_deref());
                self.opened_files =
                    crate::opened_files::OpenedFiles::parse(view.ui_state.as_deref());
                self.devices.opened = device::Opened::parse(view.ui_state.as_deref());
                self.ui_dirty = false;
            }
            if reprofiled {
                self.visiting = None;
            }
        }
        // The sizes are the person's, not the profile's: a profile switch
        // leaves them be, and only another store of them moves them.
        if self.display_seen.as_ref() != Some(&view.display) {
            let first = self.display_seen.is_none();
            self.display_seen = Some(view.display.clone());
            if first || (self.display_sent.is_none() && !self.display_dirty) {
                text_size.offset = text_size::parse(view.display.as_deref());
                terminal_size.offset = text_size::parse_terminal(view.display.as_deref());
                self.pane_width = chat::PaneWidth::parse(view.display.as_deref());
                self.tree_share = crate::changes::TreeShare::parse(view.display.as_deref());
                self.changes_split.share =
                    changes_split::PanelShare::parse(view.display.as_deref());
                self.changes_prefs = crate::changes::ChangesPrefs::parse(view.display.as_deref());
                self.page_appearance = browser::PageAppearance::parse(view.display.as_deref());
                self.browser_divider
                    .read_device_share(view.display.as_deref());
                self.sidebar_hidden = sidebar::hidden_in(view.display.as_deref());
                self.sort_choice = sidebar::SortChoice::read(view.display.as_deref());
                self.display_dirty = false;
            }
        }
        if let Some(sort) = sidebar_sort {
            self.sidebar_sort_config = sort;
            // The config changed since the sort button chose: it wins.
            if self.sort_choice.is_some_and(|c| c.over != sort) {
                self.sort_choice = None;
                self.display_dirty = true;
            }
        }
        self.text_size = text_size;
        self.terminal_size = terminal_size;
        // A renamed tab, session, or project that went away takes its editor with it.
        let renamed_gone = self.renaming.as_ref().is_some_and(|r| match &r.target {
            RenameTarget::Tab { worktree, window } => view
                .layouts
                .get(worktree)
                .is_none_or(|l| l.window(*window).is_none()),
            RenameTarget::Session(session) => self.model.agent(*session).is_none(),
            RenameTarget::Project(project) => !self.model.projects.iter().any(|p| p.id == *project),
        });
        // Only chasmd moving on, not a pick of the app's showing or
        // giving way, takes the main area back from a loose selection.
        let moved = recorded != self.recorded;
        let left = worktree != self.worktree;
        if reprofiled {
            // The user left a page they switched away from.
            self.automations.shown = None;
            self.left_profile(cx);
        }
        // chasmd moved on, the app's doing or not: it shows what chasmd
        // selected. A selection sent before the loose pick doesn't undo
        // the pick.
        if moved
            && self.workspace_loaded
            && self.loose_after.is_empty()
            && self.loose.take().is_some()
        {
            self.focus_selected = true;
        }
        // The pane shown selected takes focus.
        if left || place != self.place {
            self.focus_selected = true;
        }
        if left {
            // A rename keeps what was typed; a worktree's popup goes with
            // its worktree, while the global popup stays. A session's
            // rename waiting for this move waits on, while a pending project
            // rename is abandoned if the user switches worktrees.
            let pending = self
                .pending_rename
                .clone()
                .filter(|p| matches!(p, rename::PendingRename::Session(_)));
            self.commit_rename(cx);
            self.pending_rename = pending;
            if self.popup.as_ref().is_some_and(|p| match &p.of {
                PopupOf::Worktree(w) => worktree.as_ref() != Some(w),
                PopupOf::Global(_) => false,
            }) {
                self.hide_popup(cx);
            }
        }
        // Another profile's global popup isn't this one's.
        if reprofiled && (self.popup.as_ref()).is_some_and(|p| matches!(p.of, PopupOf::Global(_))) {
            self.hide_popup(cx);
        }
        // chasmd moved, the app's doing or not: its project opens. Another
        // profile's selection shows its folds as they were.
        if moved
            && !reprofiled
            && self.workspace_loaded
            && let Some(w) = &recorded.0
        {
            self.unfold(&w.project);
        }
        // A worker selected under a folded lead shows its row, wherever
        // the selection came from.
        if (moved || place != self.place)
            && !reprofiled
            && self.workspace_loaded
            && let Some(selection) = place.as_ref().map(|p| p.shows)
        {
            self.unfold_workers_showing(selection, cx);
        }
        self.worktree = worktree;
        self.recorded = recorded;
        self.place = place;
        self.tab = tab;
        let shown = self.visited();
        traversal::observe(&mut self.traversal, shown);
        self.settle_preview(true);
        self.workspace_loaded = true;
        self.open_last_place();
        self.note_visit();
        self.keep_live_projects(cx);
        self.note_places(cx);
        self.save_ui_state(cx);
        self.save_display_state(cx);
        if self.host.id().is_local() {
            if let Some(colors) = terminal_colors {
                chasm_ui::theme::set_terminal_colors(colors, cx);
            }
            if let Some(themes) = custom_themes {
                chasm_ui::theme::set_custom_themes(themes, cx);
            }
            if let Some((theme, light_theme, dark_theme)) = theme_config {
                chasm_ui::theme::set_theme_config(theme, light_theme, dark_theme, cx);
            }
            if let Some((spinner, spinner_color)) = spinner_config {
                chasm_ui::theme::set_spinner_config(spinner, spinner_color, cx);
            }
            chasm_ui::theme::set_zoom(self.text_size.scale(), cx);
            chasm_ui::theme::set_terminal_offset(f32::from(self.terminal_size.offset), cx);
            if cx.try_global::<chat::PaneWidth>() != Some(&self.pane_width) {
                cx.set_global(self.pane_width);
            }
            if cx.try_global::<crate::changes::TreeShare>() != Some(&self.tree_share) {
                cx.set_global(self.tree_share);
            }
            if cx.try_global::<crate::changes::ChangesPrefs>() != Some(&self.changes_prefs) {
                cx.set_global(self.changes_prefs);
            }
            if cx.try_global::<browser::PageAppearance>() != Some(&self.page_appearance) {
                cx.set_global(self.page_appearance);
            }
            if cx.try_global::<chasm_terminal_view::TerminalSettings>() != Some(&terminal_settings)
            {
                cx.set_global(terminal_settings);
            }
            if cx.try_global::<chat::DetailedSteps>() != Some(&detailed_steps) {
                cx.set_global(detailed_steps);
            }
            if cx.try_global::<style::InactivePaneOpacity>() != Some(&inactive_pane_opacity) {
                cx.set_global(inactive_pane_opacity);
                // Chats are cached views: draw the unselected ones anew.
                let chats = (self.slots.values())
                    .filter_map(|slot| slot.chat.clone())
                    .chain(self.loose_chat.clone());
                for chat in chats.collect::<Vec<_>>() {
                    chat.update(cx, |_, cx| cx.notify());
                }
            }
            cx.set_global(idle_stop);
            if outside_processes != self.outside_processes {
                self.outside_processes = outside_processes;
                self.jobs_changed(cx);
            }
            chasm_ui::theme::set_terminal_font(terminal_font, cx);
            if let Some(interaction) = new_keys {
                cx.set_global(keys::OwnInteraction(interaction.clone()));
                self.set_interaction(interaction, cx);
                crate::keymap::apply(&self.keymap, cx);
            }
        } else if outside_processes != self.outside_processes {
            self.outside_processes = outside_processes;
            self.jobs_changed(cx);
        }
        if renamed_gone {
            self.renaming = None;
            self.focus_selected = true;
        }
        if rescoped {
            self.jobs_model_changed(cx);
            self.usage_model_changed(cx);
            if let Some(Selection::Automation { id, .. }) = self.loose
                && self.loaded
                && self.model.automation(id).is_none()
                && !self.keeps_unsaved(id, cx)
            {
                self.close_gone_automation(id, cx);
            }
        }
        self.send_layout(cx);
        self.run_pending_jump(cx);
        self.stale = stale;
        self.refresh_status(cx);
        self.leave_stale(cx);
        self.launch_views_changed(cx);
        cx.notify();
    }

    /// Moves chasmd's selection off [`Self::stale`] to a worktree that is
    /// listed, once chasmd takes actions and there is one. Tried once
    /// while it stays selected and gone, so a refused move doesn't repeat.
    fn leave_stale(&mut self, cx: &mut Context<Self>) {
        let Some(stale) = &self.stale else {
            self.left_stale = None;
            return;
        };
        if self.left_stale.as_ref() == Some(stale) || !self.hub.read(cx).state().can_act() {
            return;
        }
        if let Some(to) = workspace::fallback(&self.model, stale) {
            self.left_stale = Some(stale.clone());
            self.select_worktree(to, cx);
        }
    }

    /// Asks for a layout edit; it goes once its record's earlier ones are
    /// done.
    fn layout(&mut self, action: LayoutAction, cx: &mut Context<Self>) {
        self.layout_with_intent(action, AgentIntent::Chat, cx);
    }

    fn layout_with_intent(
        &mut self,
        action: LayoutAction,
        intent: AgentIntent,
        cx: &mut Context<Self>,
    ) {
        self.notice = None;
        if workspace::changes_selection(&action) {
            self.cancel_navigation();
        }
        let picks = workspace::selects(&action);
        match self.opens(&action, &intent, cx) {
            Some(opens) => self.ops.push_opening(action, intent, opens),
            None => self.ops.push_with_intent(action, intent),
        }
        self.send_layout(cx);
        if picks {
            self.workspace_changed(cx);
        }
    }

    /// Asks for a layout edit against revision `rev` of its record, which
    /// chasmd refuses once that record moved on.
    fn layout_pinned(&mut self, action: LayoutAction, rev: LayoutRev, cx: &mut Context<Self>) {
        self.notice = None;
        self.ops.push_pinned(action, rev);
        self.send_layout(cx);
    }

    /// Asks for a layout edit that brings `selection` into view. If chasmd
    /// can't find where to put it, it shows by itself.
    fn layout_showing(
        &mut self,
        action: LayoutAction,
        selection: Selection,
        cx: &mut Context<Self>,
    ) {
        self.notice = None;
        self.cancel_navigation();
        let opens = self.opens(&action, &AgentIntent::Chat, cx);
        let picks = workspace::selects(&action);
        self.ops.push_showing(action, selection, opens);
        self.send_layout(cx);
        if picks {
            self.workspace_changed(cx);
        }
    }

    /// Sends the layout edits that can go now, against the current view.
    /// A close goes once the drafts of the agents it closes are saved, so
    /// chasmd discards a blank tab's session only if it holds no draft.
    fn send_layout(&mut self, cx: &mut Context<Self>) {
        let closing = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), true)) => self.ops.closing(view),
            _ => return,
        };
        let actions = self.actions.clone();
        if !closing.is_empty() {
            actions.update(cx, |actions, cx| {
                for session in closing {
                    actions.flush(session, cx);
                }
            });
        }
        let ready = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), true)) => {
                let actions = actions.read(cx);
                self.ops.ready(view, |s| actions.readiness(s))
            }
            _ => return,
        };
        if let Some(why) = self.ops.take_blocked() {
            self.notice = Some(Notice::Failed(format!("It stays open: {why}.")));
            cx.notify();
        }
        if self.ops.take_outdated() > 0 {
            self.notice = Some(Notice::Failed(
                "The tab changed before it closed, so it stays open.".to_owned(),
            ));
            cx.notify();
        }
        self.hub.update(cx, |hub, _| {
            for (id, action) in ready {
                hub.act_with_id(id, action);
            }
        });
    }

    /// Opens the project and shows `worktree`'s active tab or empty state.
    fn select_worktree(&mut self, worktree: WorktreeRef, cx: &mut Context<Self>) {
        if self.worktree_elsewhere(&worktree, None, cx) {
            return;
        }
        self.select_worktree_showing(worktree, None, cx);
        self.note_pick();
    }

    /// Selects `worktree` to bring `shows` into view; if chasmd no longer
    /// finds the worktree, `shows` shows by itself.
    fn select_worktree_showing(
        &mut self,
        worktree: WorktreeRef,
        shows: Option<Selection>,
        cx: &mut Context<Self>,
    ) {
        if self.switch_pending() {
            return;
        }
        self.close_page(cx);
        // Another selection puts a maximised browser back once it shows.
        if self.loose.is_none()
            && self.worktree.as_ref() == Some(&worktree)
            && shows.is_none_or(|s| self.selected() == Some(s))
        {
            self.unmaximise_beside(cx);
        }
        self.traversal = None;
        self.commit_rename(cx);
        self.leave_loose(cx);
        self.showing = shows;
        self.unfold(&worktree.project);
        self.save_ui_state(cx);
        let action = LayoutAction::SelectWorktree {
            worktree,
            base_rev: None,
        };
        match shows {
            Some(selection) => self.layout_showing(action, selection, cx),
            None => self.layout(action, cx),
        }
    }

    /// Stops showing an agent or shell outside every worktree.
    fn leave_loose(&mut self, cx: &mut Context<Self>) {
        self.loose_after.clear();
        if self.loose.take().is_some() {
            self.focus_selected = true;
            self.refresh_status(cx);
            cx.notify();
        }
    }

    /// Shows `session`'s chat where it is in view already, else as
    /// [`Self::show`] does: for what acts in the chat, wherever it shows.
    fn show_chat(&mut self, session: SessionId, cx: &mut Context<Self>) {
        let here = (self.selected()).filter(|_| self.chat_in_view() == Some(session));
        self.show(here.unwrap_or(Selection::Agent(session)), cx);
    }

    /// Shows an agent or shell: the pane that shows it, else a new tab of
    /// its worktree. One outside every worktree shows by itself.
    fn show(&mut self, selection: Selection, cx: &mut Context<Self>) {
        // The chat it shows, where that is known already.
        let chat = self.session_of(selection);
        if (self.menu_for.as_ref()).is_some_and(|(session, _)| chat != Some(*session)) {
            self.menu_for = None;
        }
        // A subagent on its way waits for its own session alone, through
        // the profile switch or layout change showing it.
        if (self.pending_subagent.as_ref()).is_some_and(|open| chat != Some(open.session)) {
            self.pending_subagent = None;
        }
        if (self.pending_turn.as_ref()).is_some_and(|(session, _)| chat != Some(*session)) {
            self.pending_turn = None;
        }
        if (self.pending_message.as_ref()).is_some_and(|m| chat != Some(m.session)) {
            self.pending_message = None;
        }
        if (self.pending_cmd.as_ref()).is_some_and(|p| chat != Some(p.session())) {
            self.pending_cmd = None;
        }
        let selection = self.all.shown_as(selection);
        // Another profile's shows once the window shows that profile.
        if self.jump_elsewhere(selection, cx) || self.switch_pending() {
            return;
        }
        self.close_page(cx);
        self.traversal = None;
        self.commit_rename(cx);
        // Now, so a reveal of its line finds it.
        if self.unfold_workers_showing(selection, cx) {
            self.save_ui_state(cx);
        }
        if let Selection::Automation { .. } = selection {
            self.show_loose(selection, cx);
            return;
        }
        let found = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), _)) => workspace::find(view, selection),
            _ => None,
        };
        // A tab of another profile's project isn't this profile's to show.
        let found = found.filter(|place| self.in_scope(&place.worktree.project));
        if let Some(place) = found {
            // A saved pane can outlive its checkout. Selecting that checkout
            // would send the workspace back to a live fallback instead.
            if self.loaded && workspace::gone(&self.model, &place.worktree) {
                self.unfold(&place.worktree.project);
                self.show_loose(selection, cx);
                return;
            }
            self.show_place(place, Some(selection), cx);
            self.note_pick();
            return;
        }
        // A side chat shows beside its parent, as chasmd places it. One
        // already in a pane, of a project this profile doesn't show, isn't
        // asked for again: chasmd would only answer with that pane.
        if let Selection::Agent(session) = selection
            && self.side_chat_row(session).is_some()
            && !self.placed(session, cx)
        {
            self.reopen_side_chat(session, cx);
            return;
        }
        let Some(worktree) = self.model.selected_worktree(Some(selection)) else {
            self.show_loose(selection, cx);
            return;
        };
        if !self.lists_current(cx) {
            self.notice = Some(Notice::Failed(
                "Opening it in a tab waits until chasmd is back.".to_owned(),
            ));
            cx.notify();
            return;
        }
        let target = workspace::target(&worktree);
        let action = match selection.binding() {
            Some(Binding::Agent { session }) => LayoutAction::OpenAgent { target, session },
            Some(binding @ Binding::Terminal { .. }) => LayoutAction::Place {
                target,
                resource: PlaceResource::Existing { binding },
                at: Placement::NewTab {
                    name: None,
                    activate: true,
                },
            },
            None => return self.show_loose(selection, cx),
        };
        self.layout_showing(action, selection, cx);
        self.select_worktree_showing(worktree, Some(selection), cx);
    }

    /// Selects an existing pane. Only an explicit open may fall back to
    /// showing the resource by itself if its worktree disappears.
    fn show_place(&mut self, place: Place, fallback: Option<Selection>, cx: &mut Context<Self>) {
        let shown = self.loose.is_none() && self.place.as_ref() == Some(&place);
        self.leave_loose(cx);
        // Even when it shows already, a selection on its way may move away.
        self.layout(
            LayoutAction::SelectPane {
                target: workspace::target(&place.worktree),
                window: place.window,
                pane: place.pane,
            },
            cx,
        );
        self.select_worktree_showing(place.worktree, fallback, cx);
        if shown {
            self.focus_selected = true;
        }
        cx.notify();
    }

    /// Whether the sidebar has a row for `selection`.
    fn listed(&self, selection: Selection) -> bool {
        match selection {
            Selection::Agent(id) => self.model.agent(id).is_some(),
            Selection::Terminal(id) => self.model.shell(id).is_some(),
            Selection::Automation { id, .. } => self.model.automation(id).is_some(),
        }
    }

    fn unfold_automations(&mut self, cx: &mut Context<Self>) {
        if self.folds.unfold_automations() {
            self.ui_dirty = true;
            self.save_ui_state(cx);
            cx.notify();
        }
    }

    /// Shows an agent or shell by itself, outside any tab: no tab can
    /// show it, as when its worktree is gone.
    fn show_loose(&mut self, selection: Selection, cx: &mut Context<Self>) {
        if let Selection::Automation { .. } = selection {
            self.unfold_automations(cx);
            // The section of all machines folds as this one's.
            if let Some(local) =
                (self.peers.get(&HostId::Local)).filter(|_| !self.host.id().is_local())
            {
                cx.defer(move |cx| local.update(cx, |s, cx| s.unfold_automations(cx)));
            }
        } else if let Some(project) = self.model.project_of(selection).cloned() {
            self.unfold(&project);
            self.save_ui_state(cx);
        }
        self.unmaximise_beside(cx);
        if !self.is_opening(selection) {
            self.stop_typing_ahead(cx);
        }
        self.notice = None;
        self.showing = Some(selection);
        self.recovery = None;
        self.returning = None;
        self.loose = Some(selection);
        self.settle_automation();
        self.loose_after = self.ops.supersede_selections();
        self.focus_selected = true;
        self.note_visit();
        self.save_ui_state(cx);
        self.refresh_status(cx);
        cx.notify();
    }

    /// Notes where the user is now in [`Self::visits`], once the window
    /// knows its profile's projects and what it shows.
    fn note_visit(&mut self) {
        self.forget_left_line();
        self.note_navigation();
        if !self.workspace_loaded || !self.loaded || self.switch_pending() {
            return;
        }
        let (project, worktree, shows) = match self.loose {
            // It stands over the projects: a project goes on where the
            // user was in it.
            Some(Selection::Automation { .. }) => return,
            Some(loose) => {
                let Some(project) = self.model.project_of(loose) else {
                    return;
                };
                (project.clone(), None, Some(loose))
            }
            None => {
                let Some(w) = &self.worktree else {
                    return;
                };
                let shows = self.place.as_ref().map(|p| p.shows);
                (w.project.clone(), Some(w.path.clone()), shows)
            }
        };
        if !self.model.projects.iter().any(|p| p.id == project) {
            return;
        }
        let from = self.visiting.as_ref();
        if self
            .visits
            .record(from, &project, worktree, shows, sidebar::now_ms())
        {
            self.ui_dirty = true;
        }
        self.visiting = Some(project);
    }

    /// The project the window shows: that of the agent or shell outside
    /// every tab, else of the selected worktree.
    pub(super) fn current_project(&self) -> Option<ProjectId> {
        match self.loose {
            Some(loose) => self.model.project_of(loose).cloned(),
            None => self.worktree.as_ref().map(|w| w.project.clone()),
        }
    }

    /// Switches to `project` where the user was in it, else to its most
    /// recent agent or shell, else to its main worktree.
    pub(super) fn switch_project(&mut self, project: ProjectId, cx: &mut Context<Self>) {
        let view = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), _)) => Some(view),
            _ => None,
        };
        let resume = visits::resume(&project, self.visits.get(&project), &self.model, view);
        let line = match resume {
            Some(Resume::Show(selection)) => {
                self.show(selection, cx);
                sidebar::RevealTarget::Selection(selection)
            }
            Some(Resume::Worktree(worktree)) => {
                self.select_worktree(worktree.clone(), cx);
                sidebar::RevealTarget::Worktree(worktree)
            }
            None => return self.hint("That project has nothing to show.", cx),
        };
        self.reveal_in_project(sidebar::Reveal::of(line).under(project), cx);
    }

    /// The project visited before this one that the sidebar lists.
    pub(super) fn last_project(&self, cx: &App) -> Option<ProjectId> {
        let current = self.current_project();
        let listed = self.all_projects(cx);
        (listed.projects.iter())
            .map(|p| &p.group.id)
            .filter(|id| Some(*id) != current.as_ref())
            .filter_map(|id| Some((self.visits.get(id)?.at_ms, id)))
            // The first of the latest, as the switcher lists them.
            .min_by_key(|(at, _)| std::cmp::Reverse(*at))
            .map(|(_, id)| id.clone())
    }

    fn tab_event(&mut self, event: TabEvent, window: &mut Window, cx: &mut Context<Self>) {
        // What is on its way may show the tabs of the worktree it opens in.
        let Some(worktree) = self.staged_worktree().or(self.worktree.as_ref()).cloned() else {
            return;
        };
        let target = workspace::target(&worktree);
        // Any other click in the strip ends a rename, keeping its name.
        if self
            .renaming
            .as_ref()
            .is_some_and(|r| r.tab().is_none_or(|(_, w)| event != TabEvent::Rename(w)))
        {
            self.commit_rename(cx);
        }
        match event {
            TabEvent::Select(id) => {
                self.showing = None;
                self.traversal = None;
                self.leave_loose(cx);
                // A click on the selected tab gives its pane focus again;
                // another tab's pane takes it once it shows. It's sent even
                // then: a selection on its way may be about to move away.
                if self.place.as_ref().is_some_and(|p| p.window == id) {
                    self.unmaximise_beside(cx);
                    self.focus_selected = true;
                }
                self.layout(LayoutAction::SelectTab { target, window: id }, cx);
                self.note_pick();
                cx.notify();
            }
            TabEvent::Close(id, panes) => {
                if self.lists_current(cx) {
                    self.closing_panes(&worktree, id, &panes, cx);
                    self.notice = None;
                    self.ops.push_close(target, id, panes);
                    self.send_layout(cx);
                }
            }
            TabEvent::Rename(id) if self.renaming.is_none() => {
                self.start_rename(worktree, id, window, cx)
            }
            TabEvent::Rename(_) => {}
            TabEvent::NewTab(at) => {
                self.sidebar_event(SidebarEvent::OpenMenu(MenuTarget::NewTab(worktree), at), cx)
            }
            TabEvent::TogglePopup => self.toggle_popup(window, cx),
            TabEvent::DragOver(at) => {
                if self.tab_drop.as_ref() != Some(&at) {
                    self.tab_drop = Some(at);
                    cx.notify();
                }
            }
            TabEvent::Drop(id, fallback) => self.tab_dropped(worktree, id, fallback, cx),
            TabEvent::Menu(id, at) => {
                if let Some(session) = self.tab_session(&worktree, id, cx) {
                    self.sidebar_event(
                        SidebarEvent::OpenMenu(MenuTarget::Session(session), at),
                        cx,
                    );
                }
            }
        }
    }

    /// Whether chasmd takes actions and what the sidebar lists is current,
    /// whatever chat loads.
    fn lists_current(&self, cx: &App) -> bool {
        (self.hub.read(cx)).current(&[&self.index, &self.workspace])
    }

    /// Does what the clicks made while a chat loaded asked for, once it
    /// has. Those the connection was lost under are dropped.
    fn take_waiting_clicks(&mut self, cx: &mut Context<Self>) {
        if self.waiting_clicks.is_empty() {
            return;
        }
        if !self.lists_current(cx) {
            self.waiting_clicks.clear();
        } else if self.hub.read(cx).state().can_act() {
            for event in std::mem::take(&mut self.waiting_clicks) {
                self.sidebar_event(event, cx);
            }
        }
    }

    fn sidebar_event(&mut self, event: SidebarEvent, cx: &mut Context<Self>) {
        if event.waits_to_act() && !self.hub.read(cx).state().can_act() && self.lists_current(cx) {
            self.waiting_clicks.push(event);
            return;
        }
        match event {
            SidebarEvent::Select(selection) => {
                self.chosen.clear();
                self.chosen_worktrees.clear();
                self.picked_again(selection, cx);
                self.show(selection, cx)
            }
            SidebarEvent::Choose(session, how) => self.choose(session, how, cx),
            SidebarEvent::ChooseWorktree(worktree, how) => self.choose_worktree(worktree, how, cx),
            SidebarEvent::OpenSubagent(open) => self.open_subagent(open, cx),
            SidebarEvent::SelectWorktree(worktree) => {
                self.chosen.clear();
                self.chosen_worktrees.clear();
                self.select_worktree(worktree, cx)
            }
            SidebarEvent::NewAgentIn(worktree) => {
                if self.model.worktree(&worktree).is_some() {
                    self.open_in(worktree, Opens::Agent, cx);
                }
            }
            SidebarEvent::NewShell(worktree) => self.new_shell(worktree, cx),
            SidebarEvent::OpenBranch(project) => {
                self.pending_sheet = Some(PendingSheet::Branches(project));
                cx.notify();
            }
            SidebarEvent::CloseShell(id) => self.close_shell(id, cx),
            SidebarEvent::ToggleFold(project) => {
                self.folds.toggle_fold(&project);
                self.ui_dirty = true;
                self.save_ui_state(cx);
                cx.notify();
            }
            SidebarEvent::ToggleWorkers(lead) => {
                self.folds.toggle_workers(lead);
                // Leads archived or gone since keep no fold.
                if self.loaded {
                    let model = &self.model;
                    (self.folds.workers_folded)
                        .retain(|id| model.agent(*id).is_some_and(|a| !a.archived()));
                }
                self.ui_dirty = true;
                self.save_ui_state(cx);
                cx.notify();
            }
            SidebarEvent::ShowWorkers(lead) => {
                if self.folds.unfold_workers(lead) {
                    self.ui_dirty = true;
                    self.save_ui_state(cx);
                    cx.notify();
                }
            }
            SidebarEvent::ToggleQuiet(project) => {
                self.folds.toggle_quiet(&project);
                self.ui_dirty = true;
                self.save_ui_state(cx);
                cx.notify();
            }
            SidebarEvent::ToggleSnoozed => {
                self.folds.toggle_snoozed();
                self.ui_dirty = true;
                self.save_ui_state(cx);
                cx.notify();
            }
            SidebarEvent::ToggleAutomations => {
                self.folds.toggle_automations();
                self.ui_dirty = true;
                self.save_ui_state(cx);
                cx.notify();
            }
            SidebarEvent::Automation(id, act) => self.do_with_automation(id, act, cx),
            SidebarEvent::StopRun(run) => self.stop_automation_run(run, cx),
            SidebarEvent::DragOver(at) => self.project_dragged(at, cx),
            SidebarEvent::DropProject(project, fallback) => {
                self.project_dropped(project, fallback, cx)
            }
            SidebarEvent::DragWorktreeOver(at) => {
                if self.worktree_drop.as_ref() != Some(&at) {
                    self.worktree_drop = Some(at);
                    cx.notify();
                }
            }
            SidebarEvent::DropWorktree(worktree, fallback) => {
                self.worktree_dropped(worktree, fallback, cx)
            }
            SidebarEvent::DragTabOver(at) => {
                if self.tab_drop.as_ref() != Some(&at) {
                    self.tab_drop = Some(at);
                    cx.notify();
                }
            }
            SidebarEvent::DropTab(worktree, window, fallback) => {
                self.tab_dropped(worktree, window, fallback, cx)
            }
            SidebarEvent::NextAttention(rank) => {
                // Selecting a row while switching would ask to switch back.
                if !self.switch_pending() && !(self.all.multi() && self.profile.is_none()) {
                    self.next_attention(Some(rank), cx);
                }
            }
            SidebarEvent::ToggleFocus => self.toggle_focus(cx),
            SidebarEvent::ShowAllProjects => self.set_focused(false, cx),
            // It needs the window, so it is taken where it arrives.
            SidebarEvent::OpenProject
            | SidebarEvent::SelectProject(_)
            | SidebarEvent::Search
            | SidebarEvent::History
            | SidebarEvent::Settings
            | SidebarEvent::OpenChanges(..)
            | SidebarEvent::OpenReview(_)
            | SidebarEvent::OpenMerge(..)
            | SidebarEvent::OpenPort { .. }
            | SidebarEvent::HideSidebar
            | SidebarEvent::Mention(_)
            | SidebarEvent::MentionWorktree(_)
            | SidebarEvent::OpenGithub(..)
            | SidebarEvent::ToggleProfileSwitcher => {}
            SidebarEvent::UpdateMain(worktree) => self.update_main_in(worktree, false, cx),
            SidebarEvent::Act(session, op) => self.focus_act(session, op, cx),
            // The render that opens a pending Remove sheet shows the one
            // running in the background instead.
            SidebarEvent::ShowWorktreeOp(worktree) => {
                self.pending_sheet = Some(PendingSheet::Remove {
                    worktree,
                    merge: false,
                });
                cx.notify();
            }
            SidebarEvent::OpenMenu(target, at) => {
                // The lines chosen, as the sidebar lists them now.
                let target = match target {
                    MenuTarget::Sessions(_) => MenuTarget::Sessions(self.chosen_listed(cx)),
                    MenuTarget::Worktrees(_) => {
                        MenuTarget::Worktrees(self.chosen_worktrees_listed(cx))
                    }
                    target => target,
                };
                // The press that opens it closed it.
                if chasm_ui::menu::closed_by(&target, at, cx) {
                    return;
                }
                self.worktree_hover.update(cx, |h, cx| h.dismiss(false, cx));
                if let MenuTarget::Session(id) = target {
                    self.ask_move_options(id, cx);
                }
                self.menus_opened += 1;
                self.menu = Some(OpenMenu {
                    target,
                    at,
                    opened: sidebar::local_now(),
                    key: self.menus_opened,
                    picks: None,
                    start: None,
                    search: Default::default(),
                    time: Default::default(),
                });
                cx.notify();
            }
            SidebarEvent::CommitRename => self.commit_rename(cx),
            SidebarEvent::CancelRename => self.cancel_rename(cx),
        }
    }

    /// Whether a terminal has the keys.
    fn terminal_focused(&self, window: &Window, cx: &App) -> bool {
        (self.terminals.values()).any(|m| m.pane.focus_handle(cx).contains_focused(window, cx))
    }

    /// ⌘= (`Some(true)`), ⌘- (`Some(false)`) or ⌘0 (`None`): the size of
    /// the terminal with focus, else of the UI's text, a step larger,
    /// smaller or back at its configured size.
    pub(super) fn step_size(
        &mut self,
        larger: Option<bool>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let terminal = self.terminal_focused(window, cx);
        if !self.host.id().is_local() {
            return cx.emit(WindowEvent::StepSize { terminal, larger });
        }
        if let Some(said) = self.step_size_of(terminal, larger, cx) {
            self.hint(said, cx);
        }
    }

    /// Steps the terminals' size or the UI's text, which are of this
    /// machine for every host, and gives what to say of it.
    fn step_size_of(
        &mut self,
        terminal: bool,
        larger: Option<bool>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        match terminal {
            true => self.step_terminal_size(larger, cx),
            false => self.step_text_size(larger, cx),
        }
    }

    /// [`Self::step_text_size`] for the terminals' size, which the UI's
    /// text size leaves alone.
    fn step_terminal_size(
        &mut self,
        larger: Option<bool>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        if !self.host.id().is_local() || !self.workspace_loaded {
            return None;
        }
        let next = match larger {
            Some(up) => self.terminal_size.step(up),
            None => Some(self.terminal_size.reset()),
        };
        let Some(next) = next else {
            let limit = if larger == Some(true) {
                "largest"
            } else {
                "smallest"
            };
            let size = self.terminal_size.size();
            return Some(format!("Terminal size {size}pt, the {limit}"));
        };
        if next != self.terminal_size {
            self.terminal_size = next;
            chasm_ui::theme::set_terminal_offset(f32::from(next.offset), cx);
            self.display_dirty = true;
            self.save_display_state(cx);
        }
        Some(format!("Terminal size {}pt", next.size()))
    }

    /// ⌘= (`Some(true)`), ⌘- (`Some(false)`) or ⌘0 (`None`): the text
    /// size a step larger, smaller or back at `ui.text_size`, and stored.
    /// Gives what to say of it.
    fn step_text_size(&mut self, larger: Option<bool>, cx: &mut Context<Self>) -> Option<String> {
        // Until the workspace is in, neither the size to step from nor the
        // state to keep it in is known.
        if !self.host.id().is_local() || !self.workspace_loaded {
            return None;
        }
        let next = match larger {
            Some(up) => self.text_size.step(up),
            None => Some(self.text_size.reset()),
        };
        let Some(next) = next else {
            let limit = if larger == Some(true) {
                "largest"
            } else {
                "smallest"
            };
            let percent = self.text_size.percent();
            return Some(format!("Text size {percent}%, the {limit}"));
        };
        if next != self.text_size {
            self.text_size = next;
            chasm_ui::theme::set_zoom(next.scale(), cx);
            self.display_dirty = true;
            self.save_display_state(cx);
        }
        Some(format!("Text size {}%", next.percent()))
    }

    /// Turns focus mode on or off, to be stored.
    fn set_focused(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.folds.focused != on {
            self.folds.focused = on;
            self.ui_dirty = true;
            self.save_ui_state(cx);
            cx.notify();
        }
    }

    /// Focus on the project in view, or list every project again.
    /// With no listed project in view there is none to focus on, and
    /// focus mode, on or off, stays as it is.
    pub(super) fn toggle_focus(&mut self, cx: &mut Context<Self>) {
        if let Some(why) = self.focus_blocked(cx) {
            return self.hint(why, cx);
        }
        let focused = self.focus_model(cx).focused;
        self.set_focused(!focused, cx);
    }

    /// Focus mode on `project`, going to it unless it is in view: to its
    /// first worktree with tabs, else with lines, else its main one.
    fn focus_on(&mut self, project: ProjectId, cx: &mut Context<Self>) {
        if self.project_in_view() != Some(&project) {
            let busy = (self.all_projects(cx).projects.iter())
                .find(|p| p.group.id == project)
                .and_then(|p| {
                    (p.cards.iter().find(|c| c.open))
                        .or_else(|| p.cards.iter().find(|c| !c.lines.is_empty()))
                })
                .map(|c| c.worktree.clone());
            let Some(worktree) = busy.or_else(|| self.main_worktree(&project)) else {
                return;
            };
            self.select_worktree(worktree, cx);
        }
        self.set_focused(true, cx);
    }

    /// Unfolds the workers hiding the line that shows `selection`, to be
    /// stored; whether they were folded.
    fn unfold_workers_showing(&mut self, selection: Selection, cx: &mut Context<Self>) -> bool {
        let Some(lead) = self.focus_model(cx).folded_lead_of(selection) else {
            return false;
        };
        self.folds.unfold_workers(lead);
        self.ui_dirty = true;
        true
    }

    /// Unfolds `project`, to be stored.
    fn unfold(&mut self, project: &ProjectId) {
        if self.folds.unfold(project) {
            self.ui_dirty = true;
        }
    }

    /// Stores the folds and the text size if they changed, one
    /// `SetUiState` at a time, into the `ui_state` as last seen so the
    /// rest of it stays. A `ui_state` the app can't read keeps them in the
    /// app alone.
    fn save_ui_state(&mut self, cx: &mut Context<Self>) {
        if !self.ui_dirty || self.ui_sent.is_some() || !self.workspace_loaded {
            return;
        }
        let hub = self.hub.read(cx);
        if !hub.state().connected() {
            return;
        }
        let Some((View::Workspace(view), true)) = hub.view(&self.workspace) else {
            return;
        };
        let current = view.ui_state.as_deref();
        // The profile the patched state is of, even if another becomes
        // active before chasmd stores it.
        let profile = view.profile.clone();
        self.ui_dirty = false;
        let Some(blob) = (self.folds.patch(current))
            .and_then(|blob| self.visits.patch(Some(&blob)))
            .and_then(|blob| self.opened_files.patch(Some(&blob)))
            .and_then(|blob| self.devices.opened.patch(Some(&blob)))
        else {
            return;
        };
        if Some(blob.as_str()) == current {
            return;
        }
        let action = Action::SetUiState {
            ui_state: blob,
            profile,
        };
        self.ui_sent = Some(self.act_then(action, cx, Self::ui_state_saved));
    }

    /// Stores the sizes, the agent pane's width and the changes tree's
    /// share if they changed, one `SetDisplayState` at a time, into the
    /// `display` as last seen so the rest of it stays.
    fn save_display_state(&mut self, cx: &mut Context<Self>) {
        if !self.host.id().is_local()
            || !self.display_dirty
            || self.display_sent.is_some()
            || !self.workspace_loaded
        {
            return;
        }
        let hub = self.hub.read(cx);
        if !hub.state().connected() {
            return;
        }
        let Some((View::Workspace(view), true)) = hub.view(&self.workspace) else {
            return;
        };
        let current = view.display.as_deref();
        self.display_dirty = false;
        let Some(blob) = text_size::patch(self.text_size.offset, current)
            .and_then(|blob| text_size::patch_terminal(self.terminal_size.offset, Some(&blob)))
            .and_then(|blob| self.pane_width.patch(Some(&blob)))
            .and_then(|blob| self.tree_share.patch(Some(&blob)))
            .and_then(|blob| self.changes_split.share.patch(Some(&blob)))
            .and_then(|blob| self.changes_prefs.patch(Some(&blob)))
            .and_then(|blob| self.page_appearance.patch(Some(&blob)))
            .and_then(|blob| self.browser_divider.patch_device_share(Some(&blob)))
            .and_then(|blob| sidebar::patch_hidden(self.sidebar_hidden, Some(&blob)))
            .and_then(|blob| sidebar::SortChoice::patch(self.sort_choice, Some(&blob)))
        else {
            return;
        };
        if Some(blob.as_str()) == current {
            return;
        }
        let action = Action::SetDisplayState { display: blob };
        self.display_sent = Some(self.act_then(action, cx, Self::display_state_saved));
    }

    /// chasmd answered the `SetDisplayState` `id`, unless another was sent
    /// since.
    fn display_state_saved(&mut self, id: ActionId, result: ActResult, cx: &mut Context<Self>) {
        if self.display_sent != Some(id) {
            return;
        }
        self.display_sent = None;
        if let ActResult::Rejected { reason } = &result {
            self.notice = Some(Notice::Failed(format!(
                "Couldn't keep the sizes: {}",
                describe(reason)
            )));
            cx.notify();
        }
        self.save_display_state(cx);
    }

    /// chasmd answered the `SetUiState` `id`, unless another was sent since.
    fn ui_state_saved(&mut self, id: ActionId, result: ActResult, cx: &mut Context<Self>) {
        if self.ui_sent != Some(id) {
            return;
        }
        self.ui_sent = None;
        if let ActResult::Rejected { reason } = &result {
            self.notice = Some(Notice::Failed(format!(
                "Couldn't keep the folds: {}",
                describe(reason)
            )));
            cx.notify();
        }
        // What changed meanwhile.
        self.save_ui_state(cx);
    }

    /// [`SyncHub::act_then`] for this window: `reply` is dropped if the
    /// window is gone when the result arrives.
    pub(super) fn act_then(
        &mut self,
        action: Action,
        cx: &mut Context<Self>,
        reply: impl FnOnce(&mut Self, ActionId, ActResult, &mut Context<Self>) + 'static,
    ) -> ActionId {
        let this = cx.weak_entity();
        self.hub
            .update(cx, |hub, _| hub.act_then(action, this, reply))
    }

    /// Snoozes, wakes, archives or restores the session.
    fn focus_act(&mut self, session: SessionId, op: FocusOp, cx: &mut Context<Self>) {
        let title = sidebar::model::agent_name(self.model.agent(session));
        if op == FocusOp::Restore {
            self.restoring.insert(session);
        }
        self.actions
            .update(cx, |a, cx| a.focus_act(session, title, op, cx));
    }

    /// Does `op` to each session as one batch, which one undo undoes, and
    /// lets go of the lines chosen: once chasmd answered, for an `op` that
    /// takes them away, so they don't change before they go.
    fn focus_act_all(&mut self, sessions: Vec<SessionId>, op: FocusOp, cx: &mut Context<Self>) {
        let sessions = (sessions.into_iter())
            .map(|id| (id, sidebar::model::agent_name(self.model.agent(id))))
            .collect();
        let goes = matches!(op, FocusOp::Archive | FocusOp::Snooze(_));
        self.actions
            .update(cx, |a, cx| a.focus_group(sessions, op, cx));
        let actions = self.actions.read(cx).focus();
        let waits = goes && self.chosen.ids().iter().any(|id| actions.is_pending(*id));
        match waits {
            true => self.chosen.let_go_later(),
            false => _ = self.chosen.clear(),
        }
        // Choosing the lines took the keys from the chat, which stays in view.
        if matches!(op, FocusOp::Snooze(_)) {
            self.focus_selected = true;
        }
    }

    /// Starts a fork in a new tab and shows it once chasmd made it.
    /// For a reply fork, `chat` marks the reply pending until chasmd answers.
    pub(super) fn fork(
        &mut self,
        session: SessionId,
        at: Option<ItemId>,
        chat: &Entity<ChatView>,
        cx: &mut Context<Self>,
    ) {
        if !self.lists_current(cx) || self.forking.is_some() {
            return;
        }
        self.notice = None;
        chat.update(cx, |chat, cx| chat.set_forking(at.clone(), cx));
        let action = Action::ForkSession { session, at };
        let id = self.act_then(action, cx, Self::forked);
        self.forking = Some((id, chat.downgrade()));
        self.await_chat(Some(id), ChatAhead::of("Forking the chat…"), Spot::Tab, cx);
        cx.notify();
    }

    /// Starts an agent of `to` that carries on `session`'s conversation,
    /// in a new tab beside it, and shows it once chasmd made it.
    fn hand_over(&mut self, session: SessionId, to: Harness, cx: &mut Context<Self>) {
        if !self.lists_current(cx) || self.handing_over.is_some() {
            return;
        }
        self.notice = None;
        let action = Action::HandOver { session, to };
        let id = self.act_then(action, cx, Self::handed_over);
        self.handing_over = Some(id);
        let says = format!("Handing over to {}…", crate::harness::short_name(to));
        self.await_chat(Some(id), ChatAhead::of(says), Spot::Tab, cx);
        cx.notify();
    }

    /// Starts an agent in a new tab of `worktree`, and shows it.
    pub(super) fn place_agent(&mut self, worktree: WorktreeRef, cx: &mut Context<Self>) {
        self.place_agent_with_intent(worktree, AgentIntent::Chat, cx);
    }

    fn place_agent_with_intent(
        &mut self,
        worktree: WorktreeRef,
        intent: AgentIntent,
        cx: &mut Context<Self>,
    ) {
        if !self.lists_current(cx) {
            return;
        }
        // A page or a loose session can cover even the selected worktree.
        let select = self.page_open() || self.shown_worktree() != Some(&worktree);
        let harness = match &intent {
            AgentIntent::Prefill(prefill) => prefill.harness,
            _ => None,
        }
        .unwrap_or_else(|| self.new_harness(Some(&worktree.project), cx));
        self.layout_with_intent(
            LayoutAction::Place {
                target: workspace::target(&worktree),
                resource: PlaceResource::Agent {
                    cwd: None,
                    harness,
                    ask_approvals: false,
                    last_picked: intent.last_picked(),
                },
                at: Placement::NewTab {
                    name: None,
                    activate: true,
                },
            },
            intent,
            cx,
        );
        if select {
            self.select_worktree(worktree, cx);
        }
    }

    /// Starts an agent in a new tab of the selected worktree, or of the
    /// default one when none is. Outside every worktree, it starts where
    /// the shown agent works.
    fn new_agent(&mut self, cx: &mut Context<Self>) {
        self.new_agent_with_intent(AgentIntent::Chat, cx);
    }

    fn new_agent_with_intent(&mut self, intent: AgentIntent, cx: &mut Context<Self>) {
        self.commit_rename(cx);
        if !self.lists_current(cx) || self.new_agent.is_some() || self.modal_open() {
            return;
        }
        let worktree = match &self.loose {
            Some(_) => None,
            None => self
                .worktree
                .clone()
                .filter(|w| self.listed_in_sidebar(w, cx))
                .or_else(|| {
                    let target = self.sidebar_agent_target(None, &intent, cx)?;
                    let worktree = WorktreeRef {
                        project: target.project?,
                        path: target.cwd,
                    };
                    self.model.worktree(&worktree).map(|_| worktree)
                }),
        };
        if let Some(worktree) = worktree {
            self.place_agent_with_intent(worktree, intent, cx);
            return;
        }
        let Some(target) = self.sidebar_agent_target(self.leaf_in_view(), &intent, cx) else {
            self.notice = Some(Notice::Failed("No project to start an agent in.".into()));
            cx.notify();
            return;
        };
        let action = Action::NewSession {
            parent: None,
            cwd: target.cwd,
            harness: self.new_harness(target.project.as_ref(), cx),
            resume: None,
            fork: false,
            ask_approvals: false,
            model: None,
            effort: None,
            mode: None,
            last_picked: intent.last_picked(),
        };
        self.notice = None;
        self.start_agent(action, intent, cx);
        cx.notify();
    }

    /// A worktree needs a listed Git project even when the ordinary
    /// new-chat fallback would be a folder or Home.
    fn sidebar_agent_target(
        &self,
        selected: Option<Selection>,
        intent: &AgentIntent,
        cx: &App,
    ) -> Option<sidebar::model::Target> {
        let focus = self.all_projects(cx);
        let listed =
            |p: &sidebar::model::ProjectGroup| focus.projects.iter().any(|f| f.group.id == p.id);
        let anywhere = match intent {
            AgentIntent::Chat
            | AgentIntent::Attach(_)
            | AgentIntent::Found(_)
            | AgentIntent::Behind => true,
            AgentIntent::Prefill(prefill) => !prefill.worktree,
            AgentIntent::NewWorktree => false,
        };
        if anywhere {
            return self.model.new_agent_target_in(selected, listed);
        }
        let git = self
            .model
            .new_worktree_project(selected)
            .filter(|p| listed(p))
            .or_else(|| {
                focus
                    .projects
                    .iter()
                    .map(|p| p.group)
                    .find(|p| p.kind.is_git())
            })?;
        let selected = selected.filter(|&s| self.model.project_of(s) == Some(&git.id));
        self.model.new_agent_target_in(selected, |p| p.id == git.id)
    }

    /// What a new agent in `project` runs: what it last ran, if that can
    /// run in its profile, else the first harness that
    /// can. Its blank session's form can change it before its first turn.
    fn new_harness(&self, project: Option<&ProjectId>, cx: &App) -> Harness {
        let order = self.app_config(cx).and_then(|c| c.agent_order);
        crate::harness::default_for(&self.model, project, order.as_deref())
    }

    fn remember_worktree_form(&mut self, session: SessionId, open: bool) {
        if open {
            for dismissed in self.dismissed_worktree_forms.values_mut() {
                dismissed.remove(&session);
            }
            return;
        }
        self.pending_worktree_forms.remove(&session);
        let loose = match self.new_agent {
            Some((id, _, AgentIntent::NewWorktree)) => Some(id),
            _ => None,
        };
        for id in self.ops.worktree_form_requests().chain(loose) {
            self.dismissed_worktree_forms
                .entry(id)
                .or_default()
                .insert(session);
        }
    }

    /// Shows `open.session` and opens its subagent `open.task` in the
    /// agent pane of its chat, at once where the chat is the selected one,
    /// else once it is.
    pub(crate) fn open_subagent(
        &mut self,
        open: crate::subagents::OpenSubagent,
        cx: &mut Context<Self>,
    ) {
        let session = open.session;
        self.pending_subagent = Some(open);
        self.show_chat(session, cx);
        self.open_pending_subagent(cx);
        cx.notify();
    }

    /// Shows the session `mention` names, scrolled to the turn it names.
    fn show_mentioned(&mut self, mention: chasm_model::SessionMention, cx: &mut Context<Self>) {
        self.pending_turn = mention.turn.map(|turn| (mention.session, turn.into()));
        self.show_chat(mention.session, cx);
        self.open_pending_turn(cx);
        cx.notify();
    }

    /// Shows the turn the prompt `prompt` of `session` started, in its chat.
    fn show_prompt(
        &mut self,
        session: SessionId,
        prompt: chasm_model::ActionId,
        title: &str,
        cx: &mut Context<Self>,
    ) {
        if self.all.agent(session).is_none_or(|agent| agent.archived()) {
            let mention = chasm_model::SessionMention {
                session,
                turn: None,
            };
            if let Err(why) = self.show_session_link(mention, cx) {
                self.hint(why, cx);
            }
            return;
        }
        self.uncover_panes(cx);
        self.pending_turn = Some((session, chat::TurnAt::Prompt(prompt, title.to_owned())));
        self.show_chat(session, cx);
        self.open_pending_turn(cx);
        cx.notify();
    }

    fn open_pending_turn(&mut self, cx: &mut Context<Self>) {
        let Some((session, turn)) = self.pending_turn.clone() else {
            return;
        };
        if self.panes_covered() || self.chat_in_view() != Some(session) {
            return;
        }
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };
        if chat.read(cx).session() != session {
            return;
        }
        self.pending_turn = None;
        chat.update(cx, |chat, cx| chat.go_to_turn(turn, cx));
    }

    fn open_pending_subagent(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &self.pending_subagent else {
            return;
        };
        if self.panes_covered() || self.chat_in_view() != Some(open.session) {
            return;
        }
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };
        if chat.read(cx).session() != open.session {
            return;
        }
        let Some(open) = self.pending_subagent.take() else {
            return;
        };
        chat.update(cx, |chat, cx| chat.open_subagent(open.task, cx));
    }

    fn open_pending_worktree_form(&mut self, cx: &mut Context<Self>) {
        if self.pending_worktree_forms.is_empty() || self.panes_covered() {
            return;
        }
        let Some(chat) = self.selected_chat() else {
            return;
        };
        let session = chat.read(cx).session();
        if self.pending_worktree_forms.contains(&session)
            && chat.update(cx, |chat, cx| chat.open_worktree_form(cx))
        {
            self.pending_worktree_forms.remove(&session);
        }
    }

    /// Fills in the selected chat if it was created with a prefill.
    fn fill_pending_prefill(&mut self, cx: &mut Context<Self>) {
        if self.pending_prefills.is_empty() || self.panes_covered() {
            return;
        }
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };
        let session = chat.read(cx).session();
        if let Some(prefill) = self.pending_prefills.get(&session).cloned()
            && chat.update(cx, |chat, cx| chat.prefill(&prefill, cx))
        {
            self.pending_prefills.remove(&session);
        }
    }

    fn new_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_worktree(window, cx);
    }

    /// Starts an agent in a new worktree: the composer of a blank session
    /// takes the branch and base, the one ⌘N starts if none is shown.
    pub(super) fn start_worktree(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.commit_rename(cx);
        if self.modal_open() || !self.lists_current(cx) {
            return;
        }
        let in_view = self.selected_project();
        if let Some(no_git) = in_view.and_then(|p| p.no_git()) {
            self.notice = Some(Notice::Failed(format!("{no_git}.")));
            cx.notify();
            return;
        }
        let Some(_) = in_view.or_else(|| self.model.new_worktree_project(self.leaf_in_view()))
        else {
            self.notice = Some(Notice::Failed("No project to create a worktree in.".into()));
            cx.notify();
            return;
        };
        if let Some(chat) = self.selected_chat().cloned()
            && chat.update(cx, |chat, cx| chat.toggle_new_worktree(cx))
        {
            self.unmaximise_beside(cx);
            return;
        }
        self.new_agent_with_intent(AgentIntent::NewWorktree, cx);
    }

    fn cleanup_event(
        &mut self,
        view: &Entity<Cleanup>,
        event: &CleanupEvent,
        cx: &mut Context<Self>,
    ) {
        let shown = (self.sheet.as_ref()).is_some_and(|(s, _)| s.entity_id() == view.entity_id());
        match event {
            // Shown, the sheet says it itself.
            CleanupEvent::Finished { .. } if shown => return,
            CleanupEvent::Finished { summary, failed } => {
                match failed {
                    true => {
                        self.notice = Some(Notice::Failed(format!(
                            "{summary}. Restore one from Recently removed in its project's menu."
                        )))
                    }
                    false => self.toast(summary.clone(), None, cx),
                }
                self.cleanup = None;
                cx.notify();
                return;
            }
            CleanupEvent::Dismissed => {}
            CleanupEvent::Review(worktree) => {
                self.pending_sheet = Some(PendingSheet::Remove {
                    worktree: worktree.clone(),
                    merge: false,
                })
            }
            CleanupEvent::Restore(project) => {
                self.pending_sheet = Some(PendingSheet::RecentlyRemoved(project.clone()))
            }
        }
        if shown {
            self.sheet = None;
            self.focus_selected = true;
        }
        // Kept only while its removals run.
        if !view.read(cx).running() {
            self.cleanup = None;
        }
        cx.notify();
    }

    fn show_background_removal(
        &mut self,
        worktree: &WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // Asked again while its opening check runs: it shows by itself if
        // it needs the user, so it isn't put on screen only to go.
        if (self.background_removals.get(worktree)).is_some_and(|(v, _)| v.read(cx).opening()) {
            return true;
        }
        let Some((view, sub)) = self.background_removals.remove(worktree) else {
            return false;
        };
        self.commit_rename(cx);
        view.update(cx, |v, cx| v.show(window, cx));
        self.sheet = Some((view.into(), sub));
        cx.notify();
        true
    }

    fn remove_event(
        &mut self,
        view: &Entity<RemoveWorktree>,
        event: &RemoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let worktree = view.read(cx).worktree().clone();
        let shown = self
            .sheet
            .as_ref()
            .is_some_and(|(v, _)| v.entity_id() == view.entity_id());
        match event {
            RemoveEvent::Show => {
                // Under another sheet, its line in the sidebar says it
                // waits for review.
                if !shown && !self.modal_open() {
                    self.show_background_removal(&worktree, window, cx);
                }
                return;
            }
            RemoveEvent::Background => {
                if shown && let Some((_, sub)) = self.sheet.take() {
                    // Its line in the sidebar follows it.
                    let observed = cx.observe(view, |_, _, cx| cx.notify());
                    self.background_removals
                        .insert(worktree, (view.clone(), Subscription::join(sub, observed)));
                    self.focus_selected = true;
                    cx.notify();
                }
                return;
            }
            RemoveEvent::Dismissed => {}
            RemoveEvent::Removed {
                name,
                project,
                snapshot,
                kept,
                merged,
            } => {
                let merged = merged
                    .as_ref()
                    .map_or_else(String::new, |m| format!("{m} "));
                let restore = snapshot.clone().map(|snapshot| ToastAction::Restore {
                    project: project.clone(),
                    snapshot,
                    name: name.clone(),
                });
                match kept {
                    Some(kept) => {
                        self.notice = Some(Notice::Failed(format!(
                            "{merged}Removed {name}, but {kept}. Restore it from Recently \
                         removed in its project's menu."
                        )))
                    }
                    // The page of its run says so.
                    None if self.tells_of(&worktree) => {}
                    None => self.toast(format!("{merged}Removed {name}"), restore, cx),
                }
            }
            RemoveEvent::Merged { worktree, text } => {
                self.toast_merged(worktree.clone(), text.clone(), cx)
            }
            RemoveEvent::OpenTerminal(worktree) => self.new_shell(worktree.clone(), cx),
        }
        if shown {
            self.sheet = None;
            self.focus_selected = true;
        } else {
            self.background_removals.remove(&worktree);
        }
        cx.notify();
    }

    /// Opens the sheet a menu asked for.
    fn open_pending_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_sheet.take() else {
            return;
        };
        if self.modal_open() {
            // A folder waits to be asked about, holding up the links queued
            // after it; what a menu asked for goes.
            if matches!(pending, PendingSheet::OpenFolder { .. }) {
                self.pending_sheet = Some(pending);
            }
            return;
        }
        let sheet: (gpui::AnyView, Subscription) = match pending {
            PendingSheet::Branches(project) => {
                return self.open_branches(Some(project), window, cx);
            }
            PendingSheet::BranchForForm {
                chat,
                project,
                query,
            } => return self.branch_for_form(chat, project, &query, window, cx),
            PendingSheet::Remove { worktree, merge } => {
                if self.show_background_removal(&worktree, window, cx) {
                    return;
                }
                // One without its files has nothing to check or keep.
                let filling = self.model.setup_in(&worktree).filter(|row| row.placed);
                if let Some(row) = filling.cloned() {
                    return self.undo_create(&row, cx);
                }
                let group = self.model.worktree(&worktree).map(|(_, group)| group);
                if group.is_some_and(|w| w.main) {
                    return;
                }
                let name = group.map_or_else(
                    || crate::paths::basename(&worktree.path).to_owned(),
                    |w| w.label.clone(),
                );
                let titles = self
                    .model
                    .agents()
                    .map(|a| (a.id, a.title.clone()))
                    .collect();
                let merge = merge.then(|| MergeFirst::into(group.and_then(|w| w.base.clone())));
                // Its opening check runs on the worktree's line, not under a
                // sheet; the sheet shows only if the check needs the user.
                let hub = self.hub.clone();
                let view = cx.new(|cx| {
                    RemoveWorktree::new_for_hub(hub, worktree.clone(), name, titles, merge, cx)
                });
                let sub = cx.subscribe_in(&view, window, Self::remove_event);
                let observed = cx.observe(&view, |_, _, cx| cx.notify());
                self.background_removals
                    .insert(worktree, (view, Subscription::join(sub, observed)));
                cx.notify();
                return;
            }
            PendingSheet::DeleteHistory(Hosted { host, value: hit }) => {
                let Some(hub) = self.hub_of(&host, cx) else {
                    return;
                };
                let view = cx.new(|cx| DeleteHistory::new_for_hub(hub, *hit, window, cx));
                let sub = cx.subscribe_in(&view, window, move |this, _, e: &DeleteEvent, _, cx| {
                    if let DeleteEvent::Deleted { harness, native_id } = e
                        && let Some(open) = &this.history
                    {
                        open.view
                            .update(cx, |h, cx| h.forget(&host, *harness, native_id, cx));
                    }
                    this.sheet = None;
                    this.focus_selected = true;
                    cx.notify();
                });
                (view.into(), sub)
            }
            PendingSheet::CloseProject {
                project,
                plan,
                name,
                ends,
            } => {
                let host_suffix = HostRegistry::try_global(cx)
                    .and_then(|r| r.read(cx).host_suffix(self.host.id()));
                let automations = self.automations_of(&project);
                let view = cx.new(|cx| {
                    CloseProject::new(name, ends, window, cx)
                        .with_automations(automations)
                        .with_host_suffix(host_suffix)
                });
                let sub = cx.subscribe_in(&view, window, move |this, _, e: &CloseEvent, _, cx| {
                    this.sheet = None;
                    this.focus_selected = true;
                    if matches!(e, CloseEvent::Confirmed) {
                        this.close(project.clone(), (*plan).clone(), cx);
                    }
                    cx.notify();
                });
                (view.into(), sub)
            }
            PendingSheet::DiscardAutomation(id) => {
                let Some(name) = (self.automation_editor(id))
                    .map(|e| e.read(cx).draft().saved_name().to_owned())
                else {
                    return;
                };
                let view = cx.new(|cx| DiscardChanges::new(id, name, window, cx));
                let sub =
                    cx.subscribe_in(&view, window, move |this, _, e: &DiscardEvent, _, cx| {
                        this.sheet = None;
                        this.focus_selected = true;
                        if matches!(e, DiscardEvent::Confirmed) {
                            this.close_editor(id, cx);
                        }
                        cx.notify();
                    });
                (view.into(), sub)
            }
            PendingSheet::RebaseBusy(asked) => {
                let merge::BusyMerge {
                    worktree,
                    label,
                    busy,
                    onto,
                } = asked;
                let view = cx.new(|cx| RebaseBusy::new(label, busy, onto, window, cx));
                let sub =
                    cx.subscribe_in(&view, window, move |this, _, e: &RebaseBusyEvent, _, cx| {
                        this.sheet = None;
                        this.focus_selected = true;
                        if matches!(e, RebaseBusyEvent::Confirmed) {
                            this.start_merge(worktree.clone(), true, cx);
                        }
                        cx.notify();
                    });
                (view.into(), sub)
            }
            PendingSheet::ReplaceDevice { worktree, old, new } => {
                let view = cx.new({
                    let (old, new) = (old.clone(), new.clone());
                    |cx| ReplaceDevice::new(old, new, window, cx)
                });
                let sub =
                    cx.subscribe_in(&view, window, move |this, _, e: &ReplaceEvent, _, cx| {
                        this.sheet = None;
                        this.focus_selected = true;
                        if matches!(e, ReplaceEvent::Confirmed) {
                            this.replace_kind(&worktree, &old, &new, cx);
                        }
                        cx.notify();
                    });
                (view.into(), sub)
            }
            PendingSheet::Cleanup(scope) => {
                let view = match &self.cleanup {
                    Some((view, _)) => {
                        view.update(cx, |c, cx| c.show(scope, window, cx));
                        view.clone()
                    }
                    None => {
                        let names = (self.model.projects.iter())
                            .map(|p| (p.id.clone(), p.name.clone()))
                            .collect();
                        let hub = self.hub.clone();
                        let view = cx.new(|cx| Cleanup::new_for_hub(hub, scope, names, window, cx));
                        let sub = cx.subscribe_in(&view, window, |this, view, e, _, cx| {
                            this.cleanup_event(view, e, cx)
                        });
                        self.cleanup = Some((view.clone(), sub));
                        view
                    }
                };
                let shown = cx.observe(&view, |_, _, cx| cx.notify());
                (view.into(), shown)
            }
            PendingSheet::OpenFolder { checked, changed } => {
                let path = checked.path.to_string_lossy().into_owned();
                let root = (checked.root.as_ref())
                    .filter(|root| **root != checked.path)
                    .map(|root| root.to_string_lossy().into_owned());
                let view = cx
                    .new(|cx| crate::open_folder::OpenFolder::new(path, root, changed, window, cx));
                let sub = cx.subscribe(
                    &view,
                    |this, _, e: &crate::open_folder::OpenFolderEvent, cx| {
                        this.sheet = None;
                        this.focus_selected = true;
                        let open = *e == crate::open_folder::OpenFolderEvent::Confirmed;
                        this.folder_answered(open, cx);
                        cx.notify();
                    },
                );
                (view.into(), sub)
            }
            PendingSheet::Update(mode) => {
                let Some(updates) = crate::updates::Updates::try_global(cx) else {
                    return;
                };
                let view =
                    cx.new(|cx| crate::updates::sheet::UpdateSheet::new(mode, updates, window, cx));
                let sub = cx.subscribe(&view, |this, _, _: &crate::updates::sheet::Closed, cx| {
                    this.sheet = None;
                    this.focus_selected = true;
                    cx.notify();
                });
                (view.into(), sub)
            }
            PendingSheet::CopyFromLocal {
                server_id,
                continuation,
            } => {
                let Some(ctx) = self.build_seed_context(&server_id, continuation, cx) else {
                    self.hint("Target server is no longer connected.", cx);
                    return;
                };
                let data_dir = self.paths.data_dir.clone();
                let view = cx
                    .new(|cx| crate::transfer::TransferSheet::new_seed(ctx, data_dir, window, cx));
                let sub = cx.subscribe_in(&view, window, Self::transfer_sheet_event);
                (view.into(), sub)
            }
            PendingSheet::UseCurrentFiles {
                server_id,
                prompt,
                agent,
                origin_session,
                again,
            } => {
                let Some(mut ctx) = self.build_use_current_files_context(
                    &server_id,
                    prompt,
                    agent,
                    origin_session,
                    cx,
                ) else {
                    self.hint(
                        "Choose a local Git worktree before using current files on a server.",
                        cx,
                    );
                    return;
                };
                ctx.again = again.map(|again| *again);
                let data_dir = self.paths.data_dir.clone();
                let view = cx.new(|cx| {
                    crate::transfer::TransferSheet::new_use_current_files(ctx, data_dir, window, cx)
                });
                let sub = cx.subscribe_in(&view, window, Self::transfer_sheet_event);
                (view.into(), sub)
            }
            PendingSheet::UseCurrentFilesDirect { context } => {
                let data_dir = self.paths.data_dir.clone();
                let view = cx.new(|cx| {
                    crate::transfer::TransferSheet::new_use_current_files(
                        *context, data_dir, window, cx,
                    )
                });
                let sub = cx.subscribe_in(&view, window, Self::transfer_sheet_event);
                (view.into(), sub)
            }
            PendingSheet::BringBack { worktree } => {
                let Some(ctx) = self.build_bring_back_context(&worktree, cx) else {
                    self.hint(
                        "Could not find a matching local Git project for this remote worktree.",
                        cx,
                    );
                    return;
                };
                let data_dir = self.paths.data_dir.clone();
                let view = cx.new(|cx| {
                    crate::transfer::TransferSheet::new_bring_back(ctx, data_dir, window, cx)
                });
                let sub = cx.subscribe_in(&view, window, Self::transfer_sheet_event);
                (view.into(), sub)
            }
            pending @ (PendingSheet::RecentlyRemoved(_) | PendingSheet::Recover(..)) => {
                let (project, hit) = match pending {
                    PendingSheet::RecentlyRemoved(project) => (project, None),
                    PendingSheet::Recover(project, hit) => (project, Some(hit)),
                    _ => unreachable!(),
                };
                let index = match hit {
                    Some(_) => self.local_index(cx),
                    None => self.all.clone(),
                };
                let name = (index.projects.iter())
                    .find(|p| p.id == project)
                    .map_or_else(String::new, |p| p.name.clone());
                let view =
                    cx.new(|cx| RecentlyRemoved::new(project, name, hit.as_deref(), window, cx));
                let sub = cx.subscribe_in(
                    &view,
                    window,
                    move |this, _, e: &RestoreEvent, window, cx| {
                        this.sheet = None;
                        if let Some(hit) = &hit
                            && let Some(history) = &this.history
                        {
                            if let RestoreEvent::Restored(worktree) = e {
                                history
                                    .view
                                    .update(cx, |view, cx| view.restored(hit, &worktree.path, cx));
                                this.toast(
                                    format!("Restored {}", crate::paths::tilde(&worktree.path)),
                                    None,
                                    cx,
                                );
                            }
                            if let Some(history) = &this.history {
                                window.focus(&history.view.read(cx).query_focus(cx), cx);
                            }
                        } else {
                            if let RestoreEvent::Restored(worktree) = e {
                                this.select_worktree(worktree.clone(), cx);
                            }
                            this.focus_selected = true;
                        }
                        cx.notify();
                    },
                );
                (view.into(), sub)
            }
        };
        self.commit_rename(cx);
        self.sheet = Some(sheet);
        cx.notify();
    }

    fn acked(&mut self, acked: &Acked, cx: &mut Context<Self>) {
        // A restored agent that starts by itself says why.
        if let ActResult::Done {
            created: Some(Created::Restored { waking }),
            ..
        } = &acked.result
        {
            let due = match waking {
                1 => "A wake-up was due while it was archived".to_owned(),
                n => format!("{n} wake-ups were due while it was archived"),
            };
            self.toast(format!("{due}. The agent starts now"), None, cx);
        }
        // A loose start takes its result in agent_started.
        let dismissed = if matches!(self.new_agent, Some((id, ..)) if id == acked.id) {
            None
        } else {
            self.dismissed_worktree_forms.remove(&acked.id)
        };
        let before_loose = self.loose_after.contains(&acked.id);
        let picked = self.ops.moves_selection(acked.id);
        if let Some(opens) = self.ops.opens(acked.id)
            && let ActResult::Done {
                created: Some(Created::Placed { resource, .. }),
                ..
            } = &acked.result
        {
            self.opened(
                opens,
                match resource {
                    chasm_protocol::layout::Placed::Agent { session } => Selection::Agent(*session),
                    chasm_protocol::layout::Placed::Terminal { terminal, .. } => {
                        Selection::Terminal(*terminal)
                    }
                },
            );
        }
        let outcome = self.ops.acked(acked.id, &acked.result);
        if before_loose {
            self.loose_after.retain(|id| *id != acked.id);
            // Not tried again after a conflict either.
            self.ops.supersede_selections();
        }
        if outcome.is_some() {
            self.skip_closed_target(cx);
        }
        // A pick shown before chasmd had it gives way to chasmd's record,
        // which may have moved on since, or never taken it.
        if picked {
            self.workspace_changed(cx);
        }
        if let Some(outcome) = outcome {
            // A divider let go is drawn from its record again once its
            // ratio is refused; one taken shows with its new revision.
            if matches!(outcome, Outcome::Rejected { .. })
                && self.preview.as_ref().is_some_and(|p| p.released())
            {
                self.preview = None;
            }
            if let Outcome::Rejected {
                reason,
                opens: Some(opens),
                shows,
                ..
            } = &outcome
            {
                // One that shows by itself is still on its way.
                let shows = matches!(reason, Rejection::NotFound {})
                    && shows.is_some_and(|s| self.showing == Some(s) && self.listed(s));
                if !shows {
                    self.open_refused(*opens, cx);
                }
            }
            match outcome {
                Outcome::Done => {}
                Outcome::OpenWorktreeForm(session) => {
                    if dismissed.is_none_or(|sessions| !sessions.contains(&session)) {
                        self.pending_worktree_forms.insert(session);
                    }
                }
                Outcome::Prefill(session, prefill) => {
                    self.pending_prefills.insert(session, prefill);
                }
                Outcome::Attach(session, text) => self.to_chat.add(session, &text),
                // A selection or a divider of something gone since, or
                // moved on, isn't news.
                // Its worktree is gone from chasmd's view, though the
                // sidebar still lists the row: the row shows it itself.
                Outcome::Rejected {
                    reason: Rejection::NotFound {},
                    shows: Some(selection),
                    ..
                } if self.showing == Some(selection) && self.listed(selection) => {
                    traversal::refused(&mut self.traversal);
                    self.show_loose(selection, cx);
                }
                Outcome::Rejected {
                    reason: Rejection::NotFound {} | Rejection::LayoutConflict { .. },
                    quiet: true,
                    ..
                } => traversal::refused(&mut self.traversal),
                Outcome::Rejected {
                    reason: Rejection::ProfileRequired { path },
                    unplaced: Some((action, intent)),
                    ..
                } if self.asks_place(&path) => {
                    traversal::refused(&mut self.traversal);
                    self.unplaced = Some(profiles::Unplaced::new(
                        path,
                        profiles::Retry::Layout(action, intent),
                    ));
                }
                Outcome::Rejected { reason, .. } => {
                    traversal::refused(&mut self.traversal);
                    self.notice = Some(Notice::Failed(format!(
                        "Couldn't change the layout: {}",
                        describe(&reason)
                    )));
                    self.say_unsent(cx);
                }
            }
            self.send_layout(cx);
            self.note_navigation();
            cx.notify();
            return;
        }
        // A conflict it sends again.
        self.send_layout(cx);
        if self.moved(acked, cx) || self.assigned_place(acked, cx) {
            return;
        }
        if self.command_acked(acked.id, &acked.result, cx) {
            return;
        }
        if self.job_stop_acked(acked, cx) {
            return;
        }
        let ensured = self
            .ensuring
            .iter()
            .find(|(_, e)| e.action == acked.id)
            .map(|(of, _)| of.clone());
        if let Some(of) = ensured {
            self.ensuring.remove(&of);
            // Its shell shows through the Index; only a refusal is news.
            if let ActResult::Rejected { reason } = &acked.result
                && self
                    .popup
                    .as_ref()
                    .is_some_and(|p| p.of == of && p.shown.is_none())
            {
                self.fail_popup(format!("No popup shell: {}", describe(reason)), cx);
            }
            cx.notify();
        }
    }

    /// chasmd answered the `OpenProject` `id`; its repository's shell or
    /// agent opens once it is a project. Nothing happens if another open
    /// was asked for since.
    pub(super) fn project_opened(
        &mut self,
        id: ActionId,
        result: ActResult,
        cx: &mut Context<Self>,
    ) {
        let Some((_, opens)) = self.opening.filter(|(open, _)| *open == id) else {
            return;
        };
        self.opening = None;
        match &result {
            ActResult::Done {
                created: Some(Created::Project { project, root }),
                ..
            } => {
                let worktree = WorktreeRef {
                    project: project.clone(),
                    path: root.clone(),
                };
                self.goes_on(id);
                self.open_in(worktree, opens, cx);
            }
            ActResult::Done { .. } => self.ask_refused(id, cx),
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "Couldn't open the project: {}",
                    describe(reason)
                )));
                self.ask_refused(id, cx);
                self.say_unsent(cx);
            }
        }
        cx.notify();
    }

    /// chasmd answered the `CloseTerminal` `id`.
    pub(super) fn terminal_closed(
        &mut self,
        id: ActionId,
        result: ActResult,
        cx: &mut Context<Self>,
    ) {
        let Some(terminal) = self.closing.remove(&id) else {
            return;
        };
        self.update_leaving(cx);
        if let ActResult::Rejected { reason } = &result {
            let name = self.model.shell(terminal).map_or("shell", |s| s.name());
            self.notice = Some(Notice::Failed(format!(
                "Couldn't close {name}: {}",
                describe(reason)
            )));
        }
        cx.notify();
    }

    /// chasmd answered the `HandOver` `id`; its session is shown.
    fn handed_over(&mut self, id: ActionId, result: ActResult, cx: &mut Context<Self>) {
        if self.handing_over != Some(id) {
            return;
        }
        self.handing_over = None;
        match &result {
            ActResult::Done {
                created: Some(Created::Session { session }),
                ..
            } => {
                self.chat_made(id, *session);
                self.show(Selection::Agent(*session), cx)
            }
            ActResult::Done { .. } => self.ask_refused(id, cx),
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "Couldn't hand over: {}",
                    describe(reason)
                )));
                self.ask_refused(id, cx);
                self.say_unsent(cx);
            }
        }
        cx.notify();
    }

    /// chasmd answered the `ForkSession` `id`; its session is shown.
    fn forked(&mut self, id: ActionId, result: ActResult, cx: &mut Context<Self>) {
        let Some((_, chat)) = self.forking.take_if(|(fork, _)| *fork == id) else {
            return;
        };
        chat.update(cx, |chat, cx| chat.set_forking(None, cx)).ok();
        match &result {
            ActResult::Done {
                created: Some(Created::Session { session }),
                ..
            } => {
                self.chat_made(id, *session);
                self.show(Selection::Agent(*session), cx)
            }
            ActResult::Done { .. } => self.ask_refused(id, cx),
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "Couldn't fork: {}",
                    describe(reason)
                )));
                self.ask_refused(id, cx);
                self.say_unsent(cx);
            }
        }
        cx.notify();
    }

    /// chasmd answered the `NewSession` `id` of `new_agent`; its session is
    /// shown.
    pub(super) fn agent_started(
        &mut self,
        id: ActionId,
        result: ActResult,
        cx: &mut Context<Self>,
    ) {
        let Some((_, action, intent)) = self.new_agent.take_if(|(sent, ..)| *sent == id) else {
            return;
        };
        let dismissed = self.dismissed_worktree_forms.remove(&id);
        match &result {
            ActResult::Done {
                created: Some(Created::Session { session }),
                ..
            } => {
                if intent == AgentIntent::NewWorktree
                    && dismissed.is_none_or(|sessions| !sessions.contains(session))
                {
                    self.pending_worktree_forms.insert(*session);
                }
                self.chat_made(id, *session);
                if let AgentIntent::Attach(text) = &intent {
                    self.to_chat.add(*session, text);
                }
                match intent {
                    AgentIntent::Behind => {}
                    AgentIntent::Found(found) => self.show_found(*session, found, cx),
                    _ => self.show(Selection::Agent(*session), cx),
                }
            }
            ActResult::Done { .. } => self.ask_refused(id, cx),
            ActResult::Rejected {
                reason: Rejection::ProfileRequired { path },
            } if self.asks_place(path) => {
                self.ask_refused(id, cx);
                let retry = profiles::Retry::Act(Box::new(action), intent);
                self.unplaced = Some(profiles::Unplaced::new(path.clone(), retry));
            }
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "No new agent: {}",
                    describe(reason)
                )));
                self.ask_refused(id, cx);
                self.say_unsent(cx);
            }
        }
        if let Some(retry) = self.worktree_retry.take() {
            self.start_agent(*retry, AgentIntent::NewWorktree, cx);
        }
        if let Some(hit) = self.next_hit.take() {
            self.open_hit(&hit, cx);
        }
        cx.notify();
    }

    /// Host-wide remote terminal connectivity decision computed once per sync.
    fn remote_terminal_host_state(
        &self,
        server_id: &crate::hosts::ServerId,
        cx: &App,
    ) -> RemoteTerminalState {
        if self.remote_terminals_suspended(cx) {
            let explicit = self.remote_explicitly_disconnected(cx);
            let reconnecting = !explicit
                && !self.host.is_revoked()
                && self.hub.read(cx).state().identity_mismatch().is_none();
            return RemoteTerminalState::Suspended { reconnecting };
        }
        let Some(cfg) = HostRegistry::try_global(cx)
            .and_then(|reg| reg.read(cx).remote_terminal_config(server_id, cx))
        else {
            return RemoteTerminalState::Unavailable;
        };
        match chasm_terminal_view::TerminalEndpoint::remote(cfg) {
            Ok(endpoint) => RemoteTerminalState::Ready(endpoint),
            Err(err) => {
                eprintln!("chasm-app: couldn't reattach the terminals of {server_id}: {err}");
                RemoteTerminalState::Unavailable
            }
        }
    }

    fn sync_remote_terminal_ids(
        &self,
        ids: impl IntoIterator<Item = TerminalId>,
        cx: &mut Context<Self>,
    ) {
        let HostId::Remote(server_id) = self.host.id().clone() else {
            return;
        };
        let explicit = self.remote_explicitly_disconnected(cx);
        let suspended = self.remote_terminals_suspended(cx);
        let reconnecting = !explicit
            && !self.host.is_revoked()
            && self.hub.read(cx).state().identity_mismatch().is_none();
        // Resolve and validate a fresh endpoint lazily, only when at least one
        // non-ended pane actually needs attachment.
        let mut endpoint: Option<RemoteTerminalState> = None;
        for id in ids {
            let ended = self.ended(id).is_some();
            let Some(mounted) = self.terminals.get(&id) else {
                continue;
            };
            let state = if ended {
                RemoteTerminalState::Ended
            } else if suspended {
                RemoteTerminalState::Suspended { reconnecting }
            } else if mounted.pane.read(cx).needs_reattach() {
                endpoint
                    .get_or_insert_with(|| self.remote_terminal_host_state(&server_id, cx))
                    .clone()
            } else {
                RemoteTerminalState::Suspended {
                    reconnecting: false,
                }
            };
            mounted.pane.update(cx, |pane, cx| match state {
                RemoteTerminalState::Ended => pane.set_host_ended(true, cx),
                RemoteTerminalState::Suspended { reconnecting } if suspended => {
                    pane.set_host_ended(false, cx);
                    pane.set_suspended(true, cx);
                    pane.set_waiting_for_host(reconnecting, cx);
                }
                RemoteTerminalState::Suspended { .. } => {
                    pane.set_host_ended(false, cx);
                    pane.set_waiting_for_host(false, cx);
                    pane.set_suspended(false, cx);
                }
                RemoteTerminalState::Ready(ep) => {
                    pane.set_host_ended(false, cx);
                    pane.reconnect_with_endpoint(ep, cx);
                }
                RemoteTerminalState::Unavailable => {
                    pane.set_host_ended(false, cx);
                    pane.set_suspended(true, cx);
                    pane.set_waiting_for_host(false, cx);
                }
            });
        }
    }

    /// Synchronizes mounted remote terminal panes with host connection health,
    /// identity mismatch, and daemon-reported exit state. When the host returns
    /// to `Ready`, failed/suspended non-ended panes reattach with a fresh
    /// endpoint.
    fn sync_remote_terminals(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.host.id(), HostId::Remote(_)) {
            return;
        }
        let ids: Vec<TerminalId> = self.terminals.keys().copied().collect();
        self.sync_remote_terminal_ids(ids, cx);
    }

    fn sync_remote_terminal(&self, id: TerminalId, cx: &mut Context<Self>) {
        self.sync_remote_terminal_ids(std::iter::once(id), cx);
    }

    fn remote_explicitly_disconnected(&self, cx: &App) -> bool {
        let HostId::Remote(server_id) = self.host.id() else {
            return false;
        };
        if self.hub.read(cx).state().explicitly_disconnected() {
            return true;
        }
        HostRegistry::try_global(cx).is_some_and(|reg| {
            reg.read(cx)
                .entry(&HostId::Remote(server_id.clone()))
                .and_then(|e| e.record())
                .is_some_and(|r| r.explicitly_disconnected)
        })
    }

    fn remote_terminals_suspended(&self, cx: &App) -> bool {
        if !matches!(self.host.id(), HostId::Remote(_)) {
            return false;
        }
        if self.host.is_revoked() || self.remote_explicitly_disconnected(cx) {
            return true;
        }
        let hub = self.hub.read(cx);
        hub.state().identity_mismatch().is_some()
            || !hub.state().connected()
            || !hub.state().daemon_ready()
    }

    /// Opens a view of terminal `id`'s run `run`: `awaiting`, if there is
    /// one, with what was typed in it. A popup's view is followed so the
    /// popup ends when its shell does.
    fn mount(
        &mut self,
        id: TerminalId,
        run: RunSeq,
        popup: bool,
        awaiting: Option<Entity<TerminalPane>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_id = self.host.id().clone();
        let pane = match &host_id {
            HostId::Local => {
                let paths = self.paths.clone();
                let router = Self::link_router(id, cx);
                let pane = match awaiting {
                    Some(pane) => {
                        let endpoint = chasm_terminal_view::TerminalEndpoint::local(paths);
                        pane.update(cx, |pane, cx| pane.start(endpoint, id, run, cx));
                        pane
                    }
                    None => cx.new(|cx| TerminalPane::open(paths, id, run, window, cx)),
                };
                pane.update(cx, |pane, cx| {
                    pane.set_padding(terminal_padding(), cx);
                    pane.set_link_router(router, cx);
                    // A split pane's own line says it ended, and how to go on.
                    if !popup {
                        pane.hide_exit_notice();
                    }
                });
                pane
            }
            HostId::Remote(server_id) => {
                // Never fall back to a local shim socket for a remote terminal.
                let Some(config) = HostRegistry::try_global(cx)
                    .and_then(|reg| reg.read(cx).remote_terminal_config(server_id, cx))
                else {
                    return;
                };
                let server_id = server_id.clone();
                let endpoint = match chasm_terminal_view::TerminalEndpoint::remote(config) {
                    Ok(endpoint) => endpoint,
                    Err(err) => {
                        self.notice = Some(Notice::Failed(format!(
                            "Couldn't attach to remote terminal: {err}"
                        )));
                        return;
                    }
                };
                let ended = self.ended(id).is_some();
                let suspended = self.remote_terminals_suspended(cx);
                let reconnecting = suspended
                    && !self.remote_explicitly_disconnected(cx)
                    && !self.host.is_revoked()
                    && self.hub.read(cx).state().identity_mismatch().is_none();
                let paths = self.paths.clone();
                let router = Self::link_router(id, cx);
                // Mount directly in suspended state when the host isn't
                // Ready so we never open an SSH viewer stream while offline.
                let pane = match awaiting {
                    Some(pane) => {
                        pane.update(cx, |pane, cx| match suspended {
                            true => pane.start_suspended(endpoint, id, run, reconnecting, cx),
                            false => pane.start(endpoint, id, run, cx),
                        });
                        pane
                    }
                    None if suspended => cx.new(|cx| {
                        TerminalPane::open_suspended(endpoint, id, run, reconnecting, window, cx)
                    }),
                    None => cx.new(|cx| {
                        TerminalPane::open_with_endpoint(endpoint, id, run, window, cx)
                            .expect("validated remote terminal endpoint")
                    }),
                };
                pane.update(cx, |pane, cx| {
                    pane.set_padding(terminal_padding(), cx);
                    pane.set_link_router(router, cx);
                    pane.set_host_ended(ended, cx);
                    if !popup {
                        pane.hide_exit_notice();
                    }
                    let host = HostId::Remote(server_id.clone());
                    pane.set_send_files(move |files, cx| {
                        crate::remote_files::send_to_terminal(&host, paths.clone(), files, cx)
                    });
                    let server_id = server_id.clone();
                    // Returns the fresh endpoint instead of re-entering this
                    // pane entity mutably.
                    pane.set_on_reconnect(move |_window, cx| {
                        let Some(reg) = HostRegistry::try_global(cx) else {
                            return Err("Host registry unavailable.".to_owned());
                        };
                        let ready = reg
                            .read(cx)
                            .entry(&HostId::Remote(server_id.clone()))
                            .is_some_and(|entry| {
                                let s = entry.hub().read(cx).state();
                                !s.explicitly_disconnected()
                                    && s.connected()
                                    && s.daemon_ready()
                                    && s.identity_mismatch().is_none()
                            });
                        if !ready {
                            reg.update(cx, |r, cx| r.reconnect_remote(&server_id, cx))?;
                            if reg
                                .read(cx)
                                .remote_terminal_config(&server_id, cx)
                                .is_none()
                            {
                                return Err("Remote host is not ready to reattach.".to_owned());
                            }
                            return Ok(chasm_terminal_view::ReconnectOutcome::WaitingForHost);
                        }
                        let Some(cfg) = reg.read(cx).remote_terminal_config(&server_id, cx) else {
                            return Err("Remote host is not ready to reattach.".to_owned());
                        };
                        chasm_terminal_view::TerminalEndpoint::remote(cfg)
                            .map(chasm_terminal_view::ReconnectOutcome::Attach)
                    });
                });
                pane
            }
        };
        // One in a tab is on screen once that is.
        if popup {
            pane.update(cx, |pane, cx| pane.set_offstage(false, cx));
        }
        let events = cx.subscribe_in(
            &pane,
            window,
            move |this, _, event, window, cx| match event {
                // The shim keeps a hidden view the owner until another takes
                // over, so only the shell on screen may set the clipboard.
                TerminalPaneEvent::Clipboard(text) => {
                    if this.shown_terminal() == Some(id) {
                        cx.write_clipboard(
                            gpui::ClipboardKind::Standard,
                            ClipboardItem::new_string(text.clone()),
                        );
                    }
                }
                // The `Index` row's counters mark the shell, whether or not
                // a view hears the bell.
                TerminalPaneEvent::Bell | TerminalPaneEvent::Notify { .. } => {}
                TerminalPaneEvent::Ran(ran) => this.command_ran(id, *ran, cx),
                TerminalPaneEvent::CopyMissing(missing) => {
                    this.say_missing(*missing, "copied", cx);
                }
                TerminalPaneEvent::OpenLink { target, inverted } => {
                    this.open_terminal_link(id, target, *inverted, window, cx);
                }
                TerminalPaneEvent::ContextMenu {
                    link,
                    selection,
                    at,
                } => {
                    this.worktree_hover.update(cx, |h, cx| h.dismiss(false, cx));
                    this.menus_opened += 1;
                    this.menu = Some(OpenMenu {
                        target: MenuTarget::Terminal {
                            id,
                            link: link.clone(),
                            selection: selection.then(|| this.chat_beside(id)),
                        },
                        at: *at,
                        opened: sidebar::local_now(),
                        key: this.menus_opened,
                        picks: None,
                        start: None,
                        search: Default::default(),
                        time: Default::default(),
                    });
                    cx.notify();
                }
            },
        );
        let observe = popup.then(|| {
            cx.observe(&pane, move |this, pane, cx| {
                let shown = this.popup.as_ref().and_then(|p| p.shown) == Some((id, run));
                if shown && matches!(pane.read(cx).status(), Status::Exited { .. }) {
                    cx.notify();
                }
            })
        });
        self.terminals.insert(
            id,
            Mounted {
                run,
                pane,
                _events: events,
                _observe: observe,
            },
        );
    }

    /// The terminal on screen, whose clipboard writes are honoured: the
    /// popup's, else the selected shell's.
    fn shown_terminal(&self) -> Option<TerminalId> {
        match &self.popup {
            Some(popup) => popup.shown.map(|(id, _)| id),
            None if self.page_open() => None,
            None => self.selected().and_then(Selection::terminal),
        }
    }

    /// What had focus isn't drawn any more: covered, scrolled away or gone.
    /// gpui would send the keys past the shell, whose shortcuts would do
    /// nothing, so the shell takes them, or what covers the tabs.
    fn focus_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lost = window.focused(cx);
        let before = self.lost_focus.as_ref().and_then(|f| f.upgrade());
        window.focus(&self.focus, cx);
        // Given the keys again and still not drawn, it asks for no more
        // frames, which would give them once more.
        let again = lost.is_some() && lost == before;
        self.lost_focus = lost.map(|f| f.downgrade());
        if again {
            return;
        }
        if self.tabs_covered() {
            self.focus_selected = true;
        }
        // A notification while the window draws asks for no frame.
        cx.defer_in(window, |_, _, cx| cx.notify());
    }

    /// Gives the keys back to what lost them by not being drawn, as a field
    /// scrolled out of view, once it is drawn again and nothing else took
    /// them.
    fn return_lost_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lost = self.lost_focus.as_ref().and_then(|f| f.upgrade());
        let Some(lost) = lost.filter(|_| self.focus.is_focused(window)) else {
            self.lost_focus = None;
            return;
        };
        if !self.holds_focus() && self.focus.contains(&lost, window) {
            self.lost_focus = None;
            window.focus(&lost, cx);
        }
    }

    /// Gives focus to the selection once, when its view exists.
    fn focus_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The popup and the armed prefix keep focus until they're done.
        if self.holds_focus() {
            return;
        }
        // A terminal on its way has them.
        if self.typing_ahead() {
            return;
        }
        // A replacement may have mounted while a chooser held the keys.
        // Transfer only focus still parked on this terminal's container.
        if !self.focus_selected {
            let Some(Selection::Terminal(id)) = self.selected() else {
                return;
            };
            let parked = self.selected_slot().map_or(&self.focus, |s| &s.focus);
            if !parked.is_focused(window) || !self.terminals.contains_key(&id) {
                return;
            }
        }
        if let Some(open) = &self.history {
            self.focus_selected = false;
            let handle = open.view.read(cx).query_focus(cx);
            return window.focus(&handle, cx);
        }
        if let Some(open) = &self.diagnostics {
            self.focus_selected = false;
            return window.focus(&open.view.focus_handle(cx), cx);
        }
        if let Some(open) = &self.usage {
            self.focus_selected = false;
            return window.focus(&open.view.focus_handle(cx), cx);
        }
        if let Some(open) = &self.archive {
            self.focus_selected = false;
            return window.focus(&open.chat.read(cx).transcript_focus(cx), cx);
        }
        if let Some(open) = &self.settings {
            self.focus_selected = false;
            let handle = open.view.focus_handle(cx);
            return window.focus(&handle, cx);
        }
        // What's selected is covered: what covers it takes the keys instead,
        // unless something in it has them.
        if self.changes_maximised()
            && let Some(changes) = self.shown_changes()
        {
            let handle = changes.focus_handle(cx);
            self.focus_selected = false;
            if !handle.contains_focused(window, cx) {
                window.focus(&handle, cx);
            }
            return;
        }
        if self.beside_maximised() && self.device_shown(cx) {
            self.focus_selected = false;
            if !self.device_has_keys(window, cx) {
                self.focus_device(window, cx);
            }
            return;
        }
        if let Some(browser) = self.maximised_browser().cloned() {
            self.focus_selected = false;
            return browser.update(cx, |b, cx| b.take_keys(window, cx));
        }
        let handle = match self.leaf_in_view() {
            Some(Selection::Terminal(id)) => match self.terminals.get(&id) {
                Some(mounted) => mounted.pane.focus_handle(cx),
                // It may wait for minutes: its pane takes the keys, and
                // gives them to the shell once that is mounted.
                None if self.waits(id) => self
                    .selected_slot()
                    .map_or_else(|| self.focus.clone(), |s| s.focus.clone()),
                // Waits for the shell to start or for its Index row, with
                // the window's keys, not the last terminal's.
                None if self.model.shell(id).is_none_or(|s| s.is_live())
                    || !self.index_current(cx) =>
                {
                    if !self.focus.is_focused(window) {
                        window.focus(&self.focus, cx);
                    }
                    return;
                }
                // An ended shell's pane takes Enter to open another.
                None => self
                    .selected_slot()
                    .map_or_else(|| self.focus.clone(), |s| s.focus.clone()),
            },
            Some(Selection::Agent(_)) => match self.selected_chat() {
                // Leave focus where the user clicked to select or edit text.
                Some(chat)
                    if chat.read(cx).transcript_focused(window, cx)
                        || chat.read(cx).launch_field_focused(window, cx)
                        || chat.read(cx).interaction_field_focused(window, cx)
                        || chat.read(cx).feedback_focused(window, cx) =>
                {
                    self.focus_selected = false;
                    return;
                }
                Some(chat) => match chat.read(cx).composer_focus(cx) {
                    Some(handle) => handle,
                    None => return,
                },
                None => return,
            },
            // Only its editor has fields for the keys.
            Some(Selection::Automation { id, .. }) => (self.automation_editor(id))
                .map_or_else(|| self.focus.clone(), |e| e.focus_handle(cx)),
            None => self.focus.clone(),
        };
        self.focus_selected = false;
        window.focus(&handle, cx);
    }

    /// The selected leaf's views, unless what's shown is outside every
    /// worktree.
    fn selected_slot(&self) -> Option<&split::Slot> {
        match self.loose {
            Some(_) => None,
            None => self.slots.get(&self.tab.as_ref()?.window.selected),
        }
    }

    /// Inserts a mention in the composer typed into, else the shown
    /// chat's, if it shows one.
    fn insert_mention(&mut self, mention: String, window: &mut Window, cx: &mut Context<Self>) {
        let typing = |chat: &&Entity<ChatView>| {
            (chat.read(cx).composer_focus(cx)).is_some_and(|f| f.contains_focused(window, cx))
        };
        let chats = self.slots.values().filter_map(|s| s.chat.as_ref());
        let chat = (self.loose_chat.iter().chain(chats))
            .find(typing)
            .or_else(|| self.selected_chat())
            .filter(|c| c.read(cx).composer_focus(cx).is_some())
            .cloned();
        if let Some(chat) = chat {
            chat.update(cx, |chat, cx| chat.insert_mention(mention, window, cx));
        }
    }

    /// Puts `references` in the selected chat's message, each as a chip at
    /// the cursor, or says why it can't. The composer takes the keys unless
    /// something maximised covers it.
    fn refer_in_chat(
        &mut self,
        references: &[chasm_model::GitReference],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Referred, NoComposer> {
        if self.archive.is_some() {
            return Err(NoComposer::Archived);
        }
        let Some(chat) = self.selected_chat().cloned() else {
            return Err(NoComposer::NoChat);
        };
        let covered = self.tabs_covered();
        // A menu that asked for this may have just closed: the chat takes
        // input again now rather than at the next frame.
        let mode = crate::chat::Mode::of(true, self.overlays_panes());
        let done = chat.update(cx, |chat, cx| {
            chat.set_mode(mode, cx);
            chat.refer(references, !covered, window, cx)
        });
        if done.is_ok() && !covered {
            self.focus_selected = false;
        }
        done
    }

    /// [`Self::refer_in_chat`], telling the user what they can't see: that
    /// there is no composer, or what became of a message that is covered.
    fn refer_and_tell(&mut self, refer: &ReferInChat, window: &mut Window, cx: &mut Context<Self>) {
        let covered = self.tabs_covered();
        match self.refer_in_chat(&refer.0, window, cx) {
            Err(why) => self.toast(why.why(), None, cx),
            Ok(Referred::Added) if covered => {
                self.toast("Added to your message in the chat", None, cx)
            }
            Ok(Referred::AlreadyThere) if covered => {
                self.toast("Already in your message", None, cx)
            }
            Ok(_) => {}
        }
    }

    /// Shows what a prompt's reference names: a turn in its session, other
    /// changes in the changes panel. The hash of a commit the repository no
    /// longer has is copied, as is that of a range's last when they aren't
    /// in the branch.
    fn show_git_reference(
        &mut self,
        show: &ShowGitReference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use chasm_model::{ChangesReference, GitReference};
        let scope = match &show.0 {
            GitReference::Turn(t) => {
                let mention = chasm_model::SessionMention {
                    session: t.session,
                    turn: t.turn,
                };
                if let Err(why) = self.show_session_link(mention, cx) {
                    self.hint(why, cx);
                }
                return;
            }
            GitReference::Commit(c) => return self.show_named(c.hash.clone(), window, cx),
            GitReference::Commits(c) => {
                let first = c.oldest.hash.clone();
                let scope = match c.uncommitted {
                    true => chasm_protocol::ChangeScope::Since { first },
                    false => chasm_protocol::ChangeScope::Commits {
                        first,
                        last: c.newest.hash.clone(),
                    },
                };
                return self.show_commits(scope, c.newest.hash.clone(), window, cx);
            }
            GitReference::Changes(ChangesReference::Uncommitted {}) => {
                chasm_protocol::ChangeScope::Uncommitted {}
            }
            GitReference::Changes(ChangesReference::SinceBase { .. }) => {
                chasm_protocol::ChangeScope::Branch {}
            }
        };
        if let Some(worktree) = self.selected_worktree() {
            self.open_changes_at(worktree, scope, window, cx);
        }
    }

    /// Shows commit `hash` in the changes panel if the selected worktree's
    /// repository has it, on its branch or not, or copies the hash.
    fn show_named(&mut self, hash: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.selected_worktree() else {
            return self.copy(hash, cx);
        };
        let (host, named) = (self.host.id().clone(), vec![hash.clone()]);
        let read = chat::commit_links::lookup_on(&host, worktree.clone(), named, cx);
        cx.spawn_in(window, async move |this, cx| {
            let found = read.await.and_then(|mut found| found.pop()?);
            this.update_in(cx, |this, window, cx| {
                // Something else was selected meanwhile.
                if this.selected_worktree().as_ref() != Some(&worktree) {
                    return;
                }
                match found {
                    Some(commit) => {
                        let open = chat::OpenCommit { worktree, commit };
                        this.open_commit(&open, window, cx)
                    }
                    None => this.show_commit(hash, window, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Shows commit `hash` in the changes panel, as [`Self::show_commits`]
    /// does.
    fn show_commit(&mut self, hash: String, window: &mut Window, cx: &mut Context<Self>) {
        let scope = chasm_protocol::ChangeScope::Commits {
            first: hash.clone(),
            last: hash.clone(),
        };
        self.show_commits(scope, hash, window, cx);
    }

    /// Shows commits in the changes panel, or copies `hash` if they aren't
    /// in the worktree's branch.
    fn show_commits(
        &mut self,
        scope: chasm_protocol::ChangeScope,
        hash: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = self.selected_worktree() else {
            return self.copy(hash, cx);
        };
        let gone = self.shown_changes().is_some_and(|view| {
            let view = view.read(cx);
            view.knows_commits(&worktree) && !view.lists(&scope)
        });
        if gone {
            return self.copy(hash, cx);
        }
        if let Some(view) = self.open_changes(worktree, window, cx) {
            view.update(cx, |view, cx| view.show_commits(scope, hash, cx));
        }
    }

    /// The selected agent's chat.
    fn selected_chat(&self) -> Option<&Entity<ChatView>> {
        match self.loose {
            Some(_) => self.loose_chat.as_ref(),
            None => self.selected_slot()?.chat.as_ref(),
        }
    }

    fn index_current(&self, cx: &App) -> bool {
        matches!(
            self.hub.read(cx).view(&self.index),
            Some((View::Index(_), true))
        )
    }

    /// Queues opening **Use current files** for `server_id` from the local
    /// draft session `origin_session`.
    pub(super) fn queue_use_current_files(
        &mut self,
        server_id: crate::hosts::ServerId,
        prompt: String,
        agent: chasm_protocol::LaunchAgent,
        origin_session: SessionId,
        again: Option<(ProjectId, crate::remote_launch::CurrentFiles)>,
        cx: &mut Context<Self>,
    ) {
        self.pending_sheet = Some(PendingSheet::UseCurrentFiles {
            server_id,
            prompt,
            agent,
            origin_session,
            again: again.map(Box::new),
        });
        cx.notify();
    }

    fn build_seed_context(
        &self,
        server_id: &crate::hosts::ServerId,
        continuation: Option<Box<crate::transfer::UseCurrentFilesContext>>,
        cx: &App,
    ) -> Option<crate::transfer::SeedContext> {
        let reg = HostRegistry::try_global(cx)?;
        let reg = reg.read(cx);
        let remote_entry = reg.entry(&HostId::Remote(server_id.clone()))?;
        let rec = remote_entry.record()?;
        let source_store_id = reg
            .local()
            .hub()
            .read(cx)
            .state()
            .store_id()
            .unwrap_or_default()
            .to_owned();
        // Always read local Git projects from HostId::Local; never assume the
        // project from the active chat.
        let local_projects = (reg.local().hub().read(cx).index())
            .map(|index| crate::transfer::local_git_projects(index.values()))
            .unwrap_or_default();
        Some(crate::transfer::SeedContext {
            server_id: server_id.clone(),
            host_name: remote_entry.display_name().to_owned(),
            dest_store_id: rec.store_id.clone(),
            dest_channel: rec.channel.clone(),
            source_store_id,
            local_projects,
            continuation,
        })
    }

    fn build_use_current_files_context(
        &self,
        server_id: &crate::hosts::ServerId,
        prompt: String,
        agent: chasm_protocol::LaunchAgent,
        origin_session: SessionId,
        cx: &App,
    ) -> Option<crate::transfer::UseCurrentFilesContext> {
        if !self.host.id().is_local() {
            return None;
        }
        let reg = HostRegistry::try_global(cx)?;
        let reg = reg.read(cx);
        let remote_entry = reg.entry(&HostId::Remote(server_id.clone()))?;
        let rec = remote_entry.record()?;
        let source_store_id = self
            .hub
            .read(cx)
            .state()
            .store_id()
            .unwrap_or_default()
            .to_owned();
        let wt = self.shown_worktree()?;
        let (proj_group, wt_group) = self.model.worktree(wt)?;
        if proj_group.kind != ProjectKind::Git {
            return None;
        }
        let origin_url =
            crate::transfer::origin::read_local_origin_url(std::path::Path::new(&wt.path));
        Some(crate::transfer::UseCurrentFilesContext {
            server_id: server_id.clone(),
            host_name: remote_entry.display_name().to_owned(),
            dest_store_id: rec.store_id.clone(),
            dest_channel: rec.channel.clone(),
            source_store_id,
            local_project: proj_group.id.clone(),
            local_project_name: proj_group.name.clone(),
            local_worktree: wt.clone(),
            local_branch: (!wt_group.detached).then(|| wt_group.label.clone()),
            base: wt_group.base.clone(),
            origin_url,
            origin_session: Some(origin_session),
            prompt,
            attachments: crate::transfer::attached(origin_session, cx),
            agent,
            again: None,
        })
    }

    fn build_bring_back_context(
        &self,
        worktree: &WorktreeRef,
        cx: &App,
    ) -> Option<crate::transfer::BringBackContext> {
        let HostId::Remote(server_id) = self.host.id().clone() else {
            return None;
        };
        let reg = HostRegistry::try_global(cx)?;
        let reg = reg.read(cx);
        let host_name = reg.host_display_name(self.host.id()).to_owned();
        let (dest_store_id, dest_channel) = reg
            .entry(self.host.id())
            .and_then(|e| e.record())
            .map(|r| (r.store_id.clone(), r.channel.clone()))
            .unwrap_or_default();
        let (proj_group, wt_group) = self.model.worktree(worktree)?;
        let origin = crate::transfer::TransferOriginStore::try_get(self.host.id(), worktree, cx);
        let local_index = reg.local().hub().read(cx).index()?;
        let local_projects = crate::transfer::local_git_projects(local_index.values());
        // Match ONLY via a verified `TransferOrigin` (or a unique confirmed
        // `RepoPairing` loaded inside `BringBackMachine`). Never guess by
        // display name — unrelated repos frequently share names.
        let verified_local = origin
            .as_ref()
            .and_then(|o| o.local_project.as_ref())
            .and_then(|pid| {
                local_projects
                    .iter()
                    .find(|p| p.project == *pid)
                    .map(|p| (p.project.clone(), p.name.clone()))
            });
        let (local_project, local_project_name) = match verified_local {
            Some((pid, name)) => (Some(pid), name),
            None => (None, String::new()),
        };
        let remote_agent_working = wt_group
            .agents
            .iter()
            .any(|a| matches!(a.status, chasm_protocol::SessionStatus::Working {}));
        Some(crate::transfer::BringBackContext {
            server_id,
            host_name,
            dest_store_id,
            dest_channel,
            remote_project: proj_group.id.clone(),
            remote_worktree: worktree.clone(),
            remote_branch: (!wt_group.detached).then(|| wt_group.label.clone()),
            remote_agent_working,
            local_project,
            local_project_name,
            local_projects,
            base: (origin.as_ref())
                .and_then(|o| {
                    o.local_head_at_departure
                        .clone()
                        .or(o.departure_tip.clone())
                })
                .or_else(|| wt_group.base.clone()),
            origin,
        })
    }

    fn transfer_sheet_event(
        &mut self,
        _: &Entity<crate::transfer::TransferSheet>,
        event: &crate::transfer::TransferSheetEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::transfer::TransferSheetEvent;
        match event {
            TransferSheetEvent::Close => {
                self.sheet = None;
                self.focus_selected = true;
                cx.notify();
            }
            TransferSheetEvent::Toast(text) => {
                self.toast(text.clone(), None, cx);
            }
            TransferSheetEvent::Banner(text) => {
                self.notice = Some(Notice::Failed(text.clone()));
                self.sheet = None;
                self.focus_selected = true;
                cx.notify();
            }
            TransferSheetEvent::LaunchSubmitted(_req_id) => {
                self.sheet = None;
                self.focus_selected = true;
                cx.notify();
            }
            TransferSheetEvent::OpenRemoteProject {
                server_id,
                worktree,
            } => {
                cx.emit(WindowEvent::OpenRemoteWorktree(
                    server_id.clone(),
                    worktree.clone(),
                ));
            }
            TransferSheetEvent::OpenLocalWorktree(worktree) => {
                cx.emit(WindowEvent::OpenLocalWorktree(worktree.clone()));
            }
            TransferSheetEvent::StartSeedCopy {
                server_id,
                continuation,
            } => {
                self.sheet = None;
                self.pending_sheet = Some(PendingSheet::CopyFromLocal {
                    server_id: server_id.clone(),
                    continuation: continuation.clone(),
                });
                let _ = window;
                cx.notify();
            }
            TransferSheetEvent::SeedFinishedForLaunch { worktree, context } => {
                cx.emit(WindowEvent::ListRemoteWorktree(
                    context.server_id.clone(),
                    worktree.clone(),
                ));
                self.sheet = None;
                self.pending_sheet = Some(PendingSheet::UseCurrentFilesDirect {
                    context: context.clone(),
                });
                cx.notify();
            }
        }
    }

    /// Whether a sheet, the popup or the chooser is open. Each takes the
    /// keys and the pointer, so nothing that opens another of them, or
    /// starts a rename, runs meanwhile.
    fn modal_open(&self) -> bool {
        self.sheet.is_some() || self.popup.is_some() || self.chooser.is_some()
    }

    /// Whether the keys go to an overlay's own input: [`Self::modal_open`],
    /// a name being edited in place, or the cover of a window that is
    /// restarting. The keymap's commands don't run then, and neither does a
    /// popup or the switcher open.
    fn keys_taken(&self) -> bool {
        self.modal_open() || self.renaming.is_some() || self.restart_covered
    }

    /// Whether something is drawn over the panes, so they show but don't
    /// take input: [`Self::keys_taken`], or the profile switcher.
    fn overlays_panes(&self) -> bool {
        self.keys_taken() || self.switcher.is_some()
    }

    /// Whether a sheet or the chooser replaces the tabs on screen, so no
    /// agent or terminal of theirs is in view.
    fn hides_tabs(&self) -> bool {
        self.sheet.is_some() || self.chooser.is_some()
    }

    /// Whether an overlay keeps the focus until it is done, so the
    /// selection isn't given it: any overlay, the armed prefix, a menu or
    /// a popover beside the sidebar.
    fn holds_focus(&self) -> bool {
        self.overlays_panes()
            || self.prefix.is_armed()
            || self.menu.is_some()
            || self.processes.is_some()
            || self.github.is_some()
    }

    /// Whether the prefix can't be armed now: a sheet, the chooser, a name
    /// being edited, a menu or a popover beside the sidebar has the keys, or
    /// it is armed already. The popup doesn't prevent it, as the prefix works
    /// in it.
    fn prefix_blocked(&self) -> bool {
        self.sheet.is_some()
            || self.chooser.is_some()
            || self.renaming.is_some()
            || self.prefix.is_armed()
            || self.menu.is_some()
            || self.processes.is_some()
            || self.github.is_some()
    }

    /// Whether an overlay hides the panes, or dims all of the window: a
    /// sheet, the chooser, the popup or the cover of a window that is
    /// restarting. The others leave what they aren't over in view.
    fn dims_window(&self) -> bool {
        self.modal_open() || self.restart_covered
    }

    /// Whether the sidebar's hover cards and the peek must stay hidden:
    /// [`Self::covered`], or the chooser.
    fn sidebar_covered(&self) -> bool {
        self.covered() || self.chooser.is_some()
    }

    /// Whether something is over the window that a native view or layer in it
    /// would be drawn over. `resources` is whether those of the resources are.
    fn covers_native(&self, resources: bool, cx: &App) -> bool {
        self.sidebar_covered()
            || self.launch_veiled(cx)
            || resources
            || self.peek.read(cx).shown().is_some()
            || self.viewer_covers(cx)
    }

    /// Whether a chat's viewer of pictures is open over the window.
    fn viewer_covers(&self, cx: &App) -> bool {
        use crate::chat::viewer::ImageHost as _;
        (self.slots.values())
            .filter_map(|s| s.chat.as_ref())
            .chain(&self.loose_chat)
            .any(|c| c.read(cx).viewer_open())
    }

    /// Whether an overlay covers the window and takes the pointer. The
    /// chooser isn't counted: see [`Self::sidebar_covered`].
    fn covered(&self) -> bool {
        self.processes.is_some()
            || self.github.is_some()
            || self.sheet.is_some()
            || self.popup.is_some()
            || self.prefix.is_armed()
            || self.renaming.is_some()
            || self.menu.is_some()
            || self.switcher.is_some()
            || self.restart_covered
    }

    fn banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let held = self.actions_shown.close_held.clone();
        let notice = (self.notice.clone())
            .or_else(|| (self.actions_shown.notice.clone()).map(Notice::Failed));
        if held.is_none()
            && let Some(notice) = notice
        {
            let asks = matches!(notice, Notice::RebaseBusy(_) | Notice::UpdateBusy(_));
            let tone = if asks { style::wait() } else { style::fail() };
            let action = match &notice {
                Notice::Failed(_) | Notice::Refused(_) => None,
                Notice::RebaseStopped { .. } => None,
                Notice::RebaseBusy(asked) => {
                    let asked = asked.clone();
                    Some(
                        button("review-rebase-busy", "Review…").on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                this.notice = None;
                                this.pending_sheet = Some(PendingSheet::RebaseBusy(asked.clone()));
                                cx.notify();
                            },
                        )),
                    )
                }
                Notice::UpdateConflict(conflict) => {
                    let conflict = conflict.clone();
                    Some(
                        button("ask-to-update", "Ask an agent…").on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                this.notice = None;
                                let project = conflict.worktree.project.clone();
                                this.ask_in_main(project, &conflict.prompt(), cx);
                                cx.notify();
                            },
                        )),
                    )
                }
                Notice::UpdateBusy(asked) => {
                    let worktree = asked.worktree.clone();
                    Some(
                        button("update-anyway", "Update anyway").on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                this.update_main_in(worktree.clone(), true, cx);
                            },
                        )),
                    )
                }
            };
            let terminal = match &notice {
                Notice::RebaseStopped { worktree, .. }
                | Notice::UpdateConflict(update_main::Conflict { worktree, .. }) => {
                    let worktree = worktree.clone();
                    Some(
                        button("rebase-terminal", "Open terminal").on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                this.notice = None;
                                this.new_shell(worktree.clone(), cx);
                                cx.notify();
                            },
                        )),
                    )
                }
                _ => None,
            };
            return Some(
                strip(tone, notice.into_text(), None, cx)
                    .children(action)
                    .children(terminal)
                    .children(
                        (!asks)
                            .then(|| self.diagnose_button("diagnose", cx))
                            .flatten(),
                    )
                    .child(button("dismiss-notice", "Dismiss").on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            if this.notice.take().is_none() {
                                this.actions.update(cx, |a, cx| a.dismiss_focus_notice(cx));
                            }
                            cx.notify();
                        },
                    )))
                    .into_any_element(),
            );
        }
        // The app let chasmd go to restart into an update.
        if crate::updates::Updates::try_global(cx).is_some_and(|u| u.read(cx).restarting()) {
            return None;
        }
        if self.restart_covers(cx) {
            return None;
        }
        if self.restart_phase(cx).is_some() {
            return Some(self.restart_banner(cx));
        }
        if self.server_unreachable(cx)
            && let HostId::Remote(server_id) = self.host.id().clone()
        {
            if self.hub.read(cx).just_dropped() {
                return None;
            }
            let state = self.hub.read(cx).state();
            let host_name = HostRegistry::try_global(cx)
                .map(|r| r.read(cx).host_display_name(self.host.id()).to_owned())
                .unwrap_or_else(|| server_id.to_string());
            let explicit = self.remote_explicitly_disconnected(cx);
            let spec = remote_connection_banner(&host_name, explicit, state);
            let tone = if spec.connecting {
                style::muted()
            } else {
                style::wait()
            };
            let (tone, message) = match held {
                Some(held) => (style::wait(), held),
                None => (tone, spec.message),
            };
            let srv_for_btn = server_id.clone();
            return Some(
                strip(
                    tone,
                    message,
                    spec.detail.map(|d| {
                        chasm_ui::selectable::SelectableText::new(
                            "banner-detail-text",
                            SharedString::from(d),
                        )
                        .into_any_element()
                    }),
                    cx,
                )
                .when(spec.show_diagnose, |d| {
                    d.children(self.diagnose_button("diagnose", cx))
                })
                .children(spec.reconnect.then(|| {
                    button("reconnect-host", "Reconnect").on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            if let Some(reg) = HostRegistry::try_global(cx) {
                                if let Err(err) =
                                    reg.update(cx, |r, cx| r.reconnect_remote(&srv_for_btn, cx))
                                {
                                    this.notice = Some(Notice::Failed(err));
                                    cx.notify();
                                }
                            } else {
                                this.hub.update(cx, |hub, cx| hub.retry(cx));
                            }
                        },
                    ))
                }))
                .into_any_element(),
            );
        }
        let Some(note) = self.connection_note(cx) else {
            return match held {
                Some(held) => Some(strip(style::wait(), held, None, cx).into_any_element()),
                // The settings page lists the file's problems itself.
                None if self.settings.is_some() || self.diagnostics.is_some() => None,
                None if self.hub.read(cx).state().connected() => self.config_banner(cx),
                None => None,
            };
        };
        if held.is_none() && self.launch_shown() {
            return None;
        }
        // The held close's notice keeps the connection's Retry, which a
        // save may need first.
        let (tone, message) = match held {
            Some(held) => (style::wait(), held),
            None => (note.tone, note.message),
        };
        Some(
            strip(
                tone,
                message,
                note.detail.map(|d| {
                    chasm_ui::selectable::SelectableText::new("banner-detail-text", d)
                        .into_any_element()
                }),
                cx,
            )
            .children(
                note.diagnose
                    .then(|| self.diagnose_button("diagnose", cx))
                    .flatten(),
            )
            .children(note.retry.then(|| self.retry_button(cx)))
            .into_any_element(),
        )
    }

    /// The main area, or the changes panel over all of it. A panel beside
    /// it isn't part of the pane: see [`Self::beside_changes`].
    fn pane(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.changes_maximised()
            && let Some(changes) = self.shown_changes()
        {
            self.main_edge.set(None);
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .children(self.title_row(cx))
                .children(self.crash_banner(cx))
                .children(self.banner(cx))
                .child(div().flex_1().min_h_0().child(changes.clone()));
        }
        let veil = self.launch_veil(window, cx);
        self.main_area(window, cx).relative().children(veil)
    }

    /// The worktree whose tab strip the main area has, unless a page is over
    /// it.
    fn stripped_worktree(&self, cx: &App) -> Option<&WorktreeRef> {
        (self.staged_worktree().or(self.worktree.as_ref()))
            .filter(|_| self.loose.is_none() && !self.launch_shown())
            .filter(|w| self.tab.is_some() || self.listed_in_sidebar(w, cx))
            .or_else(|| self.staged_worktree())
    }

    fn shows_strip(&self, cx: &App) -> bool {
        self.stripped_worktree(cx).is_some()
    }

    /// A worktree's tab strip at the window's top edge, what the window
    /// has to say under it, then what is in view. It paints no background
    /// of its own: the window's, in the same colour, shows through, and a
    /// second window-sized fill would cost a quarter of every frame on a
    /// large display.
    fn main_area(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let area = div().flex_1().min_w_0().h_full().flex().flex_col();
        if let Some(open) = &self.history {
            return area
                .children(self.title_row(cx))
                .children(self.crash_banner(cx))
                .children(self.banner(cx))
                .child(edge(self.main_edge.clone()))
                .child(div().flex_1().min_h_0().child(open.view.clone()));
        }
        if let Some(open) = &self.diagnostics {
            return area
                .when(self.controls.is_client(), |a| {
                    a.children(self.title_row(cx))
                })
                .children(self.crash_banner(cx))
                .children(self.banner(cx))
                .child(edge(self.main_edge.clone()))
                .child(div().flex_1().min_h_0().child(open.view.clone()));
        }
        if let Some(open) = &self.usage {
            return area
                .children(self.title_row(cx))
                .children(self.crash_banner(cx))
                .children(self.banner(cx))
                .child(edge(self.main_edge.clone()))
                .child(div().flex_1().min_h_0().child(open.view.clone()));
        }
        if let Some(open) = &self.archive {
            return area
                .children(self.title_row(cx))
                .children(self.crash_banner(cx))
                .children(self.banner(cx))
                .child(edge(self.main_edge.clone()))
                .child(self.archive_page(open, cx));
        }
        if let Some(open) = &self.settings {
            return area
                .when(self.controls.is_client(), |a| {
                    a.children(self.title_row(cx))
                })
                .children(self.crash_banner(cx))
                .children(self.banner(cx))
                .child(edge(self.main_edge.clone()))
                .child(div().flex_1().min_h_0().child(open.view.clone()));
        }
        let launching = self.launch_shown();
        let worktree = self.stripped_worktree(cx).cloned();
        let area = match &worktree {
            Some(w) => area.child(titlebar::fit_corners(self.tab_strip(w, window, cx))),
            None => match self.ghost_strip(cx).filter(|_| launching) {
                Some(strip) => area.child(titlebar::fit_corners(strip)),
                None => area.children(self.title_row(cx)),
            },
        };
        let area = area
            .children(self.crash_banner(cx))
            .children(self.banner(cx))
            .child(edge(self.main_edge.clone()));
        if launching {
            return area.child(self.launch_page(cx));
        }
        if self.stage() == Some(opening::Stage::Tab) {
            return area.child(self.staged());
        }
        if let Some(loose) = self.loose {
            return area
                .child(self.loose_leaf(loose, cx))
                .children(self.checkout_notice(cx));
        }
        let Some(worktree) = worktree else {
            return area.child(self.start_page(cx));
        };
        match &self.tab {
            Some(tab) => area.child(self.render_tab(tab, cx)),
            None => area.child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.empty_worktree(&worktree, cx))
                    // Over the space above its name.
                    .children(
                        self.setup_head_of(&worktree, None, None, cx)
                            .map(setup::Head::bar),
                    ),
            ),
        }
    }

    fn tab_strip(
        &self,
        worktree: &WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let tabs = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), _)) => view
                .layouts
                .get(worktree)
                .map(|layout| self.ops.picked(layout))
                .map(|layout| workspace::tabs(&layout, &self.model, |id| self.mark(id))),
            _ => None,
        };
        let mut tabs = tabs.unwrap_or_default();
        let opening = self.staged_tab(worktree, cx);
        if opening.is_some() {
            for tab in &mut tabs {
                tab.active = false;
            }
        }
        let renaming = self
            .renaming
            .as_ref()
            .and_then(|r| r.tab().filter(|(w, _)| *w == worktree).map(|t| (r, t.1)))
            .map(|(r, window)| (window, self.rename_editor(r, cx)));
        let popup = self
            .scoped_popup(Some(worktree.clone()))
            .and_then(|of| self.popup_row(&of))
            .filter(|p| p.is_live())
            .map(|p| (p.name().to_owned(), true));
        let _ = window;
        let this = cx.entity().downgrade();
        tabs::render(
            tabs::Props {
                host: self.host.id().clone(),
                worktree: worktree.clone(),
                tabs,
                opening,
                // A drag let go anywhere takes its indicator with it.
                drop: self.tab_drop.clone().filter(|_| cx.has_active_drag()),
                can_act: self.lists_current(cx),
                as_of: self.hub.read(cx).as_of(),
                renaming,
                popup,
                drag: self.drag.clone(),
                lead: self.title_lead(cx),
                trail: self.main_trail().map(IntoElement::into_any_element),
                title_bar: self.strip_is_title_bar(),
                rest: self.tabs_rest(cx),
            },
            move |event, window, cx| {
                let _ = this.update(cx, |this, cx| this.tab_event(event, window, cx));
            },
        )
    }

    /// Whether the sidebar lists `worktree`'s project. A selection of one
    /// it doesn't is not shown and nothing acts on it.
    fn listed_in_sidebar(&self, worktree: &WorktreeRef, cx: &App) -> bool {
        !self.workspace_loaded || !self.loaded || self.all_projects(cx).lists(worktree)
    }

    /// Home's worktree, once it is a project.
    fn home_worktree(&self) -> Option<WorktreeRef> {
        (self.model.projects.iter())
            .find(|p| p.kind == ProjectKind::Home)
            .and_then(|p| {
                self.main_worktree(&p.id).or_else(|| {
                    Some(WorktreeRef {
                        project: p.id.clone(),
                        path: p.worktrees.first()?.path.clone(),
                    })
                })
            })
    }

    /// Moves the window where the main area has no title bar of its own.
    fn title_space(&self) -> impl IntoElement + use<> {
        self.drag
            .area("empty-title-space")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(titlebar::ROW_HEIGHT))
    }

    /// What the main area says with nothing open and no past sessions: a
    /// way to open a project, or to start in Home.
    fn nothing_open(&self, cx: &mut Context<Self>) -> Div {
        let can_act = self.lists_current(cx);
        let home = self.home_worktree();
        let tutorial = self.new_here().then(|| {
            div()
                .id("empty-tutorial")
                .group("empty-tutorial")
                .children(crate::dev_control::maybe_target(|| "empty-tutorial"))
                .debug_selector(|| "empty-tutorial".to_owned())
                .mt(style::r(4.))
                .px(style::r(8.))
                .py(style::r(4.))
                .rounded(style::radius::R6)
                .flex()
                .items_center()
                .gap(style::r(5.))
                .ty(style::ty::LABEL)
                .cursor_pointer()
                .hover(|s| s.bg(style::hover()))
                .on_click(|_: &ClickEvent, _, cx| {
                    crate::dev_control::open_url(&crate::menu_bar::docs_url("/tutorial/"), cx)
                })
                .child(div().text_color(style::faint()).child("New to Chasm?"))
                .child(
                    div()
                        .text_color(style::muted())
                        .group_hover("empty-tutorial", |s| s.text_color(style::text()))
                        .child("Read the tutorial"),
                )
                .child(
                    icon(Icon::ArrowUpRight, style::icon::I12)
                        .text_color(style::faint())
                        .group_hover("empty-tutorial", |s| s.text_color(style::muted())),
                )
        });
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(style::r(6.))
                    .text_center()
                    .child(icon(Icon::Repo, style::icon::I22).text_color(style::faint()))
                    .child(
                        div()
                            .ty(style::ty::BODY)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(style::text2())
                            .child(match self.host.id() {
                                HostId::Local => SharedString::from("Open a project"),
                                remote => {
                                    let name = HostRegistry::try_global(cx)
                                        .map(|r| r.read(cx).host_display_name(remote).to_owned())
                                        .unwrap_or_else(|| remote.to_string());
                                    SharedString::from(format!("Open a project on {name}"))
                                }
                            }),
                    )
                    .child(
                        div()
                            .max_w(style::r(360.))
                            .ty(style::ty::LABEL)
                            .text_color(style::faint())
                            .child(
                                "Open a Git repository or any folder to run agents and terminals in it.",
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("empty-open-project", "Open project…")
                        .tooltip_beside(|_, cx| {
                            crate::tooltip::command("Open project…", prefix::Cmd::OpenProject, cx)
                        })
                        .when(can_act, |b| {
                            b.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_project(window, cx)
                            }))
                        }),
                    )
                    .children(home.map(|home| {
                        button("empty-start-home", "Open shell in Home").when(can_act, |b| {
                            b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.new_shell(home.clone(), cx)
                            }))
                        })
                    })),
            )
            .children(tutorial)
            .child(self.title_space())
    }

    /// A worktree without tabs offers to open one, says where its branch
    /// stands and what it has of its own, and offers to remove it.
    fn empty_worktree(&self, worktree: &WorktreeRef, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let can_act = self.lists_current(cx);
        let (project, name, branch) = match self.model.worktree(worktree) {
            Some((p, w)) => (Some(p.name.clone()), w.label.clone(), !w.folder),
            None => (None, crate::paths::tilde(&worktree.path), false),
        };
        let named = project.is_some();
        let eyebrow = |text: SharedString, color| {
            div()
                .flex_none()
                .ty(style::ty::CAPTION)
                .text_color(color)
                .child(text)
        };
        let title = div()
            .flex()
            .items_center()
            .gap(style::r(8.))
            .children(branch.then(|| {
                crate::icons::icon(crate::icons::Icon::Branch, style::icon::I14)
                    .text_color(style::muted())
            }))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .ty(style::ty::TITLE.mono())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(style::strong())
                    .child(SharedString::from(name)),
            )
            .children(self.worktree_verdict(worktree).map(|v| v.ml(style::r(4.))));
        let header = div()
            .flex()
            .flex_col()
            .gap(style::r(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::r(6.))
                    .children(project.map(|p| eyebrow(p.into(), style::muted())))
                    .when(named, |row| row.child(eyebrow("·".into(), style::faint())))
                    .child(eyebrow("No tabs open".into(), style::faint())),
            )
            .child(title);
        let shell = worktree.clone();
        let actions =
            div()
                .pt(style::r(20.))
                .flex()
                .items_center()
                .gap_2()
                .child(button("empty-new-agent", "New Agent").when(can_act, |b| {
                    b.on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.new_agent(cx)))
                }))
                .child(button("empty-new-shell", "New Shell").when(can_act, |b| {
                    b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.new_shell(shell.clone(), cx)
                    }))
                }))
                .child(div().flex_1())
                .children(self.remove_button(worktree, can_act, cx));
        // The past sessions go over the commits, which wait a moment for
        // them rather than move once shown.
        let mut sessions = self.recent_sessions(worktree, cx);
        let late = self.recent.as_ref().is_some_and(projects::Recent::late);
        let settled = (self.recent.as_ref()).is_none_or(projects::Recent::settled);
        // Anchored to the top, so the name stays put from one worktree to
        // the next whatever each has to list.
        let content = div()
            .w_full()
            .max_w(style::r(668.))
            .px(style::column::GUTTER)
            .pt(style::r(56.))
            .pb(style::r(40.))
            .flex()
            .flex_col()
            .child(header)
            .children(self.worktree_status(worktree).map(|s| s.pt(style::r(18.))))
            .debug_selector(|| "empty-worktree-body".into())
            .child(actions)
            .children(sessions.take_if(|_| !late))
            .children(
                settled
                    .then(|| self.worktree_commits(worktree, cx))
                    .flatten(),
            )
            .children(sessions);
        div()
            .id("empty-worktree")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(content),
            )
    }
}

/// The least space round a terminal's grid, which its pane paints in the
/// terminal's colours. `command_popup::card_chrome` counts it.
fn terminal_padding() -> gpui::Edges<gpui::Rems> {
    gpui::Edges {
        top: style::r(8.),
        right: style::r(12.),
        bottom: style::r(10.),
        left: style::r(12.),
    }
}

fn placeholder(text: impl Into<SharedString>) -> Div {
    div()
        .ty(style::ty::UI)
        .text_color(style::faint())
        .child(text.into())
}

/// Marks a pane whose daemon actions are unavailable.
fn read_only() -> Div {
    div()
        .flex_none()
        .px(style::r(7.))
        .rounded(style::radius::R9)
        .border_1()
        .border_color(style::edge())
        .ty(style::ty::MICRO)
        .text_color(style::muted())
        .debug_selector(|| "read-only".to_owned())
        .child("read-only")
}

/// A line across the window's top, about the connection or a failure.
/// Its text and the buttons added after it share a centre line; the dot
/// sits beside the text's first line.
fn strip(tone: gpui::Rgba, message: String, detail: Option<gpui::AnyElement>, cx: &App) -> Strip {
    let said = div()
        .flex_grow(1.)
        .flex_shrink(1.)
        .flex_basis(style::r(300.))
        .min_w_0()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .flex_none()
                .h(style::ty::UI.line)
                .flex()
                .items_center()
                .child(crate::icons::beside_text(
                    sidebar::status_dot(tone, false),
                    style::ty::UI,
                    cx,
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .ty(style::ty::UI)
                        .text_color(style::text())
                        .child(message),
                )
                .children(detail.map(|d| {
                    chasm_ui::scroll_edges::shaded(
                        div()
                            .id("banner-detail")
                            .max_h(style::r(160.))
                            .overflow_y_scroll()
                            .ty(style::ty::CAPTION.mono())
                            .text_color(style::muted())
                            .child(d),
                    )
                })),
        );
    Strip {
        said,
        buttons: Vec::new(),
    }
}

/// A banner. Its children are its buttons, which stand beside what it says,
/// or in a row under it where that would leave the text too little room.
#[derive(IntoElement)]
struct Strip {
    said: Div,
    buttons: Vec<gpui::AnyElement>,
}

impl ParentElement for Strip {
    fn extend(&mut self, elements: impl IntoIterator<Item = gpui::AnyElement>) {
        self.buttons.extend(elements);
    }
}

impl gpui::RenderOnce for Strip {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .id("banner")
            .relative()
            .children(crate::dev_control::maybe_target(|| "banner"))
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_3()
            .gap_y_2()
            .px_4()
            .py_2()
            .bg(style::panel2())
            .border_b_1()
            .border_color(style::border())
            .child(self.said)
            .children((!self.buttons.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .max_w_full()
                    .ml_auto()
                    .gap_x_3()
                    .gap_y_2()
                    .children(self.buttons)
            }))
    }
}

pub(crate) fn button(id: &'static str, label: impl Into<SharedString>) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex_none()
        .px(style::r(10.))
        .py(style::r(3.))
        .rounded(style::radius::R6)
        .border_1()
        .border_color(style::edge())
        .ty(style::ty::LABEL)
        .text_color(style::text())
        .cursor_pointer()
        .hover(|s| s.bg(style::hover()))
        .active(|s| s.bg(style::press()))
        .child(label.into())
}

/// Which Settings view a host asks [`Root`] to open on `HostId::Local`.
#[derive(Clone, Debug)]
pub(crate) enum SettingsRequest {
    General,
    Section(crate::settings::Section),
    AddProjectRoot,
    Server(crate::hosts::ServerId),
    AddServer,
}

/// Events bubbled from a per-host [`Shell`] up to [`Root`] for window-wide
/// multi-host actions.
#[derive(Clone, Debug)]
pub(crate) enum WindowEvent {
    StepLine {
        forward: bool,
    },
    NextAttention(Option<chasm_protocol::AttentionRank>),
    SelectNumberedLine(u8),
    /// Switches to the past session's machine and acts on it there.
    ActOnPast(Hosted<crate::history::HistoryAct>),
    OpenRemoteProject(crate::hosts::ServerId),
    /// The project picker goes on at machine `to`; it was opened at `from`.
    SwitchPicker {
        from: HostId,
        to: HostId,
        query: String,
        opens: Opens,
    },
    /// A picker that changed machines ended: dismissed, back to the machine
    /// it was opened at, else at the one shown.
    PickerEnded {
        back_to: Option<HostId>,
    },
    /// Switches to the server and opens a worktree of one of its projects.
    OpenRemoteWorktree(crate::hosts::ServerId, WorktreeRef),
    /// Opens a worktree of a server's project there, so that the sidebar
    /// lists the project, and stays where the user is.
    ListRemoteWorktree(crate::hosts::ServerId, WorktreeRef),
    CopyFromLocal(crate::hosts::ServerId),
    DisconnectServer(crate::hosts::ServerId),
    ReconnectServer(crate::hosts::ServerId),
    OpenOn(Hosted<Selection>),
    /// Says `text` where the user is, with a button that does `undo`.
    Offer {
        text: String,
        undo: toasts::ToastAction,
    },
    /// Does in the other machine what a row of its in the sidebar does.
    ActOn(Hosted<Box<SidebarEvent>>),
    /// Switches to the machine of the visit Back or Forward is going to.
    GoToVisit {
        host: HostId,
        forward: bool,
    },
    OpenLocalWorktree(WorktreeRef),
    /// Opens the program of a status bar item, at this path on this
    /// machine, in the editor.
    EditProgram(String),
    /// Opens a chat on this machine to repair a broken status bar item.
    FixStatusItem(status_bar::bar::Failure),
    /// Steps the size of the terminals or the UI's text, asked for in the
    /// host shown.
    StepSize {
        terminal: bool,
        larger: Option<bool>,
    },
    OpenSettings(SettingsRequest),
    SettingsClosed,
    ClearSettingsReturn,
    RefreshStatus,
    /// Says `text` in the host shown, which may be another than the one it
    /// is about: for a while, or if something `failed`, until dismissed.
    Say {
        text: String,
        failed: bool,
    },
}

impl gpui::EventEmitter<WindowEvent> for Shell {}

/// Connectivity decision for one remote terminal pane.
#[derive(Clone)]
enum RemoteTerminalState {
    Ended,
    Suspended { reconnecting: bool },
    Ready(chasm_terminal_view::TerminalEndpoint),
    Unavailable,
}

/// One mounted host shell paired with its window-event subscription.
struct MountedHost {
    shell: Entity<Shell>,
    _subs: [Subscription; 2],
}

/// The window's root view: the [`Shell`]'s frame, which holds its own
/// pane as a cached view. GPUI renders the root on every frame, so a frame
/// drawn for something outside the pane, as a spinner's tick or the
/// sidebar's scroll, renders this and the frame but not the pane.
pub struct Root {
    shells: std::collections::BTreeMap<HostId, MountedHost>,
    active_host: HostId,
    /// Remote host to restore when Settings (opened against Local) closes via `esc`.
    settings_return_host: Option<HostId>,
    collapsed_hosts: std::collections::BTreeSet<HostId>,
    multi_sidebar: Option<(Entity<multi_sidebar::MultiSidebar>, Entity<Spinners>)>,
    pending_scroll_to_host: Option<HostId>,
    while_away:
        std::collections::BTreeMap<crate::hosts::ServerId, crate::sidebar::hosts::WhileAwaySummary>,
    recovery: crate::reconnect::RecoveryTracker,
    recovery_rev: u64,
    traversal: Option<(traversal::Key, HostId)>,
    peers: Rc<peers::Peers>,
    /// Set while the window waits for the server the last one showed.
    reopening: Option<reopening::Reopening>,
    paths: ChannelPaths,
    _registry_sub: Subscription,
    _launch_sub: Option<Subscription>,
    _window_subs: Vec<Subscription>,
}

impl Root {
    fn build_mounted_host(
        handle: HostHandle,
        paths: ChannelPaths,
        peers: &Rc<peers::Peers>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> MountedHost {
        let host = handle.id().clone();
        let shell = cx.new(|cx| Shell::new_for_host(handle, paths, active, window, cx));
        shell.update(cx, |shell, _| shell.peers = peers.clone());
        peers.add(host.clone(), &shell);
        // The status bar shows this machine's state and every machine's
        // agents in each view.
        let seen = cx.observe_in(&shell, window, move |this: &mut Self, _, window, cx| {
            // Something of the user's may have closed.
            this.leave_empty_page(window, cx);
            this.settle_while_away(&host, cx);
            if this.shells.len() > 1 && this.active_host != host {
                let active = this.active_shell().clone();
                active.update(cx, |shell, cx| shell.follow_machines(cx));
                cx.notify();
            }
        });
        let sub = cx.subscribe_in(
            &shell,
            window,
            |this, _, event: &WindowEvent, window, cx| this.handle_window_event(event, window, cx),
        );
        MountedHost {
            shell,
            _subs: [sub, seen],
        }
    }

    fn mount_host(
        &mut self,
        host_id: HostId,
        handle: HostHandle,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mounted = Self::build_mounted_host(
            handle,
            self.paths.clone(),
            &self.peers.clone(),
            active,
            window,
            cx,
        );
        self.shells.insert(host_id, mounted);
    }

    fn unmount_host(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        self.shells.remove(host_id);
        self.peers.remove(host_id);
        self.collapsed_hosts.remove(host_id);
        if let HostId::Remote(srv_id) = host_id {
            crate::kept::forget_server(srv_id, cx);
            self.while_away.remove(srv_id);
            self.recovery.cancel(srv_id);
            self.recovery_rev = self.recovery_rev.wrapping_add(1);
        }
        crate::transfer::TransferOriginStore::update_if_present(cx, |store| {
            store.remove_host(host_id);
        });
        crate::resources::Latest::remove_host(host_id, cx);
    }

    pub(crate) fn recovery_rev(&self) -> u64 {
        self.recovery_rev
    }

    pub fn new(paths: ChannelPaths, window: &mut Window, cx: &mut Context<Self>) -> Self {
        chasm_ui::theme::sync_window(window, cx);
        cx.observe_window_appearance(window, |_, window, cx| {
            chasm_ui::theme::sync_window(window, cx);
        })
        .detach();
        if cx
            .try_global::<crate::transfer::TransferOriginStore>()
            .is_none()
        {
            crate::transfer::TransferOriginStore::init(&paths.data_dir, cx);
        }
        let registry = HostRegistry::global(cx);
        let handles = registry.read(cx).handles();
        let mut shells = std::collections::BTreeMap::new();
        let peers = Rc::<peers::Peers>::default();
        let (active_host, mut page) = reopening::place(cx);
        let last = crate::last_place::get(cx);
        let collapsed_hosts = (handles.iter().map(|h| h.id()))
            .filter(|id| last.folds(id))
            .cloned()
            .collect();
        for handle in handles {
            let id = handle.id().clone();
            let active = id == active_host;
            let mounted =
                Self::build_mounted_host(handle, paths.clone(), &peers, active, window, cx);
            if active {
                let page = page.take();
                mounted.shell.update(cx, |shell, _| {
                    shell.page_to_open = page;
                    shell.place_to_open = last.automation();
                });
            }
            shells.insert(id, mounted);
        }
        let registry_sub = cx.subscribe_in(
            &registry,
            window,
            |this, registry, event: &HostChange, window, cx| match event {
                HostChange::Added(host_id) => {
                    if !this.shells.contains_key(host_id)
                        && let Some(handle) = registry.read(cx).get(host_id)
                    {
                        this.mount_host(host_id.clone(), handle, false, window, cx);
                        cx.notify();
                    }
                }
                HostChange::Removed(host_id) => {
                    if !host_id.is_local() {
                        this.unmount_host(host_id, cx);
                        this.peers.navigation.borrow_mut().forget(host_id);
                        if &this.active_host == host_id {
                            this.activate_host(HostId::Local, window, cx);
                        }
                        let active = this.active_shell().clone();
                        active.update(cx, |shell, cx| shell.follow_machines(cx));
                        cx.notify();
                    }
                }
                HostChange::Replaced(host_id) => {
                    if !host_id.is_local()
                        && let Some(handle) = registry.read(cx).get(host_id)
                    {
                        let was_active = &this.active_host == host_id;
                        this.unmount_host(host_id, cx);
                        this.mount_host(host_id.clone(), handle, was_active, window, cx);
                        cx.notify();
                    }
                }
                HostChange::Updated(host_id) => {
                    if let HostId::Remote(srv_id) = host_id
                        && registry
                            .read(cx)
                            .entry(host_id)
                            .and_then(|e| e.record())
                            .is_some_and(|r| r.explicitly_disconnected)
                    {
                        this.recovery.cancel(srv_id);
                        this.recovery_rev = this.recovery_rev.wrapping_add(1);
                    }
                    this.follow_reopening(window, cx);
                    cx.notify();
                }
                HostChange::Reconnected { host, connection } => {
                    if let HostId::Remote(server_id) = host {
                        this.begin_recovery(server_id.clone(), *connection, cx);
                    }
                    this.follow_reopening(window, cx);
                    cx.notify();
                }
            },
        );
        let window_subs = vec![
            cx.observe_window_activation(window, |this, window, cx| {
                let active = window.is_window_active();
                if active && let Some(reg) = HostRegistry::try_global(cx) {
                    reg.read(cx).probe_wake_all();
                }
                for mounted in this.shells.values() {
                    mounted
                        .shell
                        .clone()
                        .update(cx, |s, cx| s.set_window_active(active, window, cx));
                }
            }),
            cx.observe_window_visibility(window, |this, _, window, cx| {
                let visible = crate::dev_control::shown(window);
                for mounted in this.shells.values() {
                    mounted
                        .shell
                        .clone()
                        .update(cx, |s, cx| s.set_window_visible(visible, cx));
                }
            }),
        ];
        let launch_sub =
            crate::remote_launch::RemoteLaunchCoordinator::try_global(cx).map(|coord| {
                cx.subscribe_in(
                    &coord,
                    window,
                    |this, _, event: &crate::remote_launch::LaunchEvent, window, cx| match event {
                        crate::remote_launch::LaunchEvent::Updated(_) => cx.notify(),
                        crate::remote_launch::LaunchEvent::Settled {
                            server_id,
                            request_id,
                            session,
                            worktree,
                            origin_host,
                            origin_session,
                            ..
                        } => {
                            let target_host = HostId::Remote(server_id.clone());
                            crate::transfer::TransferOriginStore::update_if_present(cx, |store| {
                                store.settle_launch(*request_id, &target_host, worktree);
                            });
                            let stay_put = match (origin_host, origin_session) {
                                (Some(oh), Some(os)) => {
                                    let still_here = this.active_host == *oh
                                        && this.shells.get(oh).is_some_and(|m| {
                                            m.shell.read(cx).chat_in_view() == Some(*os)
                                        });
                                    !still_here
                                }
                                // Cold-start recovered launch with no active draft in view:
                                // never steal focus from what the user is working on.
                                _ => true,
                            };
                            if !stay_put {
                                let target_host = HostId::Remote(server_id.clone());
                                this.collapsed_hosts.remove(&target_host);
                                this.open_selection(
                                    Hosted::new(target_host, Selection::Agent(*session)),
                                    window,
                                    cx,
                                );
                            }
                            // The new session stands for the launch from here.
                            if let (Some(host), Some(source)) = (origin_host, origin_session)
                                && let Some(handle) = crate::hosts::HostRegistry::try_global(cx)
                                    .and_then(|r| r.read(cx).entry(host).map(|e| e.handle()))
                            {
                                handle
                                    .actions()
                                    .update(cx, |a, cx| a.launched_remotely(*source, cx));
                            }
                            if let Some(coord) =
                                crate::remote_launch::RemoteLaunchCoordinator::try_global(cx)
                            {
                                coord.update(cx, |c, cx| c.dismiss(*request_id, cx));
                            }
                            cx.notify();
                        }
                    },
                )
            });
        let mut root = Self {
            shells,
            active_host,
            settings_return_host: None,
            collapsed_hosts,
            multi_sidebar: None,
            pending_scroll_to_host: None,
            while_away: std::collections::BTreeMap::new(),
            recovery: crate::reconnect::RecoveryTracker::default(),
            recovery_rev: 0,
            traversal: None,
            peers,
            reopening: None,
            paths,
            _registry_sub: registry_sub,
            _launch_sub: launch_sub,
            _window_subs: window_subs,
        };
        root.begin_reopening(window, cx);
        root
    }

    fn handle_window_event(
        &mut self,
        event: &WindowEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            WindowEvent::StepLine { forward } => self.step_line_across_hosts(*forward, window, cx),
            WindowEvent::NextAttention(rank) => self.next_attention_across_hosts(*rank, window, cx),
            WindowEvent::SelectNumberedLine(number) => {
                self.select_numbered_line_across_hosts(*number, window, cx)
            }
            WindowEvent::ActOnPast(act) => self.act_on_past(act.clone(), window, cx),
            WindowEvent::OpenRemoteProject(server_id) => {
                let host = HostId::Remote(server_id.clone());
                self.collapsed_hosts.remove(&host);
                self.activate_host(host.clone(), window, cx);
                self.request_scroll_to_host(host.clone(), cx);
                if let Some(shell) = self.shell_for(&host).cloned() {
                    shell.update(cx, |s, cx| s.open_project(window, cx));
                }
                cx.notify();
            }
            WindowEvent::SwitchPicker {
                from,
                to,
                query,
                opens,
            } => {
                self.switch_host(to.clone(), window, cx);
                let shell = self.active_shell().clone();
                shell.update(cx, |s, cx| {
                    s.carry_on_picker(from.clone(), query, *opens, window, cx)
                });
                cx.notify();
            }
            WindowEvent::PickerEnded { back_to } => {
                match back_to {
                    Some(host) => {
                        self.activate_host(host.clone(), window, cx);
                    }
                    None => {
                        let host = self.active_host.clone();
                        self.note_arrival(window, cx);
                        self.collapsed_hosts.remove(&host);
                        self.request_scroll_to_host(host, cx);
                    }
                }
                cx.notify();
            }
            WindowEvent::OpenRemoteWorktree(server_id, worktree) => {
                let host = HostId::Remote(server_id.clone());
                self.collapsed_hosts.remove(&host);
                self.switch_host(host.clone(), window, cx);
                self.request_scroll_to_host(host.clone(), cx);
                if let Some(shell) = self.shell_for(&host).cloned() {
                    let worktree = worktree.clone();
                    shell.update(cx, |s, cx| s.open_in(worktree, Opens::Project, cx));
                }
                cx.notify();
            }
            WindowEvent::ListRemoteWorktree(server_id, worktree) => {
                let host = HostId::Remote(server_id.clone());
                if let Some(shell) = self.shell_for(&host).cloned() {
                    let worktree = worktree.clone();
                    shell.update(cx, |s, cx| s.open_in(worktree, Opens::Project, cx));
                }
            }
            WindowEvent::CopyFromLocal(server_id) => {
                if let Some(shell) = self.shell_for(&self.active_host).cloned() {
                    let server_id = server_id.clone();
                    shell.update(cx, |s, cx| {
                        s.pending_sheet = Some(PendingSheet::CopyFromLocal {
                            server_id,
                            continuation: None,
                        });
                        cx.notify();
                    });
                }
            }
            WindowEvent::DisconnectServer(server_id) => {
                if let Some(reg) = HostRegistry::try_global(cx) {
                    match reg.update(cx, |r, cx| r.disconnect_remote(server_id, cx)) {
                        Ok(()) => self.recovery.cancel(server_id),
                        Err(err) => {
                            let active = self.active_shell().clone();
                            active.update(cx, |s, cx| {
                                s.notice = Some(Notice::Failed(err));
                                cx.notify();
                            });
                        }
                    }
                }
                cx.notify();
            }
            WindowEvent::ReconnectServer(server_id) => {
                if let Some(reg) = HostRegistry::try_global(cx)
                    && let Err(err) = reg.update(cx, |r, cx| r.reconnect_remote(server_id, cx))
                {
                    let active = self.active_shell().clone();
                    active.update(cx, |s, cx| {
                        s.notice = Some(Notice::Failed(err));
                        cx.notify();
                    });
                }
                cx.notify();
            }
            WindowEvent::GoToVisit { host, forward } => {
                self.collapsed_hosts.remove(host);
                self.switch_host(host.clone(), window, cx);
                self.request_scroll_to_host(host.clone(), cx);
                let shell = self.active_shell().clone();
                shell.update(cx, |s, cx| s.arrive_at_visit(*forward, cx));
                cx.notify();
            }
            WindowEvent::ActOn(target) => {
                let Hosted { host, value } = target.clone();
                self.handle_hosted_sidebar_event(host, *value, window, cx);
            }
            WindowEvent::OpenOn(target) => {
                self.collapsed_hosts.remove(&target.host);
                self.activate_host(target.host.clone(), window, cx);
                if let Some(shell) = self.shell_for(&target.host).cloned() {
                    shell.update(cx, |s, cx| {
                        s.show(target.value, cx);
                        s.focus_selected = true;
                    });
                }
                cx.notify();
            }
            WindowEvent::OpenLocalWorktree(worktree) => {
                self.activate_host(HostId::Local, window, cx);
                if let Some(local) = self.shell_for(&HostId::Local).cloned() {
                    local.update(cx, |s, cx| {
                        s.select_worktree(worktree.clone(), cx);
                    });
                }
                cx.notify();
            }
            WindowEvent::EditProgram(path) => {
                let _ = self.activate_host(HostId::Local, window, cx);
                let shell = self.shell().clone();
                shell.update(cx, |s, cx| s.edit_program(path.clone(), cx));
            }
            WindowEvent::FixStatusItem(failure) => {
                let _ = self.activate_host(HostId::Local, window, cx);
                let shell = self.shell().clone();
                shell.update(cx, |s, cx| s.ask_to_fix(failure, cx));
            }
            WindowEvent::StepSize { terminal, larger } => {
                let said = self
                    .shell()
                    .clone()
                    .update(cx, |s, cx| s.step_size_of(*terminal, *larger, cx));
                if let Some(said) = said {
                    self.active_shell().update(cx, |s, cx| s.hint(said, cx));
                }
            }
            WindowEvent::OpenSettings(req) => {
                self.open_settings_on_local(req.clone(), window, cx);
            }
            WindowEvent::SettingsClosed => {
                if self.active_host.is_local()
                    && let Some(host) = self.settings_return_host.take()
                    && self.shells.contains_key(&host)
                {
                    self.switch_host(host, window, cx);
                }
            }
            WindowEvent::ClearSettingsReturn => {
                self.settings_return_host = None;
            }
            WindowEvent::RefreshStatus => {
                cx.notify();
            }
            WindowEvent::Offer { text, undo } => {
                self.active_shell()
                    .clone()
                    .update(cx, |s, cx| s.toast(text.clone(), Some(undo.clone()), cx));
            }
            WindowEvent::Say { text, failed } => {
                self.active_shell()
                    .clone()
                    .update(cx, |s, cx| match failed {
                        true => {
                            s.notice = Some(Notice::Failed(text.clone()));
                            cx.notify();
                        }
                        false => s.toast(text.clone(), None, cx),
                    });
            }
        }
    }

    fn request_scroll_to_host(&mut self, host: HostId, cx: &mut Context<Self>) {
        if let Some((ms, _)) = &self.multi_sidebar {
            ms.update(cx, |ms, cx| ms.scroll_to_host(host, cx));
        } else {
            self.pending_scroll_to_host = Some(host);
        }
    }

    pub(crate) fn open_settings_on_local(
        &mut self,
        req: SettingsRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Nor back to a server the window only waits for.
        let returns = !self.active_host.is_local() && self.reopening.is_none();
        let prev = returns.then(|| self.active_host.clone());
        self.switch_host(HostId::Local, window, cx);
        self.settings_return_host = prev;
        let local = self.shell().clone();
        local.update(cx, |s, cx| match req {
            SettingsRequest::General => s.open_settings(window, cx),
            SettingsRequest::Section(section) => s.open_settings_at(section, window, cx),
            SettingsRequest::AddProjectRoot => s.add_project_root(window, cx),
            SettingsRequest::Server(server_id) => s.open_server_settings(server_id, window, cx),
            SettingsRequest::AddServer => s.add_server(window, cx),
        });
        cx.notify();
    }

    fn act_on_past(
        &mut self,
        act: Hosted<crate::history::HistoryAct>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Hosted { host, value: act } = act;
        if !self.shells.contains_key(&host) {
            return;
        }
        self.collapsed_hosts.remove(&host);
        self.switch_host(host.clone(), window, cx);
        if let Some(shell) = self.shell_for(&host).cloned() {
            shell.update(cx, |s, cx| s.act_on_own(act, window, cx));
        }
    }

    pub(crate) fn all_shells(&self) -> Vec<Entity<Shell>> {
        self.shells.values().map(|m| m.shell.clone()).collect()
    }

    pub(crate) fn is_host_collapsed(&self, host: &HostId) -> bool {
        self.collapsed_hosts.contains(host)
    }

    pub(crate) fn collapsed_hosts(&self) -> &std::collections::BTreeSet<HostId> {
        &self.collapsed_hosts
    }

    pub(crate) fn while_away_for(
        &self,
        id: &crate::hosts::ServerId,
    ) -> Option<&crate::sidebar::hosts::WhileAwaySummary> {
        self.while_away.get(id)
    }

    /// Takes what was answered or read since out of While away.
    fn settle_while_away(&mut self, host: &HostId, cx: &mut Context<Self>) {
        let (Some(id), Some(mounted)) = (host.remote_id(), self.shells.get(host)) else {
            return;
        };
        let Some(summary) = self.while_away.get_mut(id) else {
            return;
        };
        if !crate::reconnect::settle(summary, &mounted.shell.read(cx).all) {
            return;
        }
        if summary.links.is_empty() && !summary.partial_history {
            self.while_away.remove(id);
        }
        cx.notify();
    }

    /// Starts (or restarts) reconnect catch-up for `server_id` without
    /// stealing focus, replaying desktop notifications, or marking chats read.
    fn begin_recovery(
        &mut self,
        server_id: crate::hosts::ServerId,
        connection: u64,
        cx: &mut Context<Self>,
    ) {
        let host_id = HostId::Remote(server_id.clone());
        let Some(registry) = HostRegistry::try_global(cx) else {
            return;
        };
        let (handle, cursor, explicit) = {
            let reg = registry.read(cx);
            let Some(entry) = reg.entry(&host_id) else {
                return;
            };
            let explicit = entry.record().is_some_and(|r| r.explicitly_disconnected);
            let cursor = entry.record().map_or(0, |r| r.last_activity_seq);
            (entry.handle(), cursor, explicit)
        };
        if explicit || handle.is_revoked() {
            return;
        }
        let (generation, after_seq) = self.recovery.begin(server_id.clone(), connection, cursor);
        self.recovery_rev = self.recovery_rev.wrapping_add(1);
        self.fetch_recovery_page(server_id, handle, connection, generation, after_seq, cx);
    }

    fn fetch_recovery_page(
        &self,
        server_id: crate::hosts::ServerId,
        handle: HostHandle,
        connection: u64,
        generation: u64,
        after_seq: u64,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let req = chasm_protocol::FetchReq::ActivitySince {
            after_seq,
            limit: crate::reconnect::ACTIVITY_PAGE_LIMIT,
        };
        let hub = handle.hub().clone();
        hub.update(cx, |hub, _| {
            hub.fetch_then(req, this, move |root, _, body, cx| {
                root.on_recovery_page(server_id, handle, connection, generation, body, cx);
            });
        });
    }

    fn on_recovery_page(
        &mut self,
        server_id: crate::hosts::ServerId,
        handle: HostHandle,
        connection: u64,
        generation: u64,
        body: Result<chasm_protocol::FetchBody, chasm_protocol::FetchError>,
        cx: &mut Context<Self>,
    ) {
        if handle.is_revoked() || !self.recovery.is_current(&server_id, connection, generation) {
            return;
        }
        let host_id = HostId::Remote(server_id.clone());
        let explicit = HostRegistry::try_global(cx).is_some_and(|reg| {
            reg.read(cx)
                .entry(&host_id)
                .and_then(|e| e.record())
                .is_some_and(|r| r.explicitly_disconnected)
        });
        if explicit {
            self.recovery.cancel(&server_id);
            self.recovery_rev = self.recovery_rev.wrapping_add(1);
            return;
        }
        let (rows, seq, truncated) = match body {
            Ok(chasm_protocol::FetchBody::ActivitySince {
                rows,
                seq,
                truncated,
            }) => (rows, seq, truncated),
            _ => {
                // Still summarize current fresh attention requests even if the
                // daemon doesn't return ActivitySince history.
                self.finalize_recovery(server_id, generation, cx);
                return;
            }
        };
        let (next_cursor, more) = {
            let Some(pending) = self
                .recovery
                .pending_mut(&server_id, connection, generation)
            else {
                return;
            };
            pending.absorb_page(&rows, seq, truncated, crate::reconnect::ACTIVITY_PAGE_LIMIT)
        };
        if more {
            self.fetch_recovery_page(server_id, handle, connection, generation, next_cursor, cx);
        } else {
            self.finalize_recovery(server_id, generation, cx);
        }
    }

    fn finalize_recovery(
        &mut self,
        server_id: crate::hosts::ServerId,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.recovery.finish(&server_id, generation) else {
            return;
        };
        self.recovery_rev = self.recovery_rev.wrapping_add(1);
        let host_id = HostId::Remote(server_id.clone());
        let Some(shell_entity) = self.shell_for(&host_id) else {
            return;
        };
        let model = shell_entity.read(cx).model.clone();
        let away = shell_entity.update(cx, |shell, cx| shell.sum_up_away(cx));
        let existing = self.while_away.get(&server_id);
        // Per-cause deadlines aren't carried on the wire yet; omit them rather
        // than attributing one request's expiry to another on the same session.
        let summary = crate::reconnect::build_while_away_summary(
            server_id.clone(),
            &model,
            existing,
            &pending.rows,
            away.as_ref(),
            pending.truncated,
            &std::collections::BTreeMap::new(),
            sidebar::now_ms(),
        );
        // Commit the activity cursor only after the summary is finalized so an
        // interrupted multi-page fetch never silently drops earlier pages.
        if let Some(reg) = HostRegistry::try_global(cx)
            && let Err(err) = reg.update(cx, |r, _| {
                r.set_activity_cursor_quiet(&server_id, pending.cursor)
            })
        {
            let active = self.active_shell().clone();
            active.update(cx, |s, cx| {
                s.notice = Some(Notice::Failed(err));
                cx.notify();
            });
        }
        match summary {
            Some(s) => {
                self.while_away.insert(server_id, s);
            }
            None => {
                self.while_away.remove(&server_id);
            }
        }
        cx.notify();
    }

    pub(crate) fn handle_host_action(
        &mut self,
        action: crate::sidebar::hosts::HostAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::sidebar::hosts::HostAction;
        match action {
            HostAction::ToggleCollapse(host) => {
                if !self.collapsed_hosts.remove(&host) {
                    self.collapsed_hosts.insert(host);
                }
                cx.notify();
            }
            HostAction::OpenProject(host) => {
                self.collapsed_hosts.remove(&host);
                self.activate_host(host.clone(), window, cx);
                if let Some(shell) = self.shell_for(&host).cloned() {
                    shell.update(cx, |s, cx| s.open_project(window, cx));
                }
            }
            HostAction::Reconnect(server_id) => {
                if let Some(reg) = HostRegistry::try_global(cx)
                    && let Err(err) = reg.update(cx, |r, cx| r.reconnect_remote(&server_id, cx))
                {
                    let active = self.active_shell().clone();
                    active.update(cx, |s, cx| {
                        s.notice = Some(Notice::Failed(err));
                        cx.notify();
                    });
                }
                cx.notify();
            }
            HostAction::Settings(server_id) => {
                self.open_settings_on_local(SettingsRequest::Server(server_id), window, cx);
            }
            HostAction::ServerMenu(server_id, at) => {
                let active = self.active_shell().clone();
                active.update(cx, |s, cx| {
                    s.open_menu_at(menu::MenuTarget::RemoteHost(server_id), at, cx);
                });
            }
            HostAction::OpenWhileAwayTarget { host, target } => {
                self.collapsed_hosts.remove(&host);
                self.open_selection(Hosted::new(host, target), window, cx);
            }
            HostAction::ReconnectAndCheckLaunch {
                server_id,
                request_id,
            } => {
                if let Some(coord) = crate::remote_launch::RemoteLaunchCoordinator::try_global(cx) {
                    coord.update(cx, |c, cx| {
                        c.reconnect_and_check(&server_id, request_id, cx);
                    });
                }
                cx.notify();
            }
            HostAction::CancelLaunch {
                server_id,
                request_id,
            } => {
                if let Some(coord) = crate::remote_launch::RemoteLaunchCoordinator::try_global(cx) {
                    coord.update(cx, |c, cx| {
                        c.cancel(&server_id, request_id, cx);
                    });
                }
                cx.notify();
            }
            HostAction::DismissLaunch(request_id) => {
                if let Some(coord) = crate::remote_launch::RemoteLaunchCoordinator::try_global(cx) {
                    coord.update(cx, |c, cx| {
                        c.dismiss(request_id, cx);
                    });
                }
                cx.notify();
            }
            HostAction::DismissWhileAway(server_id) => {
                self.while_away.remove(&server_id);
                cx.notify();
            }
        }
    }

    pub(crate) fn handle_hosted_sidebar_event(
        &mut self,
        host: HostId,
        event: SidebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Rows of the last run are only drawn.
        if !event.works_at_rest()
            && (self.shell_for(&host)).is_some_and(|s| s.read(cx).launch_holds())
        {
            return;
        }
        // The chat a port's page opens beside, which shows then.
        let beside = match &event {
            SidebarEvent::OpenPort {
                port,
                line,
                outside: false,
            } => (self.shell_for(&host)).and_then(|s| s.read(cx).port_browser(port, *line, cx)),
            _ => None,
        };
        if host != self.active_host {
            // Mentions stay strictly scoped within the active host.
            if matches!(
                event,
                SidebarEvent::Mention(_) | SidebarEvent::MentionWorktree(_)
            ) {
                let active = self.active_shell().clone();
                active.update(cx, |s, cx| {
                    s.hint("Mentions stay within one host", cx);
                });
                return;
            }
            let switches = matches!(
                event,
                SidebarEvent::Select(_)
                    | SidebarEvent::Choose(_, _)
                    | SidebarEvent::ChooseWorktree(_, _)
                    | SidebarEvent::SelectWorktree(_)
                    | SidebarEvent::SelectProject(_)
                    | SidebarEvent::OpenProject
                    | SidebarEvent::OpenChanges(_, _)
                    // Its banner may ask something.
                    | SidebarEvent::UpdateMain(_)
                    | SidebarEvent::OpenReview(_)
                    | SidebarEvent::OpenMerge(..)
                    | SidebarEvent::OpenGithub(_, _)
                    | SidebarEvent::OpenSubagent(_)
                    | SidebarEvent::OpenMenu(_, _)
                    | SidebarEvent::Automation(_, _)
                    | SidebarEvent::NewAgentIn(_)
                    | SidebarEvent::NewShell(_)
                    | SidebarEvent::ShowWorktreeOp(_)
            );
            if switches || beside.is_some() {
                // Automations have a section of their own above the hosts.
                if !matches!(
                    event,
                    SidebarEvent::Select(Selection::Automation { .. })
                        | SidebarEvent::Automation(..)
                        | SidebarEvent::OpenMenu(MenuTarget::Automation(_), _)
                ) {
                    self.collapsed_hosts.remove(&host);
                }
                for (other_host, other_mounted) in &self.shells {
                    if other_host != &host {
                        other_mounted.shell.update(cx, |s, _| {
                            s.chosen.clear();
                            s.chosen_worktrees.clear();
                        });
                    }
                }
                self.activate_host(host.clone(), window, cx);
            }
        }
        if let SidebarEvent::Select(selection) = &event {
            if selection.terminal().is_none() {
                self.traversal = None;
            }
            if let Some(shell) = self.shell_for(&host).cloned() {
                shell.update(cx, |s, cx| {
                    if let Some(id) = s.session_of(*selection) {
                        s.allow_mark_seen_for(id, cx);
                    }
                });
            }
        }
        if let Some((session, _)) = beside {
            self.traversal = None;
            if let Some(shell) = self.shell_for(&host).cloned() {
                shell.update(cx, |s, cx| s.allow_mark_seen_for(session, cx));
            }
        }
        if matches!(event, SidebarEvent::Settings) {
            self.open_settings_on_local(SettingsRequest::General, window, cx);
            return;
        }
        let Some(shell) = self.shell_for(&host).cloned() else {
            return;
        };
        shell.update(cx, |this, cx| match event {
            SidebarEvent::OpenProject => this.open_project(window, cx),
            SidebarEvent::SelectProject(project) => this.project_clicked(project, cx),
            SidebarEvent::Search => this.run(crate::prefix::Cmd::Search, window, cx),
            SidebarEvent::History => this.open_history(window, cx),
            SidebarEvent::OpenChanges(worktree, scope) => {
                this.open_changes_at(worktree, scope, window, cx)
            }
            SidebarEvent::OpenReview(worktree) => this.open_review(worktree, window, cx),
            SidebarEvent::OpenMerge(worktree, commit, count) => {
                this.open_merge(worktree, *commit, count, window, cx)
            }
            SidebarEvent::ToggleProfileSwitcher => this.toggle_switcher(window, cx),
            SidebarEvent::HideSidebar => this.set_sidebar_hidden(true, window, cx),
            SidebarEvent::Mention(session) => {
                this.insert_mention(chasm_model::session_mention(session), window, cx)
            }
            SidebarEvent::MentionWorktree(worktree) => {
                if let Some((project, group)) = this.model.worktree(&worktree) {
                    let mention = chasm_model::WorktreeMention {
                        project: project.name.clone(),
                        branch: (!group.detached).then(|| group.label.clone()),
                        path: worktree.path,
                    };
                    this.insert_mention(mention.text(), window, cx);
                }
            }
            SidebarEvent::OpenPort {
                port,
                line,
                outside,
            } => this.open_port(&port, line, outside, window, cx),
            event => this.sidebar_event(event, cx),
        });
    }

    pub(crate) fn handle_sidebar_global_event(
        &mut self,
        event: SidebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SidebarEvent::NextAttention(rank) => {
                self.next_attention_across_hosts(Some(rank), window, cx);
            }
            other => self.handle_hosted_sidebar_event(self.active_host.clone(), other, window, cx),
        }
    }

    pub(crate) fn select_numbered_line_across_hosts(
        &mut self,
        number: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = usize::from(number);
        if target == 0 || target > crate::sidebar::focus::SHORTCUTS {
            return;
        }
        let host_ids = HostRegistry::try_global(cx)
            .map(|r| r.read(cx).host_ids())
            .unwrap_or_else(|| vec![HostId::Local]);
        let per_host: Vec<(HostId, bool, Vec<Selection>)> = host_ids
            .into_iter()
            .filter_map(|id| {
                let shell = self.shell_for(&id)?;
                let collapsed = self.collapsed_hosts.contains(&id);
                let shown = shell
                    .read(cx)
                    .focus_model(cx)
                    .shown()
                    .map(|l| l.selection())
                    .collect();
                Some((id, collapsed, shown))
            })
            .collect();
        if let Some(hosted) = multi_sidebar::numbered_visible_line(&per_host, target) {
            self.traversal = None;
            let host = hosted.host.clone();
            let sel = hosted.value;
            self.handle_hosted_sidebar_event(host.clone(), SidebarEvent::Select(sel), window, cx);
            if let Some(shell) = self.shell_for(&host).cloned() {
                shell.update(cx, |s, cx| s.reveal_line(sel, cx));
            }
        }
    }

    pub(crate) fn step_line_across_hosts(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_ids = HostRegistry::try_global(cx)
            .map(|r| r.read(cx).host_ids())
            .unwrap_or_else(|| vec![HostId::Local]);
        // The stops of the machines above, and where among them all the
        // line of a session snoozed in view was.
        let (mut before, mut gap) = (0, None);
        let per_host: Vec<(HostId, bool, Vec<Selection>)> = host_ids
            .into_iter()
            .filter_map(|id| {
                let shell = self.shell_for(&id)?;
                let collapsed = self.collapsed_hosts.contains(&id);
                let shell = shell.read(cx);
                let focus = shell.focus_model(cx);
                let stops: Vec<_> = focus.stops().map(|l| l.selection()).collect();
                if id == self.active_host && !collapsed {
                    gap = shell.line_gap(&focus).map(|gap| before + gap);
                }
                if !collapsed {
                    before += stops.len();
                }
                Some((id, collapsed, stops))
            })
            .collect();
        let flat = multi_sidebar::flatten_visible_stops(&per_host);
        if flat.is_empty() {
            return;
        }
        let current_sel = self
            .active_shell()
            .read(cx)
            .selected()
            .map(|s| Hosted::new(self.active_host.clone(), s));
        let at = current_sel
            .as_ref()
            .and_then(|cur| flat.iter().position(|stop| stop == cur));
        let n = flat.len();
        let passed = (gap.zip(current_sel.as_ref()))
            .and_then(|(gap, own)| left_line::step(&flat, gap, own, forward));
        let next = passed.unwrap_or_else(|| match at {
            Some(i) if forward => flat[(i + 1) % n].clone(),
            Some(i) => flat[(i + n - 1) % n].clone(),
            None if forward => flat[0].clone(),
            None => flat[n - 1].clone(),
        });
        self.traversal = None;
        self.open_selection(next, window, cx);
    }

    pub(crate) fn next_attention_across_hosts(
        &mut self,
        rank: Option<chasm_protocol::AttentionRank>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_ids = HostRegistry::try_global(cx)
            .map(|r| r.read(cx).host_ids())
            .unwrap_or_else(|| vec![HostId::Local]);
        let mut candidates: Vec<(traversal::Key, HostId)> = Vec::new();
        for host_id in host_ids {
            let Some(shell) = self.shell_for(&host_id) else {
                continue;
            };
            let s = shell.read(cx);
            let keys = s.attention_keys();
            candidates.extend(
                keys.filter(|key| rank.is_none_or(|r| key.rank() == r))
                    .map(|key| (key, host_id.clone())),
            );
        }
        candidates.sort();
        if candidates.is_empty() {
            self.traversal = None;
            let active = self.active_shell().clone();
            active.update(cx, |s, cx| {
                s.hint(commands::NOTHING_NEEDS_YOU, cx);
            });
            return;
        }
        let current = self.traversal.as_ref();
        let in_view = self.active_shell().read(cx).visited();
        let active_host = self.active_host.clone();
        let next_ix = match current {
            Some((cur_key, cur_host)) => candidates
                .iter()
                .position(|(k, h)| (k, h) > (cur_key, cur_host))
                .unwrap_or(0),
            None => {
                let at = candidates
                    .iter()
                    .position(|(k, h)| h == &active_host && Some(k.opens()) == in_view);
                match at {
                    Some(i) => (i + 1) % candidates.len(),
                    None => 0,
                }
            }
        };
        let (key, target_host) = candidates[next_ix].clone();
        self.traversal = Some((key, target_host.clone()));
        self.collapsed_hosts.remove(&target_host);
        self.open_selection(Hosted::new(target_host, key.opens()), window, cx);
    }

    /// Returns the local host's shell.
    pub fn shell(&self) -> &Entity<Shell> {
        &self
            .shells
            .get(&HostId::Local)
            .expect("local host shell always exists")
            .shell
    }

    /// Returns the shell bound to `host`, if attached.
    pub fn shell_for(&self, host: &HostId) -> Option<&Entity<Shell>> {
        self.shells.get(host).map(|m| &m.shell)
    }

    /// Every mounted host shell (local and remote).
    pub(crate) fn shells(&self) -> impl Iterator<Item = &Entity<Shell>> {
        self.shells.values().map(|m| &m.shell)
    }

    /// Switches to `target.host` and shows `target.value` on that host's shell.
    /// When opening an agent chat explicitly, clears remote reconnect read-ack
    /// suppression for that chat so intentional navigation marks it seen.
    pub fn open_selection(
        &mut self,
        target: Hosted<Selection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.shells.contains_key(&target.host) {
            return false;
        }
        self.activate_host(target.host.clone(), window, cx);
        if let Some(shell) = self.shell_for(&target.host).cloned() {
            shell.update(cx, |s, cx| {
                s.show(target.value, cx);
                if let Some(id) = s.session_of(target.value) {
                    s.allow_mark_seen_for(id, cx);
                }
            });
            true
        } else {
            false
        }
    }

    /// Returns the currently displayed host.
    pub fn active_host(&self) -> &HostId {
        &self.active_host
    }

    /// Returns the shell currently displayed in the main window.
    pub fn active_shell(&self) -> &Entity<Shell> {
        self.shells
            .get(&self.active_host)
            .map(|m| &m.shell)
            .unwrap_or_else(|| self.shell())
    }

    /// Switches the displayed host without tearing down other hosts' shells,
    /// drafts, or in-flight actions. Syncs `Showing` and `JobsWatch` on both
    /// hosts immediately.
    pub fn activate_host(
        &mut self,
        host: HostId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let switched = self.switch_host(host, window, cx);
        if switched {
            // The user goes here now, wherever Back was on its way to.
            self.active_shell().read(cx).cancel_navigation();
            self.note_arrival(window, cx);
        }
        switched
    }

    /// Has Back lead away from what the machine now in view shows, unless
    /// what brought the user to it opens something else there.
    fn note_arrival(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.defer_in(window, |this, _, cx| {
            this.active_shell()
                .clone()
                .update(cx, |shell, _| shell.note_arrival());
        });
    }

    /// [`Self::activate_host`] on the way to something there: what the
    /// machine shows meanwhile is no place the user went to.
    fn switch_host(&mut self, host: HostId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.active_host == host || !self.shells.contains_key(&host) {
            return false;
        }
        self.settings_return_host = None;
        self.reopening = None;
        let prev = std::mem::replace(&mut self.active_host, host.clone());
        if let Some(old_shell) = self.shell_for(&prev).cloned() {
            old_shell.update(cx, |s, cx| s.set_active_host(false, window, cx));
        }
        if let Some(new_shell) = self.shell_for(&host).cloned() {
            new_shell.update(cx, |s, cx| s.set_active_host(true, window, cx));
            if let Some(old_shell) = self.shell_for(&prev).cloned() {
                let offers = old_shell.update(cx, |old, _| old.give_undo());
                new_shell.update(cx, |new, cx| new.take_undo(offers, cx));
            }
        }
        cx.notify();
        true
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Before anything lays out: the tokens, in rems, follow it.
        window.set_rem_size(chasm_ui::theme::rem(cx));
        chasm_ui::float::begin_frame(window);
        let multi_host = self.shells.len() > 1;
        // Read-only pre-pass across sibling shells before mutably borrowing
        // `active_shell`, avoiding any re-entrant GPUI entity borrows.
        let local_status_override = multi_host.then(|| {
            let local_shell = self.shell().read(cx);
            let local_hub = local_shell.hub.read(cx);
            let local_daemon = local_hub.daemon();
            let local_conn = match (
                status_bar::Conn::of(local_hub.state()),
                local_shell
                    .loaded
                    .then_some(local_shell.model.daemon.as_ref())
                    .flatten(),
            ) {
                (
                    status_bar::Conn::Connected | status_bar::Conn::Recovering { .. },
                    Some(DaemonPhase::Failed { .. }),
                ) => status_bar::Conn::Failed,
                (conn, _) => conn,
            };
            LocalStatusOverride {
                conn: local_conn,
                channel: status_bar::channel_label(local_hub.channel()),
                launching: local_shell.unloaded(),
                plugin_problem: local_daemon
                    .and_then(|d| d.plugin_problem.as_deref().map(str::to_owned)),
                disk_full: local_daemon.is_some_and(|d| d.disk_full),
                layout: local_shell.bar_layout.clone(),
            }
        });
        let sidebar_override = if multi_host {
            let root_entity = cx.entity();
            let (ms, spinners) = match &self.multi_sidebar {
                Some(pair) => pair.clone(),
                None => {
                    let ms = cx.new(|cx| multi_sidebar::MultiSidebar::new(&root_entity, cx));
                    let scope = ms.read(cx).scope();
                    let spinners = cx.new(|_| Spinners::new(vec![scope]));
                    self.multi_sidebar = Some((ms.clone(), spinners.clone()));
                    (ms, spinners)
                }
            };
            if let Some(host) = self.pending_scroll_to_host.take() {
                ms.update(cx, |ms, cx| ms.scroll_to_host(host, cx));
            }
            let stamp = multi_sidebar::build_stamp(self, cx);
            let width = stamp.width;
            let scope = ms.read(cx).scope();
            let el = if ms.update(cx, |ms, cx| ms.changed(stamp, cx)) {
                ms.into_any_element()
            } else {
                ms.cached(SidebarView::style(width)).into_any_element()
            };
            Some((el, spinners, scope))
        } else {
            self.multi_sidebar = None;
            None
        };
        // The launch of this machine's rows goes on behind a server's view.
        if !self.active_host.is_local() {
            let local = self.shell().clone();
            local.update(cx, |shell, cx| shell.advance_launch(window, cx));
        }
        let active = self.active_shell().clone();
        let content = active.update(cx, |shell, cx| {
            shell.frame(window, sidebar_override, local_status_override, cx)
        });
        self.keep_place(cx);
        let content = self.watch_clicks(content.into_any_element(), cx);
        titlebar::frame(content, window)
    }
}

/// What the pane shows that can change without the shell being notified
/// for the frame drawing it: changes made while drawing, as reconciling
/// the shell or moving focus, take effect for the next frame only. The
/// pane draws from its cache only while this is as it was last rendered.
#[derive(PartialEq)]
struct PaneStamp {
    launch: u64,
    color_revision: u64,
    slots: Vec<(PaneId, Option<(EntityId, chat::Mode)>)>,
    loose_chat: Option<(EntityId, chat::Mode)>,
    focused: Option<FocusHandle>,
    terminals: Vec<(TerminalId, RunSeq)>,
    marks: Vec<(TerminalId, Mark)>,
    preview: bool,
    popup: Option<Option<(TerminalId, RunSeq)>>,
    notice: Option<Notice>,
    history: Option<EntityId>,
    settings: Option<EntityId>,
    diagnostics: Option<EntityId>,
    usage: Option<EntityId>,
    archive: Option<EntityId>,
    changes: Option<EntityId>,
    renaming: Option<EntityId>,
    /// The window's controls the main area's top row holds, while the
    /// sidebar is hidden.
    lead: Option<titlebar::Controls>,
    /// The past sessions a worktree without tabs lists.
    recent: Option<projects::RecentStamp>,
    /// What the page with nothing open lists, and its highlighted row.
    start_page: (u64, usize),
    /// Whether the first-run tutorial link shows on the empty states.
    new_here: bool,
    /// Whose log a worktree without tabs shows, and whether it is read.
    worktree_log: Option<(WorktreeRef, bool)>,
}

impl PaneStamp {
    /// Whether the chats take input as they did in `other`, and the keys
    /// are where they were.
    fn views_alike(&self, other: &Self) -> bool {
        self.slots == other.slots
            && self.loose_chat == other.loose_chat
            && self.focused == other.focused
    }
}

impl Shell {
    fn pane_stamp(&self, window: &Window, cx: &App) -> PaneStamp {
        let chat = |chat: &Entity<ChatView>| (chat.entity_id(), chat.read(cx).mode());
        let mut slots: Vec<_> = (self.slots.iter())
            .map(|(&pane, slot)| (pane, slot.chat.as_ref().map(chat)))
            .collect();
        slots.sort_unstable_by_key(|&(pane, _)| pane);
        let mut terminals: Vec<_> = (self.terminals.iter())
            .map(|(&id, mounted)| (id, mounted.run))
            .collect();
        terminals.sort_unstable();
        PaneStamp {
            launch: self.launch_frame(),
            color_revision: chasm_ui::theme::color_revision(cx),
            slots,
            loose_chat: self.loose_chat.as_ref().map(chat),
            focused: window.focused(cx),
            terminals,
            marks: self.marks(),
            preview: self.preview.is_some(),
            popup: self.popup.as_ref().map(|p| p.shown),
            notice: self.notice.clone(),
            history: self.history.as_ref().map(|h| h.view.entity_id()),
            settings: self.settings.as_ref().map(|s| s.view.entity_id()),
            diagnostics: self.diagnostics.as_ref().map(|s| s.view.entity_id()),
            usage: self.usage.as_ref().map(|s| s.view.entity_id()),
            archive: self.archive.as_ref().map(|a| a.chat.entity_id()),
            recent: self.recent.as_ref().map(projects::Recent::stamp),
            start_page: self.start_page.stamp(),
            new_here: self.new_here(),
            worktree_log: self.worktree_log.as_ref().map(worktree_log::Shown::stamp),
            changes: self.shown_changes().map(|v| v.entity_id()),
            renaming: self.renaming.as_ref().map(|r| r.editor.entity_id()),
            lead: self.sidebar_hidden.then_some(self.controls),
        }
    }

    /// Live agent count on this host, or `None` until the index loads.
    /// The window's frame: the sidebar, the pane, the spinners' layer and
    /// what covers them, after bringing the shell up to date with the
    /// window.
    fn frame(
        &mut self,
        window: &mut Window,
        sidebar_override: Option<(AnyElement, Entity<Spinners>, EntityId)>,
        local_status_override: Option<LocalStatusOverride>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        self.restart_covered = self.restart_covers(cx);
        if local_status_override.is_some() {
            self.refresh_status_with_local(local_status_override, cx);
        }
        self.reopen_page(window, cx);
        self.open_pending_sheet(window, cx);
        self.open_edit_popup(window, cx);
        self.ask_place(window, cx);
        self.sync_showing(cx);
        self.settle_beside(cx);
        self.open_unasked_device(window, cx);
        #[cfg(test)]
        tests::FRAMES.with(|n| n.set(n.get() + 1));
        // A popup that ended gives input back to the chat in this frame.
        self.reconcile_popup(window, cx);
        self.settle_preview(cx.has_active_drag());
        self.sync_automation(cx);
        self.reconcile_panes(window, cx);
        self.open_pending_worktree_form(cx);
        self.fill_pending_prefill(cx);
        self.fill_to_chat(window, cx);
        self.open_pending_subagent(cx);
        self.open_pending_turn(cx);
        self.open_pending_message(cx);
        self.open_queued(window, cx);
        self.open_wanted_archive(window, cx);
        self.open_wanted_review(window, cx);
        self.open_wanted_history(window, cx);
        self.run_pending_cmd(cx);
        self.flush_insert(window, cx);
        self.park_hidden(cx);
        // What shows now is seen, once the overlays and panes settled.
        self.mark_seen();
        if self.popup.is_none()
            && self.sheet.is_none()
            && self.chooser.is_none()
            && self.switcher.is_none()
            && !self.prefix.is_armed()
            && let Some(handle) = self.refocus.take()
        {
            window.focus(&handle, cx);
        }
        // After the menu's focus came back, which the rename takes over;
        // not while the switcher has the keys.
        if self.switcher.is_none() {
            self.open_pending_rename(window, cx);
        }
        self.reopen_kept_changes(window, cx);
        self.settle_passing(cx);
        self.settle_opening(window, cx);
        self.focus_selection(window, cx);
        if self.lost_focus.is_some() {
            // Once this frame is drawn.
            cx.defer_in(window, Self::return_lost_focus);
        }
        let restart_cover = self.restart_cover(window, cx);
        let selected = self.selected();
        let state = self.hub.read(cx).state();
        let connection = state.connected().then(|| state.connection());
        self.controls = titlebar::Controls::for_window(window, cx);
        let corners = titlebar::content_corners(window);
        self.sidebar_width = if self.sidebar_hidden {
            0.
        } else {
            sidebar::width(
                window.rem_size() / chasm_ui::tokens::REM,
                f32::from(window.viewport_size().width),
            )
        };
        let rem = window.rem_size();
        self.main_narrow = window.viewport_size().width
            - style::r(self.sidebar_width).to_pixels(rem)
            < style::r(setup::ROOMY).to_pixels(rem);
        self.main_short =
            window.viewport_size().height < style::r(crate::chat::dock::ROOMY_H).to_pixels(rem);
        let now = peek::Surroundings {
            selected,
            connection,
            // A hidden sidebar shows no line to peek at.
            covered: self.covered() || self.sidebar_hidden,
            active: self.window_active,
        };
        // Only lines the sidebar lists can report the pointer leaving.
        let (target, suppressed) = self.peek.read(cx).hovered();
        let peekable = [target, suppressed].map(|id| {
            id.filter(|&id| {
                self.peekable(id, cx) && (selected != Some(Selection::Agent(id)) || self.nested(id))
            })
        });
        self.peek.update(cx, |peek, _| {
            peek.reconcile(now, |id| peekable.contains(&Some(id)))
        });
        self.sync_jobs_watch(cx);
        self.reconcile_resources(window, cx);
        self.reconcile_github(cx);
        self.advance_launch(window, cx);
        // Before the menu and the sidebar, which draw what it keeps.
        let model = self.ghost().map_or(&self.model, |g| &g.model).clone();
        self.project_icons
            .refresh(&model, self.sidebar_rev, window, cx);
        let covered = self.sidebar_covered();
        self.status_bar.update(cx, |bar, _| bar.cover(covered));
        let items = self.menu.as_ref().and_then(|m| self.menu_items(m, cx));
        // A menu whose target went, or whose choices changed under it,
        // closes rather than act on what it no longer shows.
        let still = match (&mut self.menu, &items) {
            (Some(open), Some(items)) => {
                let picks: Vec<_> = items.iter().map(|i| i.action.clone()).collect();
                *open.picks.get_or_insert_with(|| picks.clone()) == picks
            }
            _ => false,
        };
        if self.menu.is_some() && !still {
            self.menu = None;
            self.focus_selected = true;
            // This frame gave the keys already: the next one does. A
            // notification while the window draws asks for none.
            cx.defer_in(window, |_, _, cx| cx.notify());
        }
        let menu = (self.menu.as_ref())
            .zip(items.filter(|_| still))
            .map(|(open, items)| self.menu_overlay(open, items, cx));
        let (sidebar, spinners, sidebar_scope) = match sidebar_override {
            Some(sidebar) => sidebar,
            None => self.sidebar_child(window, cx),
        };
        let resources = self.resource_overlays(window, cx);
        let github = self.github_popover(window, cx);
        let chats = self.visible_chats();
        self.show_chat_ink(&spinners, sidebar_scope, &chats, cx);
        self.close_changes_of_gone_run(cx);
        self.aim_changes(cx);
        self.tell_changes_width(window, cx);
        let stamp = self.pane_stamp(window, cx);
        // A pane showing more than one chat or terminal isn't cached
        // itself: a cached view that renders again renders every cached
        // view inside it again, so typing in one chat, or one busy
        // terminal, would draw the others again. They keep their own
        // caches. A pane not yet rendered has no cache to replay.
        let leaves = self.visible_terminals().len() + chats.len();
        // A floating layer over the page lays out every frame: see
        // `chasm_ui::float`.
        let floating = !chasm_ui::float::may_cache(window);
        let cached =
            leaves < 2 && !floating && self.pane_drawn.as_ref().is_none_or(|drawn| *drawn == stamp);
        // What this frame told a chat, or its moving the keys, the views
        // cached inside the pane know nothing of.
        let told = (self.pane_drawn.as_ref()).is_some_and(|drawn| !drawn.views_alike(&stamp));
        self.pane_replay.frame(cached, floating || told);
        let pane = if cached {
            let mut style = div().flex_1().min_w_0().h_full();
            cx.entity().cached(style.style().clone()).into_any_element()
        } else {
            cx.entity().into_any_element()
        };
        // Cached beside the pane, not in it, neither draws the other again.
        let beside = (self.shown_changes().cloned()).filter(|_| !self.changes_maximised());
        let pane = match beside {
            Some(changes) => (self.beside_changes(pane, changes, window, cx)).into_any_element(),
            None => pane,
        };
        let toasts = self.toast_stack(window, cx);
        let covered = !resources.is_empty();
        let (pane, toasts) = self.browser_split(pane, toasts, cx);
        let (pane, toasts) = self.device_split(pane, toasts, covered, window, cx);
        let menu_commands = !self.overlays_panes() && !self.prefix.is_armed();
        let has_session = self.shown_agent().is_ok() || !self.chosen.ids().is_empty();
        let start_page = self.start_page_shown(cx);
        self.drag
            .follow(div())
            .key_context(match start_page {
                true => start_page::SHELL_CONTEXT,
                false => "Shell",
            })
            .track_focus(&self.focus)
            .when(start_page, |el| {
                // Its keys, unless a field or a page over it has them.
                el.on_action(cx.listener(|this, _: &crate::chooser::Next, window, cx| {
                    match this.focus.is_focused(window) {
                        true => this.start_page_step(true, cx),
                        false => cx.propagate(),
                    }
                }))
                .on_action(
                    cx.listener(|this, _: &crate::chooser::Previous, window, cx| {
                        match this.focus.is_focused(window) {
                            true => this.start_page_step(false, cx),
                            false => cx.propagate(),
                        }
                    }),
                )
                .on_action(cx.listener(
                    |this, _: &crate::chooser::Confirm, window, cx| {
                        match this.focus.is_focused(window) {
                            true => this.start_page_confirm(window, cx),
                            false => cx.propagate(),
                        }
                    },
                ))
            })
            .on_action(cx.listener(|this, _: &ArmPrefix, window, cx| this.arm_prefix(window, cx)))
            .on_action(cx.listener(|this, Run(cmd): &Run, window, cx| {
                // Where no page shows to annotate its key does nothing,
                // and goes on to the focused page or field.
                if *cmd == prefix::Cmd::AnnotatePage && !this.annotate_key_applies(cx) {
                    return cx.propagate();
                }
                // Without a selection its key is the program's.
                if *cmd == prefix::Cmd::TerminalSendToChat && !this.send_key_applies(window, cx) {
                    return cx.propagate();
                }
                this.run(*cmd, window, cx)
            }))
            // The menu bar's commands, which dim while an overlay holds
            // the keys, and its session's without a session shown or
            // chosen.
            .when(menu_commands, |el| {
                el.on_action(cx.listener(|this, Command(cmd): &Command, window, cx| {
                    this.run(*cmd, window, cx)
                }))
            })
            // The undo key past every field that keeps it: the newest
            // undo a toast offers.
            .when(menu_commands, |el| {
                el.on_action(cx.listener(|this, _: &chasm_editor::Undo, window, cx| {
                    if !this.undo_latest(window, cx) {
                        cx.propagate();
                    }
                }))
            })
            .when(menu_commands && has_session, |el| {
                el.on_action(cx.listener(
                    |this, SessionCommand(cmd): &SessionCommand, window, cx| {
                        this.run(*cmd, window, cx)
                    },
                ))
            })
            .on_action(cx.listener(|this, _: &TextLarger, w, cx| this.step_size(Some(true), w, cx)))
            .on_action(
                cx.listener(|this, _: &TextSmaller, w, cx| this.step_size(Some(false), w, cx)),
            )
            .on_action(cx.listener(|this, _: &TextReset, w, cx| this.step_size(None, w, cx)))
            .on_action(cx.listener(|this, _: &RestartApp, _, cx| {
                if this.hub.read(cx).state().superseded() {
                    this.restart(cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(
                cx.listener(|this, open: &crate::chat::OpenMentioned, window, cx| {
                    this.open_mentioned(open, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, asked: &crate::chat::MentionMenu, _, cx| {
                    let host = this.host.id().clone();
                    let file =
                        crate::file_actions::FileTarget::linked_on(host, None, &asked.path, None);
                    let asked = crate::file_actions::FileMenuRequested { file, at: asked.at };
                    this.open_file_menu(&asked, cx);
                }),
            )
            .on_action(
                cx.listener(|this, show: &crate::chat::ShowMentionedSession, _, cx| {
                    if let Err(why) = this.show_session_link(show.0, cx) {
                        this.hint(why, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::chat::MessageLinkCopied, _, cx| {
                    this.toast("Message link copied", None, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &crate::chat::QuoteCopied, _, cx| {
                this.toast("Quote copied", None, cx);
            }))
            .on_action(cx.listener(|this, refer: &ReferInChat, window, cx| {
                this.refer_and_tell(refer, window, cx)
            }))
            .on_action(cx.listener(|this, show: &ShowGitReference, window, cx| {
                this.show_git_reference(show, window, cx)
            }))
            .on_action(
                cx.listener(|this, show: &crate::chat::ShowMentionedWorktree, _, cx| {
                    let target = this.model.projects.iter().find(|p| {
                        !p.kind.is_folder() && p.worktrees.iter().any(|w| w.path == show.0)
                    });
                    if let Some(project) = target {
                        this.select_worktree(
                            WorktreeRef {
                                project: project.id.clone(),
                                path: show.0.clone(),
                            },
                            cx,
                        );
                    } else {
                        this.toast("Worktree no longer listed", None, cx);
                    }
                }),
            )
            // A divider is let go wherever the mouse is, over what lets
            // the window see it or not.
            .capture_any_mouse_up(cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                this.release_drag(event.position, cx);
                this.release_browser_divider(event, cx);
                this.release_changes_line(event.position.x, cx);
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                    this.release_drag(event.position, cx);
                    this.release_browser_divider(event, cx);
                    this.release_changes_line(event.position.x, cx);
                }),
            )
            // A click disarms the prefix and goes on to what it clicked.
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                // GPUI never sees a press on a native page, so this one
                // was elsewhere. A Linux page hears GPUI's presses and
                // gives the keys back itself.
                #[cfg(target_os = "macos")]
                for browser in this.browsers.values() {
                    browser.read(cx).return_focus();
                }
                this.cancel_prefix(window, cx)
            }))
            // Repeats of a key the prefix took: see `Self::new`.
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if (this.prefix.held.as_ref()).is_some_and(|h| h.is(&event.keystroke.key)) {
                    cx.stop_propagation();
                }
            }))
            .capture_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| {
                if (this.prefix.held.as_ref()).is_some_and(|h| h.is(&event.keystroke.key)) {
                    this.prefix.held = None;
                }
            }))
            // Nothing under the shell stops modifier changes.
            .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, cx| {
                if (this.prefix.held.as_ref()).is_some_and(|h| h.ended_by(event.modifiers)) {
                    this.prefix.held = None;
                }
                // Only the focused pane hears them itself.
                for mounted in this.terminals.values() {
                    mounted
                        .pane
                        .update(cx, |pane, cx| pane.modifiers_changed(cx));
                }
            }))
            .capture_key_down(cx.listener(Self::esc_closes_status_card))
            .capture_key_down(cx.listener(Self::esc_closes_setup))
            .on_key_down(cx.listener(Self::unclaimed_esc))
            .on_action(|_: &Quit, window, cx| crate::app_window::quit(window, cx))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(style::bg())
            .map(|root| titlebar::rounded(root, corners))
            .text_color(style::text())
            .ty(style::ty::UI)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(!self.sidebar_hidden, |row| row.child(sidebar))
                    .child(pane)
                    // After the sidebar and the pane, whose spinners it
                    // draws, and before the toasts over them.
                    .child(spinners)
                    .children(toasts),
            )
            // Keeps its own caches, which one around it would have drawn
            // again with it.
            .child(self.status_bar.clone())
            // Before the menu, which opens over it.
            .children(github)
            .children(menu)
            .children(self.sheet.as_ref().map(|(sheet, _)| sheet.clone()))
            .children(self.popup_overlay(window, cx))
            .children(resources)
            .children(self.chooser.as_ref().map(|open| open.view.clone()))
            .children(self.switcher.as_ref().map(|open| open.view.clone()))
            .children(
                self.hint
                    .as_ref()
                    .filter(|_| !self.prefix.is_armed())
                    .map(|(text, _)| prefix::hint(text.clone())),
            )
            .children(
                (self.prefix.is_armed() && !self.prefix.viewing_keys()).then(|| {
                    let over = match &self.popup {
                        Some(popup) => prefix::Over::Popup {
                            shell: popup.command.is_none(),
                        },
                        None => prefix::Over::Panes,
                    };
                    // It covers what's under it, so it disarms on its own.
                    prefix::strip(
                        &self.keymap,
                        over,
                        self.prefix.card_open(),
                        self.prefix.leader(),
                    )
                    .occlude()
                    .capture_any_mouse_down(cx.listener(
                        |this, _: &MouseDownEvent, window, cx| this.cancel_prefix(window, cx),
                    ))
                }),
            )
            .children(self.prefix_card(window, cx))
            .children(restart_cover)
            .child(
                div()
                    .absolute()
                    .size_0()
                    .track_focus(&self.prefix.focus)
                    .key_context(prefix::KEY_CONTEXT)
                    .on_key_down(cx.listener(Self::prefix_key)),
            )
            .children(self.offstage_views())
    }
}

impl Shell {
    /// Has the frame's layer, `spinners`, draw the ink of `shown`, the chats
    /// on screen, each painted in its own scope, of the panes around them,
    /// and of the changes panel and the sidebar, whose scope is `sidebar`,
    /// while they show, and forgets what hidden ones last painted: the layer
    /// would go on turning it where they were.
    fn show_chat_ink(
        &mut self,
        spinners: &Entity<Spinners>,
        sidebar: EntityId,
        shown: &[EntityId],
        cx: &mut Context<Self>,
    ) {
        let mounted = (self.slots.values().filter_map(|slot| slot.chat.as_ref()))
            .chain(self.loose_chat.as_ref())
            .map(Entity::entity_id);
        for hidden in mounted.filter(|id| !shown.contains(id)) {
            forget_spin_scope(hidden, cx);
        }
        // A browser or a device over the tabs is drawn in place of the
        // panes. A page is drawn in the panes.
        if self.beside_maximised() && !self.page_open() {
            forget_spin_scope(cx.entity_id(), cx);
        }
        let changes = self.shown_changes().map(Entity::entity_id);
        if let Some(panel) = self.changes.as_ref().map(|c| c.view.entity_id())
            && changes.is_none()
        {
            forget_spin_scope(panel, cx);
        }
        if self.sidebar_hidden {
            forget_spin_scope(sidebar, cx);
        }
        let scopes = (!self.sidebar_hidden)
            .then_some(sidebar)
            .into_iter()
            .chain([cx.entity_id()])
            .chain(shown.iter().copied())
            .chain(changes)
            .collect();
        spinners.update(cx, |spinners, _| spinners.set_scopes(scopes));
    }
}

impl Render for Shell {
    /// The pane, which [`Root`] holds as a cached view: it renders when
    /// the shell or a view in the pane was notified.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        tests::PANES.with(|n| n.set(n.get() + 1));
        self.want_recent(cx);
        self.want_start_page(cx);
        self.want_worktree_log(cx);
        self.pane_drawn = Some(self.pane_stamp(window, cx));
        self.pane_replay.rendered();
        // The splits drawn now lay their dividers out again.
        self.dividers.forget_laid_out();
        // Fills the frame [`Root`] gives it, which isn't a flex row:
        // `flex_1` alone would leave it as narrow as what it shows.
        spin_scope(cx.entity_id(), self.pane(window, cx).size_full())
    }
}

/// The Processes popover's scope for a job's worktree: none, every
/// worktree, for a removed one, which the popover doesn't list.
fn live_scope(
    jobs: &chasm_protocol::JobsSnapshot,
    worktree: Option<&WorktreeRef>,
) -> Option<WorktreeRef> {
    worktree
        .filter(|w| !jobs.removed.iter().any(|g| g.worktree == **w))
        .cloned()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{ActResult, Action, ActionId};
    use crate::sync::SyncHub;
    use chasm_client::Event;
    use chasm_protocol::{Row, ServerMsg, SubId, Topic, TopicSnapshot};
    use gpui::VisualTestContext;
    use std::cell::Cell;

    #[cfg(target_os = "linux")]
    #[gpui::test]
    fn linux_banner_routes_to_the_clicked_session(cx: &mut gpui::TestAppContext) {
        use super::Selection;
        use crate::fixtures::{id, session};
        use crate::notifications::Notifier;
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_ui::notify::{self, Tag};

        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test").unwrap(), dir.path(), 0);
        let root = cx.update(|window, cx| {
            let served = notify::Status::Authorized {
                alerts: true,
                badges: false,
            };
            notify::init_for_tests(cx, served);
            Notifier::init(&paths, cx);
            window.window_handle().downcast::<super::Root>().unwrap()
        });
        cx.cx.update(|cx| Notifier::attach(root, cx));
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events(cx, 0, vec![]);
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            let rows =
                [1, 2].map(|n| session(n, "/w", None, chasm_protocol::SessionStatus::New {}));
            hub.apply_events(index_events(handle, true, 0, rows.into()), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        assert_eq!(cx.update(|_, cx| Notifier::enabled(cx)), Some(false));
        // The toggle is the user's intent: no prompt asks again.
        cx.cx.update(Notifier::toggle);
        cx.run_until_parked_with_frame();
        assert!(!cx.cx.platform().has_pending_prompt());
        assert_eq!(cx.update(|_, cx| Notifier::enabled(cx)), Some(true));
        assert!(cx.update(|_, cx| notify::opted_in(cx)));
        cx.deactivate_window();
        cx.run_until_parked_with_frame();
        let click = |cx: &mut VisualTestContext, channel: &str, n| {
            let tag = Tag::new(channel, id(n).to_string()).unwrap();
            cx.cx
                .update(|cx| Notifier::on_click(tag, Some("token".into()), cx));
            cx.run_until_parked_with_frame();
            shell.read_with(cx, |shell, _| shell.selected())
        };
        assert_eq!(click(cx, "test", 2), Some(Selection::Agent(id(2))));
        assert!(cx.update(|window, _| window.is_window_active()));
        assert_eq!(click(cx, "other", 1), Some(Selection::Agent(id(2))));
        assert_eq!(click(cx, "test", 3), Some(Selection::Agent(id(2))));
        cx.cx.update(Notifier::toggle);
        assert_eq!(click(cx, "test", 1), Some(Selection::Agent(id(2))));
        assert!(!cx.update(|_, cx| notify::opted_in(cx)));
    }

    #[gpui::test]
    fn new_agent_uses_the_sidebar_projects_worktree_at_a_shared_path(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{Action, LayoutAction, PlaceResource, ProjectId, SidebarModel, WorktreeRef};
        use crate::fixtures::{project, session, worktree};
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use std::rc::Rc;

        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events(cx, 0, vec![]);
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(handle, true, 0, vec![]), cx);
            hub.apply_events(workspace, cx);
            assert!(hub.state().can_act());
        });
        let path = "/shared";
        let rows = [
            project("first", "First", "/first"),
            worktree("first", path, Some("first"), false),
            project("second", "Second", path),
            worktree("second", path, Some("main"), true),
            session(
                1,
                path,
                Some("second"),
                chasm_protocol::SessionStatus::New {},
            ),
        ];
        let target = WorktreeRef {
            project: ProjectId("second".into()),
            path: path.into(),
        };
        shell.update(cx, |shell, cx| {
            shell.model = Rc::new(SidebarModel::build(&rows));
            let candidate = shell
                .sidebar_agent_target(None, &super::AgentIntent::Chat, cx)
                .unwrap();
            assert_eq!(candidate.project.as_ref(), Some(&target.project));
            shell.new_agent(cx);
        });
        hub.read_with(cx, |hub, _| {
            assert!(hub.acted().iter().any(|(_, action)| matches!(
                action,
                Action::Layout(LayoutAction::Place {
                    target: at,
                    resource: PlaceResource::Agent { .. },
                    ..
                }) if at.worktree == target
            )));
        });
    }

    #[gpui::test]
    fn project_close_keeps_its_confirmed_plan_and_can_retry_after_rejection(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{ActResult, Action, Notice, ProjectId, Rejection, SidebarModel};
        use crate::fixtures::{project, session, worktree};
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use chasm_protocol::SessionStatus;
        use std::rc::Rc;

        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        cx.update(|_, cx| crate::close_project::init(cx));
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events(cx, 0, vec![]);
        let project_id = ProjectId("repo".into());
        let mut rows = vec![
            project("repo", "Repo", "/repo"),
            worktree("repo", "/repo", Some("main"), true),
            session(1, "/repo", Some("repo"), SessionStatus::Working {}),
            session(2, "/repo", Some("repo"), SessionStatus::Idle {}),
        ];
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(handle, true, 0, vec![]), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();

        let open_sheet = |rows: &[Row], cx: &mut VisualTestContext| {
            shell.update(cx, |shell, cx| {
                shell.model = Rc::new(SidebarModel::build(rows));
                shell.close_project(project_id.clone(), cx);
            });
            cx.run_until_parked_with_frame();
            shell.read_with(cx, |shell, _| assert!(shell.sheet.is_some()));
        };
        open_sheet(&rows, cx);
        rows[3] = session(2, "/repo", Some("repo"), SessionStatus::Working {});
        rows.push(session(3, "/repo", Some("repo"), SessionStatus::New {}));
        shell.update(cx, |shell, _| {
            shell.model = Rc::new(SidebarModel::build(&rows))
        });
        let submitted = |cx: &mut VisualTestContext| {
            hub.read_with(cx, |hub, _| {
                hub.acted()
                    .iter()
                    .filter_map(|(id, action)| match action {
                        Action::CloseProject { plan, .. } => {
                            Some((*id, plan.agents.len(), plan.active_agents.len()))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        };

        cx.simulate_keystrokes("enter");
        cx.run_until_parked_with_frame();
        let first = submitted(cx);
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].1, first[0].2), (2, 1));
        hub.update(cx, |hub, cx| {
            hub.apply_events(
                vec![Event::Ack {
                    action_id: first[0].0,
                    result: ActResult::Rejected {
                        reason: Rejection::ProjectCloseChanged {},
                    },
                }],
                cx,
            );
        });
        cx.run_until_parked_with_frame();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(&shell.notice, Some(Notice::Failed(text)) if text.contains("try closing it again")));
            assert!(shell.sheet.is_none());
        });

        open_sheet(&rows, cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked_with_frame();
        let retry = submitted(cx);
        assert_eq!(retry.len(), 2);
        assert_eq!((retry[1].1, retry[1].2), (3, 2));
        assert_ne!(retry[0].0, retry[1].0);
    }

    #[gpui::test]
    fn project_close_saves_drafts_in_tabs_even_for_agents_it_leaves_snoozed(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{ActResult, Action, Actions, Binding, ProjectId, WorktreeRef};
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use chasm_protocol::{Draft, DraftRev, ProjectClosePlan, ProjectCloseTab};

        let (shell, mut cx) = mount(cx);
        let cx = &mut cx;
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events(cx, 0, vec![]);
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(handle, true, 0, vec![]), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        let key = "00000000000000000000000001";
        let session = key.parse().unwrap();
        cx.update(|_, cx| {
            Actions::global(cx).update(cx, |actions, cx| {
                actions.live_draft(
                    session,
                    &Draft {
                        text: String::new(),
                        rev: DraftRev(1),
                        attachments: Vec::new(),
                    },
                    cx,
                );
                actions.edited(session, "Keep this draft", cx);
            });
        });
        let project = ProjectId("repo".into());
        let plan = ProjectClosePlan {
            tabs: vec![ProjectCloseTab {
                worktree: WorktreeRef {
                    project: project.clone(),
                    path: "/repo".into(),
                },
                window: key.parse().unwrap(),
                panes: vec![(key.parse().unwrap(), Binding::Agent { session })],
            }],
            ..Default::default()
        };
        shell.update(cx, |shell, cx| shell.close(project, plan.clone(), cx));
        let draft_save = hub.read_with(cx, |hub, _| {
            assert!(
                !hub.acted()
                    .iter()
                    .any(|(_, a)| matches!(a, Action::CloseProject { .. }))
            );
            hub.acted()
                .iter()
                .find_map(|(id, action)| {
                    matches!(action, Action::SetDraft { session: s, .. } if *s == session)
                        .then_some(*id)
                })
                .unwrap()
        });
        hub.update(cx, |hub, cx| {
            hub.apply_events(
                vec![Event::Ack {
                    action_id: draft_save,
                    result: ActResult::Done {
                        created: None,
                        draft_rev: Some(DraftRev(2)),
                    },
                }],
                cx,
            );
        });
        cx.run_until_parked_with_frame();
        hub.read_with(cx, |hub, _| {
            assert!(hub.acted().iter().any(|(_, a)| matches!(
                a, Action::CloseProject { plan: submitted, .. } if *submitted == plan
            )));
        });
    }

    pub(super) fn id<T: std::str::FromStr>(n: u8) -> T
    where
        T::Err: std::fmt::Debug,
    {
        format!("01JEB6Q8Z3M4N5P6Q7R8S9T{n:03}").parse().unwrap()
    }

    /// Serve newly opened chats so the shell can send its next action.
    pub(super) fn serve_chats(cx: &mut VisualTestContext) {
        serve_chats_with(cx, crate::fixtures::live(1, ""));
    }

    /// [`serve_chats`], each session in the state `live`.
    pub(super) fn serve_chats_with(cx: &mut VisualTestContext, live: chasm_protocol::LiveSnapshot) {
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        crate::fixtures::serve_chats_of(&hub, live, cx);
    }

    pub(super) fn acted(cx: &mut VisualTestContext) -> Vec<(ActionId, Action)> {
        cx.update(|_, cx| SyncHub::global(cx).read(cx).acted().to_vec())
    }

    /// The last action sent that `kind` takes.
    pub(super) fn last_acted(
        cx: &mut VisualTestContext,
        kind: impl Fn(&Action) -> bool,
    ) -> Option<(ActionId, Action)> {
        acted(cx).into_iter().rev().find(|(_, a)| kind(a))
    }

    pub(super) fn ack(cx: &mut VisualTestContext, action_id: ActionId, result: ActResult) {
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        hub.update(cx, |hub, cx| {
            hub.apply_events(vec![Event::Ack { action_id, result }], cx)
        });
        cx.run_until_parked_with_frame();
    }

    /// Applies `ops` to the index, as chasmd's delta `seq` does.
    pub(super) fn index_delta(cx: &mut VisualTestContext, seq: u64, ops: Vec<chasm_protocol::Op>) {
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            let sub = SubId(1);
            let msg = ServerMsg::Delta { sub, seq, ops };
            hub.apply_events(vec![Event::Topic { handle, msg }], cx);
        });
        cx.run_until_parked_with_frame();
    }

    pub(crate) fn workspace_events(
        cx: &mut VisualTestContext,
        seq: u64,
        rows: Vec<Row>,
    ) -> Vec<Event> {
        workspace_events_for_profile(cx, seq, rows, None)
    }

    pub(super) fn workspace_events_for_profile(
        cx: &mut VisualTestContext,
        seq: u64,
        rows: Vec<Row>,
        profile: Option<String>,
    ) -> Vec<Event> {
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let handle = hub.read_with(cx, |hub, _| hub.handle(&Topic::Workspace {}).unwrap());
        let sub = SubId(2);
        let body = TopicSnapshot::Workspace {
            sidebar_projects: Vec::new(),
            profile,
            ui_state: None,
            display: None,
            config: None,
            rows,
        };
        vec![
            Event::Resubscribed { handle, sub },
            Event::Topic {
                handle,
                msg: ServerMsg::Snapshot { sub, seq, body },
            },
        ]
    }

    thread_local! {
        /// How many times a shell drew its frame on this thread.
        pub static FRAMES: Cell<usize> = const { Cell::new(0) };
        /// How many times a shell rendered its pane on this thread.
        pub static PANES: Cell<usize> = const { Cell::new(0) };
    }

    pub fn frames() -> usize {
        FRAMES.with(Cell::get)
    }

    pub fn panes() -> usize {
        PANES.with(Cell::get)
    }

    pub(crate) fn theme_app_config(
        theme: chasm_config::ThemeSetting,
        light_theme: chasm_config::ThemeId,
        dark_theme: chasm_config::ThemeId,
    ) -> chasm_protocol::AppConfig {
        chasm_protocol::AppConfig {
            custom_themes: Vec::new(),
            path: "/tmp/config.yaml".to_owned(),
            editor: Default::default(),
            theme,
            light_theme,
            dark_theme,
            text_size: chasm_config::Ui::DEFAULT_TEXT_SIZE,
            cursor_blink: false,
            option_as_meta: false,
            copy_on_select: true,
            padding_color: Default::default(),
            status_bar: Default::default(),
            usage_meters: Default::default(),
            project_icons: true,
            project_icon_size: chasm_config::Ui::DEFAULT_PROJECT_ICON_SIZE,
            spinner: Default::default(),
            spinner_color: Default::default(),
            inactive_pane_opacity: chasm_config::Ui::DEFAULT_INACTIVE_PANE_OPACITY,
            ghostty: None,
            terminal_font: Default::default(),
            interaction: Box::default(),
            idle_stop_secs: None,
            outside_processes: Default::default(),
            github_issue_actions: Default::default(),
            github_pr_actions: Default::default(),
            commit_prompt: None,
            review_prompt: None,
            sidebar_sort: Default::default(),
            hide_project_chevrons: false,
            compact_worktrees: false,
            keep_running: false,
            detailed_steps: false,
            banners: Default::default(),
            notification_sounds: Default::default(),
            default_modes: Default::default(),
            hide_older_codex_models: false,
            hide_older_claude_models: false,
            agent_order: None,
            diagnostics: Vec::new(),
            settings: Vec::new(),
            read_only: false,
        }
    }

    pub(super) fn apply_workspace_config(
        cx: &mut gpui::TestAppContext,
        rev: u32,
        config: Option<chasm_protocol::AppConfig>,
    ) {
        use chasm_client::ConnState;
        use chasm_protocol::DaemonPhase;

        let hub = cx.update(|cx| SyncHub::global(cx));
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Workspace {}).unwrap();
            let sub = SubId(rev);
            let mut events = Vec::new();
            if rev == 1 {
                events.extend([
                    Event::State(ConnState::Connecting),
                    Event::State(ConnState::Negotiating),
                    Event::Welcome {
                        instance: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
                        build_id: "b".into(),
                        build_seq: 1,
                        projection_epoch: 1,
                        phase: DaemonPhase::Ready {},
                        store_id: String::new(),
                    },
                    Event::State(ConnState::Synchronizing),
                ]);
            }
            events.extend([
                Event::Resubscribed { handle, sub },
                Event::Topic {
                    handle,
                    msg: ServerMsg::Snapshot {
                        sub,
                        seq: 0,
                        body: TopicSnapshot::Workspace {
                            sidebar_projects: Vec::new(),
                            profile: None,
                            ui_state: None,
                            display: None,
                            config: config.map(Box::new),
                            rows: Vec::new(),
                        },
                    },
                },
                Event::State(ConnState::Ready),
            ]);
            hub.apply_events(events, cx);
        });
        cx.run_until_parked_with_frame();
    }

    #[gpui::test]
    fn a_servers_window_takes_this_machines_keys_and_runs_scripts_on_it(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::hosts::{HostId, HostRegistry, ServerId, ServerRecord};
        use chasm_client::ConnState;
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_ui::theme;

        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test-multi-local").unwrap(), dir.path(), 0);
        let reg = cx.update(|cx| {
            theme::init(cx);
            crate::init_window_appearance(cx);
            chasm_editor::init(cx);
            chasm_ui::menu::init(cx);
            chasm_markup_view::init(cx);
            super::init(cx);
            let reg = HostRegistry::init_offline(cx);
            crate::actions::Actions::init(cx);
            reg
        });
        let sid = ServerId::parse("srv-remote").unwrap();
        let mut rec = ServerRecord::new(
            sid.clone(),
            "chasm-remote-test",
            "remote",
            "store-r",
            "stable",
        );
        rec.explicitly_disconnected = true;
        reg.update(cx, |r, cx| {
            r.attach_remote_offline(rec, cx).unwrap();
        });
        let win = cx.add_window(|window, cx| super::Root::new(paths, window, cx));
        cx.run_until_parked_with_frame();

        // Mark remote host explicitly disconnected and activate it.
        let remote_id = HostId::Remote(sid.clone());
        let remote_hub = reg.read_with(cx, |r, _| r.get(&remote_id).unwrap().hub().clone());
        remote_hub.update(cx, |hub, cx| {
            hub.set_explicitly_disconnected(true, cx);
            hub.apply_events(vec![Event::State(ConnState::Disconnected)], cx);
        });
        win.update(cx, |root, window, cx| {
            assert!(root.activate_host(remote_id.clone(), window, cx));
        })
        .unwrap();
        cx.run_until_parked_with_frame();

        let remote_shell = win
            .read_with(cx, |root, _| root.shell_for(&remote_id).unwrap().clone())
            .unwrap();

        // The keys, popups and scripts are those of this machine's config.
        let yaml = "scripts:\n  dev: { command: start }\npopups:\n  git: { command: lazygit }\n\
                    keys:\n  prefix:\n    d: script dev\n";
        let config = chasm_config::parse(yaml, "", std::path::Path::new("/")).config;
        let config = config.unwrap();
        let own = chasm_protocol::Interaction {
            keys: config.keys,
            popups: config.popups,
            scripts: config.scripts,
            ..Default::default()
        };
        cx.update(|cx| cx.set_global(super::keys::OwnInteraction(own.clone())));
        cx.run_until_parked_with_frame();
        remote_shell.update(cx, |s, cx| {
            assert_eq!(s.interaction, own);
            let items = s.palette_items(&s.palette_origin(false, cx), cx);
            let script = items.iter().find(|i| i.name == "script dev").unwrap();
            assert_eq!(script.keys.len(), 1);
            assert!(items.iter().any(|i| i.name == "popup git"));
        });

        // A script goes to the server's chasmd, which says how it went.
        let call = chasm_protocol::pane::Launch {
            name: "dev".into(),
            expected: own.scripts["dev"].clone(),
            worktree: chasm_protocol::WorktreeRef {
                project: chasm_protocol::ProjectId("p".into()),
                path: "/repo".into(),
            },
            window: id(21),
            pane: id(22),
            binding: chasm_protocol::layout::Binding::Agent { session: id(1) },
            profile: "work".into(),
        };
        remote_shell.update(cx, |s, cx| s.run_script(Box::new(call.clone()), cx));
        let req = remote_hub.read_with(cx, |hub, _| {
            use chasm_protocol::FetchReq;
            let of = |r: &FetchReq| matches!(r, FetchReq::RunScript { call: c } if **c == call);
            hub.asked().iter().find(|(_, r)| of(r)).unwrap().0
        });
        let message = "exited with status 9".to_owned();
        let failed = Err(chasm_protocol::FetchError::Internal { message });
        remote_hub.update(cx, |hub, cx| hub.answer(req, failed, cx));
        cx.run_until_parked_with_frame();
        remote_shell.update(cx, |s, _| {
            let said = match s.notice.take() {
                Some(super::Notice::Failed(said)) => said,
                _ => panic!("nothing said"),
            };
            assert_eq!(said, "Script dev: exited with status 9");
        });
    }

    #[gpui::test]
    fn a_launch_a_server_accepts_leaves_no_card_or_draft(cx: &mut gpui::TestAppContext) {
        use crate::hosts::{HostId, HostRegistry, ServerId, ServerRecord};
        use crate::remote_launch::RemoteLaunchCoordinator;
        use chasm_client::Event;
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_model::SessionId;
        use chasm_protocol::{ActResult, Action, Created, LaunchRequestId, LaunchStatus};

        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test-launch-card").unwrap(), dir.path(), 0);
        let sid = ServerId::parse("srv-build").unwrap();
        let host = HostId::Remote(sid.clone());
        let source: SessionId = "01JEB6Q8Z3M4N5P6Q7R8S9T801".parse().unwrap();
        let started: SessionId = "01JEB6Q8Z3M4N5P6Q7R8S9T802".parse().unwrap();
        let (reg, coord) = cx.update(|cx| {
            chasm_ui::theme::init(cx);
            crate::init_window_appearance(cx);
            chasm_editor::init(cx);
            chasm_ui::menu::init(cx);
            chasm_markup_view::init(cx);
            super::init(cx);
            let reg = HostRegistry::init_offline(cx);
            crate::actions::Actions::init(cx);
            let rec = ServerRecord::new(sid.clone(), "build", "dev@build", "store-b", "stable");
            reg.update(cx, |r, cx| r.attach_remote_offline(rec, cx).unwrap());
            let coord = RemoteLaunchCoordinator::init(reg.clone(), cx);
            (reg, coord)
        });
        crate::fixtures::bring_ready(&reg, &host, "store-b", cx);

        let handle = reg.read_with(cx, |r, _| r.entry(&host).unwrap().handle());
        let (hub, actions) = (handle.hub().clone(), handle.actions().clone());
        actions.update(cx, |a, cx| a.edited(source, "build it", cx));
        let request_id = LaunchRequestId(chasm_client::new_action_id());
        coord.update(cx, |c, cx| {
            let launch = crate::fixtures::make_payload(request_id, "store-b", "stable");
            c.submit(
                sid.clone(),
                launch,
                Some((host.clone(), source)),
                None,
                None,
                cx,
            )
            .unwrap();
        });
        let _win = cx.add_window(|window, cx| super::Root::new(paths, window, cx));
        cx.run_until_parked_with_frame();
        // Its card waits: a launch is usually over before it would show.
        let cards =
            |cx: &mut gpui::TestAppContext| coord.read_with(cx, |c, _| c.launches_for(&sid).len());
        assert_eq!(cards(cx), 0);
        cx.advance_clock(std::time::Duration::from_millis(1100));
        cx.run_until_parked_with_frame();
        assert_eq!(cards(cx), 1);
        let (action_id, text) = hub.read_with(cx, |h, _| {
            (h.acted().iter())
                .find_map(|(id, a)| match a {
                    Action::LaunchRemote { launch } => Some((*id, launch.prompt.clone())),
                    _ => None,
                })
                .unwrap()
        });
        let prompt = chasm_client::new_action_id();
        let result = ActResult::Done {
            created: Some(Created::Launch {
                request_id,
                status: Box::new(LaunchStatus::Accepted {
                    session: started,
                    prompt,
                    worktree: chasm_protocol::WorktreeRef {
                        project: chasm_protocol::ProjectId("p".into()),
                        path: "/srv/repo".into(),
                    },
                    branch: None,
                }),
            }),
            draft_rev: None,
        };
        hub.update(cx, |h, cx| {
            h.apply_events(vec![Event::Ack { action_id, result }], cx)
        });
        cx.run_until_parked_with_frame();

        coord.read_with(cx, |c, _| {
            assert!(c.launches_for(&sid).is_empty());
            assert!(!c.origin_settled(&host, source));
        });
        actions.read_with(cx, |a, _| {
            assert!(a.draft(source).is_none_or(|d| d.is_blank()));
            // Its chat shows the prompt before the server has sent its state.
            let opening = a.prompts.opening(started).unwrap();
            assert_eq!((opening.id, &opening.text), (prompt, &text));
        });
    }
}
