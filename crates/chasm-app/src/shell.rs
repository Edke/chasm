//! The main window: connection banner, sidebar, the selected worktree's
//! tab strip and its selected tab's panes.
//!
//! What is selected comes from chasmd's `Workspace` topic: a click asks
//! chasmd to select, and the window follows once it has. The one exception
//! is an agent or shell outside every worktree, which no tab can show: it
//! shows in the main area by itself until something else is selected.

mod banners;
mod browser;
mod chosen;
mod command_popup;
mod commands;
mod config_banner;
mod context_menu;
mod crash_banner;
mod debug_info;
#[cfg(target_os = "linux")]
mod desktop;
mod diagnostics;
mod edit;
#[cfg(target_os = "linux")]
pub(crate) use desktop::open_url;
mod former;
mod keys;
mod marks;
#[cfg(test)]
mod menu_bar_tests;
#[cfg(test)]
mod menu_command_tests;
mod menu_commands;
pub(crate) mod merge;
mod navigation;
mod open_close;
mod popup;
mod prefix_mode;
mod processes;
mod profiles;
mod projects;
mod rebase;
mod rename;
mod replay;
mod session_commands;
mod side_chat;
mod sidebar_toggle;
mod sidebar_view;
mod split;
#[cfg(test)]
mod subagent_tests;
mod support;
mod terminal_links;
mod themes;
mod toasts;
#[cfg(test)]
mod view_file_tests;
mod worktree_log;
#[cfg(test)]
mod worktree_tests;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use chasm_client::terminal::Status;
use chasm_client::{ConnState, Incompatible, View};
use chasm_config::Ui;
use chasm_core::channel::ChannelPaths;
use chasm_editor::Editor;
use chasm_model::{ActionId, Harness, ItemId, PaneId, RunSeq, SessionId, TerminalId, WindowId};
use chasm_protocol::layout::{Binding, LayoutAction, LayoutRev, PlaceResource, Placement};
use chasm_protocol::{
    ActResult, Action, Created, DaemonPhase, HistoryHit, Interaction, Key, ProjectId, ProjectKind,
    Refusal, Rejection, Row, TerminalLifecycle, Topic, WorktreeRef,
};
use chasm_terminal_view::{TerminalPane, TerminalPaneEvent};
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, EntityId, FocusHandle,
    Focusable, KeyBinding, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, Pixels, Point, Render, SharedString, StyleRefinement, Subscription, Task,
    WeakEntity, Window, actions, div, prelude::*, px, relative,
};

use crate::actions::Actions;
use crate::actions::draft::describe;
use crate::actions::focus::FocusOp;
use crate::chat::{self, ChatView};
use crate::chooser::Opens;
use crate::cleanup::{Cleanup, CleanupEvent};
use crate::close_project::{CloseEvent, CloseProject};
use crate::history::delete::{DeleteEvent, DeleteHistory};
use crate::icons::{Icon, Spinners, forget_spin_scope, icon, spin_scope};
use crate::keymap::Keymap;
use crate::menu_bar::{Command, SessionCommand};
use crate::prefix::{self, ArmPrefix, Held, Prefix, Run};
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
use crate::sync::state::{refusal_text, superseded};
use crate::sync::{Acked, AttentionEdge, AttentionEdges, Lease, SyncHub};
use crate::tabs::{self, CancelRename, CommitRename, TabEvent};
use crate::text_size::{self, TerminalSize, TextSize};
use crate::titlebar;
use crate::visits::{self, Resume, Visits};
use crate::workspace::{self, AgentIntent, LayoutOps, Outcome, Overlay, Place, Selection};
use marks::Seen;
use rename::{RenameTarget, Renaming};
use sidebar_view::{ActionsShown, Peekable, SidebarView};
use toasts::{ToastAction, ToastStack};

actions!(
    shell,
    [Quit, RestartApp, TextLarger, TextSmaller, TextReset]
);

#[cfg(test)]
thread_local! {
    /// Paths [`reveal`] was asked to show on this test's thread.
    pub(crate) static REVEALED: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn reveal(path: &std::path::Path, cx: &App) {
    if crate::dev_control::enabled() {
        return crate::dev_control::reveal(path);
    }
    if cx.is_test() {
        #[cfg(test)]
        REVEALED.with_borrow_mut(|revealed| revealed.push(path.to_owned()));
        return;
    }
    #[cfg(any(target_os = "macos", windows))]
    cx.reveal_path(path);
    #[cfg(target_os = "linux")]
    desktop::reveal(path, cx);
}

/// Binds the window's keys the config doesn't set: quitting and
/// restarting here, and the keys the armed prefix leaves to itself. A
/// config key on [`crate::keymap::RESTART_KEY`] binds in a context, so it
/// wins.
pub fn bind_static(cx: &mut App) {
    use chasm_config::QUIT_KEY as QUIT;
    browser::bind_keys(cx);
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
    /// A rebase stopped at a conflict, left in its worktree, where the
    /// banner offers a terminal.
    RebaseStopped { text: String, worktree: WorktreeRef },
}

impl Notice {
    fn into_text(self) -> String {
        match self {
            Notice::Failed(text) | Notice::RebaseStopped { text, .. } => text,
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
    /// Holds the keys while the shell starts.
    focus: FocusHandle,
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
    /// The remove sheet, merging the worktree into its base first if
    /// `merge`.
    Remove {
        worktree: WorktreeRef,
        merge: bool,
    },
    RecentlyRemoved(ProjectId),
    Recover(ProjectId, Box<HistoryHit>),
    /// Cleanup of the project's worktrees, else of every project's.
    Cleanup(Option<ProjectId>),
    /// Deleting a past session from History.
    DeleteHistory(Box<HistoryHit>),
    /// Closing `project`, after saying what that ends.
    CloseProject {
        project: ProjectId,
        plan: Box<chasm_protocol::ProjectClosePlan>,
        name: String,
        ends: Vec<String>,
    },
    /// The update sheet, or What's new.
    Update(crate::updates::Mode),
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
}

pub struct Shell {
    browsers: HashMap<SessionId, Entity<browser::Browser>>,
    browser_owner: Option<SessionId>,
    browser_divider: browser::Divider,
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
    /// The `Index` view arrived at least once.
    loaded: bool,
    /// The `Workspace` view arrived at least once.
    workspace_loaded: bool,
    /// chasmd's selected worktree.
    worktree: Option<WorktreeRef>,
    /// Its active tab's selected pane, as chasmd has it.
    recorded: Option<Place>,
    /// Its active tab's selected pane as shown: a pane picked in it
    /// shows before chasmd has the pick.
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
    /// What the user last asked to bring into view, until another pick
    /// replaces it: a late refusal of an older ask doesn't override it.
    showing: Option<Selection>,
    ops: LayoutOps,
    renaming: Option<Renaming>,
    /// The conversation of an agent outside every worktree.
    loose_chat: Option<Entity<ChatView>>,
    departures: HashMap<SessionId, chat::Departure>,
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
    focus: FocusHandle,
    /// A `NewSession` on its way, kept for a possible profile retry.
    new_agent: Option<(ActionId, Action, AgentIntent)>,
    /// A worktree start given a profile while another loose start is in flight.
    worktree_retry: Option<Box<Action>>,
    /// Created sessions waiting for their blank Git composer to be active.
    pending_worktree_forms: HashSet<SessionId>,
    /// A session's subagent to open once that session's chat is the
    /// selected one; showing anything else drops it.
    pending_subagent: Option<crate::subagents::OpenSubagent>,
    /// A mentioned session's turn, counting from 1, its chat scrolls to
    /// once it is the selected one.
    pending_turn: Option<(SessionId, u32)>,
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
    /// A repository being registered, to open a shell or an agent in
    /// once it is.
    opening: Option<(ActionId, Opens)>,
    /// The folder project git is being set up in, which isn't asked for
    /// again meanwhile.
    setting_up: Option<ProjectId>,
    /// What the banner says of the last thing done or refused.
    notice: Option<Notice>,
    /// Whether the new process of a restart is being started.
    restarting: bool,
    /// The stale selection already moved off, if any.
    left_stale: Option<WorktreeRef>,
    /// The rebases chasmd is running, by action.
    rebasing: HashMap<ActionId, rebase::Rebasing>,
    /// The merges chasmd is running, by action.
    merging: HashMap<ActionId, merge::Merging>,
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
    /// The sidebar sort button's choice, from the `display` state.
    sort_choice: Option<sidebar::SortChoice>,
    /// The activity the sidebar's order holds at while the pointer is
    /// over its rows, sorted by activity.
    sort_held: Option<Rc<crate::sidebar::focus::Held>>,
    /// The hover over worktree headings, whose card the shell draws.
    worktree_hover: Entity<WorktreeHover>,
    /// The Processes popover, while open.
    processes: Option<processes::Open>,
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
    /// `ui.usage_meters` from chasmd's config.
    usage_meters: chasm_config::UsageMeters,
    /// The terminals' size: `terminal.font_size`, and the offset ⌘= and ⌘-
    /// keep in the display state when a terminal has focus.
    terminal_size: TerminalSize,
    /// Where the user was in each project, kept in the `ui_state`.
    visits: Visits,
    navigation: navigation::Navigation,
    /// The project the user is in, as last noted in [`Self::visits`].
    visiting: Option<ProjectId>,
    /// The past sessions a worktree without tabs offers to continue.
    recent: Option<projects::Recent>,
    /// The log of the worktree shown without tabs.
    worktree_log: Option<worktree_log::Shown>,
    /// Where the project being dragged in the sidebar would land.
    project_drop: Option<sidebar::folds::DropAt>,
    /// Where the worktree being dragged in the sidebar would land.
    worktree_drop: Option<sidebar::folds::WorktreeDropAt>,
    /// Where the tab whose line is dragged in the sidebar would land.
    tab_drop: Option<sidebar::folds::TabDropAt>,
    /// A confirmed close waiting for local draft saves.
    project_close: Option<(ProjectId, chasm_protocol::ProjectClosePlan)>,
    /// The projects last asked of chasmd to keep in the sidebar.
    keeping: Vec<ProjectId>,
    /// The project whose heading was clicked last, and when: going to it
    /// doesn't unfold it, as showing what it resumes would.
    clicked: Option<(ProjectId, std::time::Instant)>,
    /// Folds or a visit changed since last stored.
    ui_dirty: bool,
    /// A size changed since last stored.
    display_dirty: bool,
    /// The agent pane's width as last read or stored, which the chats'
    /// global follows.
    pane_width: chat::PaneWidth,
    /// The changes panel's tree's share, as dragged.
    tree_share: crate::changes::TreeShare,
    /// The changes panel's toolbar choices as last read or stored, which
    /// the panels' global follows.
    changes_prefs: crate::changes::ChangesPrefs,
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
    chosen: chosen::Chosen,
    /// Focus to give back once rendered.
    refocus: Option<FocusHandle>,
    /// The sidebar and the layer turning its spinners, created by the
    /// first render, which has the shell's entity.
    sidebar: Option<(Entity<SidebarView>, Entity<Spinners>)>,
    peekable: Peekable,
    /// What the pane was last rendered for.
    pane_drawn: Option<PaneStamp>,
    /// Whether the chats and terminals in the pane, which is cached in
    /// some frames only, may replay their caches.
    pane_replay: replay::ReplayGuard,
    controls: titlebar::Controls,
    /// The sidebar's width as last drawn, in design px: 0 while hidden.
    sidebar_width: f32,
    /// The sidebar is hidden, its width given to the main area; kept in
    /// the `display` beside the sizes.
    sidebar_hidden: bool,
    /// The top edge of the tabs' column, across its width, as last
    /// painted; `None` while the changes panel covers it.
    main_edge: Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>,
    /// Counts the `Index` and `Workspace` views taken in.
    sidebar_rev: u64,
    /// The window's bottom bar, drawn only when what it shows changes.
    status_bar: Entity<StatusBar>,
    /// When a plan usage window next resets, and the wait for it.
    status_reset: Option<(i64, Task<()>)>,
    /// Whether the `Index` view last taken in was current, and its
    /// snapshot count.
    index_seen: (bool, u64),
    /// What it showed of `Actions` when last notified by them.
    actions_shown: ActionsShown,
    _intercept: Subscription,
}

impl Shell {
    pub fn new(paths: ChannelPaths, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = SyncHub::global(cx);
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
        cx.subscribe(&hub, |this: &mut Self, _, acked: &Acked, cx| {
            this.acked(acked, cx)
        })
        .detach();
        cx.subscribe(&hub, |this: &mut Self, _, edges: &AttentionEdges, cx| {
            for edge in &edges.0 {
                if let AttentionEdge::WorktreeRemoved {
                    worktree,
                    branch,
                    pr,
                } = edge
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
        window.focus(&focus, cx);
        let (index, workspace, jobs) = hub.update(cx, |hub, cx| {
            (
                hub.acquire(Topic::Index {}, cx),
                hub.acquire(Topic::Workspace {}, cx),
                hub.acquire(Topic::Jobs {}, cx),
            )
        });
        // Folds changed while chasmd was away are stored once it's back.
        cx.observe(&hub, |this, _, cx| {
            this.resume_checkout(cx);
            this.save_ui_state(cx);
            this.refresh_status(cx);
            cx.notify()
        })
        .detach();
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
        // The sidebar draws the frame again for the peek; the pane
        // doesn't show it.
        let peek = cx.new(|_| HoverPeek::new(hub.clone()));
        // The pane's spinners are kept while the shell is.
        let scope = cx.entity_id();
        cx.on_release(move |_: &mut Self, cx| forget_spin_scope(scope, cx))
            .detach();
        // Typing changes a draft, which only its chat shows.
        cx.observe(&Actions::global(cx), |this, actions, cx| {
            let shown = ActionsShown::of(actions.read(cx));
            if shown != this.actions_shown {
                this.actions_shown = shown;
                cx.notify();
            }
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
            })
        })
        .detach();
        // A key the prefix took doesn't repeat into what has focus now,
        // nor run what it's bound to there. Until it's released, its next
        // press is a repeat.
        let this = cx.entity().downgrade();
        let intercept = cx.intercept_keystrokes(move |event, _, cx| {
            let held = this.upgrade().is_some_and(|this| {
                (this.read(cx).prefix.held.as_ref()).is_some_and(|h| h.is(&event.keystroke.key))
            });
            if held {
                cx.stop_propagation();
            }
        });
        // The layout can turn a bound key into another character (Shift+1
        // into !). Match repeats against the keystroke that ran the action.
        cx.observe_keystrokes(|this, event, window, _| {
            if !this.keys_taken()
                && let Some(Run(prefix::Cmd::Script(_))) = event
                    .action
                    .as_deref()
                    .and_then(|action| action.as_any().downcast_ref::<Run>())
            {
                this.prefix.held = Some(Held::new(&event.keystroke.key, window.modifiers()));
            }
        })
        .detach();
        let prefix_focus = cx.focus_handle();
        // Focus went elsewhere: a click, or the window's own doing.
        cx.on_blur(&prefix_focus, window, |this, _, cx| {
            if this.prefix.disarm().is_some() {
                cx.notify();
            }
        })
        .detach();
        // The desktop's setting moved the window's own buttons.
        let shell = cx.entity().downgrade();
        window
            .observe_button_layout_changed(move |_, cx| {
                let _ = shell.update(cx, |_, cx| cx.notify());
            })
            .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            let was_active = this.window_active;
            this.window_active = window.is_window_active();
            if this.window_active && !was_active {
                this.hub.update(cx, |hub, _| hub.focused());
                // A reset passed while the Mac slept, which the timer's
                // clock didn't count, shows now.
                this.status_reset = None;
                this.refresh_status(cx);
            }
            if !this.window_active {
                // Another app's window may cover the heading without the
                // pointer leaving it.
                this.worktree_hover.update(cx, |h, cx| h.dismiss(false, cx));
                this.cancel_prefix(window, cx);
                this.prefix.held = None;
                this.settle_preview(false);
                cx.stop_active_drag(window);
            }
            cx.notify();
        })
        .detach();
        cx.observe_window_visibility(window, |this, _, window, cx| {
            this.window_visible = crate::dev_control::shown(window);
            // A hidden window may draw no frame to say so.
            this.park_hidden(cx);
            this.sync_jobs_watch(cx);
            cx.notify();
        })
        .detach();
        let crash = crash_banner::CrashNotice::scan(paths.crashes_dir());
        let status_bar = cx.new(StatusBar::new);
        cx.subscribe_in(
            &status_bar,
            window,
            |this: &mut Self, _, e: &status_bar::OpenProcesses, window, cx| {
                this.toggle_processes(e.x, window, cx)
            },
        )
        .detach();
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
        let mut shell = Self {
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
            loaded: false,
            workspace_loaded: false,
            worktree: None,
            recorded: None,
            place: None,
            tab: None,
            slots: HashMap::new(),
            preview: None,
            dividers: split::Dividers::default(),
            loose: None,
            loose_after: Vec::new(),
            showing: None,
            ops: LayoutOps::default(),
            renaming: None,
            loose_chat: None,
            departures: HashMap::new(),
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
            focus,
            new_agent: None,
            worktree_retry: None,
            pending_worktree_forms: HashSet::new(),
            pending_subagent: None,
            pending_turn: None,
            pending_cmd: None,
            pending_cmds: 0,
            base_branches: None,
            dismissed_worktree_forms: HashMap::new(),
            forking: None,
            handing_over: None,
            closed_side_chats: Default::default(),
            browsers: HashMap::new(),
            browser_owner: None,
            browser_divider: Default::default(),
            closing: HashMap::new(),
            opening: None,
            setting_up: None,
            notice: None,
            restarting: false,
            left_stale: None,
            rebasing: HashMap::new(),
            merging: HashMap::new(),
            config_dismissed: config_banner::Dismissed::default(),
            palette_recent: Vec::new(),
            crash,
            keymap: Keymap::default(),
            interaction: Interaction::default(),
            sheet: None,
            background_removals: HashMap::new(),
            pending_sheet: None,
            edit_popup: None,
            #[cfg(test)]
            edited: Vec::new(),
            #[cfg(test)]
            test_editor: None,
            cleanup: None,
            pending_rename: None,
            submitted_titles: HashMap::new(),
            chooser: None,
            history: None,
            settings: None,
            diagnostics: None,
            changes: None,
            hint: None,
            toasts: ToastStack::default(),
            theme_steps: themes::ThemeSteps::default(),
            traversal: None,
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
            sort_choice: None,
            sort_held: None,
            worktree_hover,
            processes: None,
            jobs_watch: chasm_client::JobsWatch::default(),
            told_showing: None,
            ensuring: HashMap::new(),
            orphaned_popups: Vec::new(),
            pending_insert: None,
            folds: Folds::default(),
            text_size: TextSize::default(),
            usage_meters: Default::default(),
            terminal_size: TerminalSize::default(),
            visits: Visits::default(),
            navigation: navigation::Navigation::default(),
            visiting: None,
            recent: None,
            worktree_log: None,
            project_drop: None,
            worktree_drop: None,
            tab_drop: None,
            project_close: None,
            keeping: Vec::new(),
            clicked: None,
            ui_dirty: false,
            display_dirty: false,
            pane_width: chat::PaneWidth::default(),
            tree_share: crate::changes::TreeShare::default(),
            changes_prefs: Default::default(),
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
            refocus: None,
            sidebar: None,
            peekable: Peekable::default(),
            pane_drawn: None,
            pane_replay: replay::ReplayGuard::default(),
            controls: titlebar::Controls::default(),
            sidebar_width: sidebar::WIDTH,
            sidebar_hidden: false,
            main_edge: Rc::default(),
            sidebar_rev: 0,
            status_bar,
            status_reset: None,
            index_seen: (false, 0),
            actions_shown: ActionsShown::of(Actions::global(cx).read(cx)),
            _intercept: intercept,
        };
        // A topic another view holds or that lingers already has its view.
        shell.index_changed(cx);
        shell.workspace_changed(cx);
        shell.jobs_changed(cx);
        shell.sync_jobs_watch(cx);
        shell.updates_changed(cx);
        shell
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

    fn index_changed(&mut self, cx: &mut Context<Self>) {
        let hub = self.hub.read(cx);
        let Some((View::Index(rows), current)) = hub.view(&self.index) else {
            self.sidebar_rev += 1;
            self.refresh_status(cx);
            cx.notify();
            return;
        };
        let snapshot = hub.snapshots(&self.index);
        let model = SidebarModel::build(rows.values());
        // The model keeps only what the app shows or acts on: a change to
        // nothing else, as a terminal's last output time, draws nothing.
        let seen = (current, snapshot);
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
                self.loose?,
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
            self.pending_worktree_forms
                .retain(|&id| match model.agent(id) {
                    Some(agent) => {
                        !agent.archived()
                            && matches!(agent.status, chasm_protocol::SessionStatus::New {})
                    }
                    None => !fresh_snapshot && self.all.agent(id).is_none(),
                });
        }
        // Only a change in a view that carried on shows as one: not the
        // first load, nor a fresh snapshot after a reconnect.
        if self.loaded && !fresh_snapshot && !cx.reduce_motion() {
            crate::status_fade::note_changes(&self.all, &model);
        }
        self.all = Rc::new(model);
        self.model = self.scoped();
        self.jobs_model_changed(cx);
        self.refresh_switcher(cx);
        self.loaded = true;
        // The selection may be a worktree this index no longer lists.
        if self.workspace_loaded {
            self.workspace_changed(cx);
        }
        if let Some(open) = &self.history {
            let model = self.all.clone();
            open.view.update(cx, |view, cx| view.set_model(model, cx));
        }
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
                None => false,
            };
            if gone {
                self.loose = None;
                self.focus_selected = true;
            }
            if let Some((pick, worktree)) = returning
                && self.model.selected_worktree(Some(pick)).as_ref() == Some(&worktree)
            {
                self.returning = Some((pick, worktree));
            }
            self.resume_checkout(cx);
            // A restored session needs no pane to be back, so it is shown;
            // one still archived once nothing is on its way wasn't restored.
            let actions = Actions::global(cx).read(cx);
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
        // The project shown went to another profile: it stops showing.
        if (self.worktree.as_ref()).is_some_and(|w| !self.in_scope(&w.project)) {
            self.workspace_changed(cx);
        }
        self.refresh_status(cx);
        cx.notify();
    }

    /// Brings the bottom bar up to date with the connection, the index and
    /// the worktree shown, and has it draw again if that changed what it
    /// shows. A plan usage window's reset changes it too: it is refreshed
    /// then.
    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        let now_ms = sidebar::now_ms();
        let hub = self.hub.read(cx);
        let daemon = match hub.view(&self.index) {
            Some((View::Index(rows), _)) => match rows.get(&Key::Daemon {}) {
                Some(Row::Daemon(daemon)) => Some(daemon),
                _ => None,
            },
            _ => None,
        };
        let usage = daemon.map_or(&[][..], |d| d.usage.as_slice());
        let worktree = self.selected_worktree();
        let jobs = crate::resources::Latest::get(cx);
        let state = status_bar::derive(&status_bar::Inputs {
            sync: hub.state(),
            channel: self.paths.channel.as_str(),
            model: self.loaded.then_some(&*self.model),
            worktree: worktree.as_ref(),
            usage,
            plugin_problem: daemon.and_then(|d| d.plugin_problem.as_deref()),
            resources: jobs
                .as_deref()
                .map(|s| crate::resources::Latest::memory(cx).status(s.host.pressure)),
            processes_open: self.processes.is_some(),
            usage_meters: self.usage_meters,
            update: crate::updates::Updates::try_global(cx).and_then(|u| u.read(cx).item()),
            now_ms,
        });
        let reset = status_bar::next_reset(usage, now_ms);
        self.status_bar.update(cx, |bar, cx| bar.show(state, cx));
        if self.status_reset.as_ref().map(|(at, _)| *at) != reset {
            self.status_reset = reset.map(|at| {
                let wait = Duration::from_millis(u64::try_from(at - now_ms).unwrap_or(0));
                let task = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| {
                        this.status_reset = None;
                        this.refresh_status(cx);
                    });
                });
                (at, task)
            });
        }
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
    /// itself; none under a sheet or the chooser, History or the changes
    /// panel maximised, only the popup's terminal under the popup, and
    /// none while the window isn't key or is off screen.
    pub(crate) fn visible_leaves(&self) -> Vec<Selection> {
        // The popup shows over History and the changes panel.
        let overlay = match &self.popup {
            _ if self.hides_tabs() => Overlay::Sheet,
            Some(popup) => Overlay::Popup(popup.shown.map(|(id, _)| id)),
            None if self.panes_covered() => Overlay::Sheet,
            None => Overlay::None,
        };
        workspace::visible_leaves(
            self.tab.as_ref().map(|t| &t.window),
            self.loose,
            overlay,
            self.window_active && self.window_visible,
        )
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
        if self.window_visible {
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

    /// What the main area shows.
    fn selected(&self) -> Option<Selection> {
        self.loose.or(self.place.as_ref().map(|p| p.shows))
    }

    /// The worktree the main area is in: a popup shell's, a new agent's.
    fn selected_worktree(&self) -> Option<WorktreeRef> {
        match self.loose {
            Some(loose) => self.model.selected_worktree(Some(loose)),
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
        if let Some(open) = &self.diagnostics {
            let config = self.app_config(cx);
            open.view
                .update(cx, |page, cx| page.set_config(config.as_ref(), cx));
        }
        self.sidebar_rev += 1;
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
            self.model = self.scoped();
        }
        let mut worktree = workspace::selected_worktree(view).cloned();
        let mut recorded = workspace::selected_place(view);
        // A selection in a project another profile took since isn't shown.
        if let Some(w) = &worktree
            && !self.in_scope(&w.project)
        {
            worktree = None;
            recorded = None;
        }
        // One removed since, or by another process, isn't a place: chasmd
        // never forgets a removed worktree's selection or layout.
        let stale = worktree
            .clone()
            .filter(|w| self.loaded && !workspace::listed(&self.model, w));
        if stale.is_some() {
            worktree = None;
            recorded = None;
        }
        let mut place = recorded.clone();
        let mut tab = worktree.as_ref().and_then(|w| {
            let layout = view.layouts.get(w)?;
            Some(split::Tab {
                worktree: w.clone(),
                rev: layout.rev,
                window: layout.window(layout.active?)?.clone(),
            })
        });
        // A pane picked in the tab on screen shows picked at once, not
        // once chasmd's record of it comes back.
        if let (Some(tab), Some(place)) = (&mut tab, &mut place)
            && let Some((window, pane)) = self.ops.selecting_pane(&tab.worktree)
            && tab.window.id == window
            && let Some(binding) = tab.window.root.binding(pane)
        {
            place.pane = pane;
            place.shows = binding.into();
            tab.window.selected = pane;
        }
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
        let idle_stop = sidebar::IdleStop(view.config.as_ref().and_then(|c| c.idle_stop_secs));
        self.usage_meters = (view.config.as_ref())
            .map(|c| c.usage_meters)
            .unwrap_or_default();
        let outside_processes = (view.config.as_ref())
            .map(|c| c.outside_processes)
            .unwrap_or_default();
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
                self.changes_prefs = crate::changes::ChangesPrefs::parse(view.display.as_deref());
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
        let moved = worktree != self.worktree || recorded != self.recorded;
        let left = worktree != self.worktree;
        if reprofiled {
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
            && let Some(w) = &worktree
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
        let shown = self.selected();
        traversal::observe(&mut self.traversal, shown);
        self.settle_preview(true);
        self.workspace_loaded = true;
        self.note_visit();
        self.keep_live_projects(cx);
        self.save_ui_state(cx);
        self.save_display_state(cx);
        if let Some(colors) = terminal_colors {
            chasm_ui::theme::set_terminal_colors(colors, cx);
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
        if cx.try_global::<chasm_terminal_view::TerminalSettings>() != Some(&terminal_settings) {
            cx.set_global(terminal_settings);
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
            self.keymap = Keymap::new(&interaction);
            self.interaction = interaction;
            crate::keymap::apply(&self.keymap, cx);
            self.refresh_palette(cx);
            // The keys the armed prefix waits for may be gone or mean
            // something else now.
            if self.prefix.is_armed() {
                let shell = cx.entity();
                cx.defer(move |cx| {
                    for window in cx.windows() {
                        let shell = shell.clone();
                        window
                            .update(cx, move |_, window, cx| {
                                shell.update(cx, |this, cx| this.cancel_prefix(window, cx));
                            })
                            .ok();
                    }
                });
            }
        }
        if renamed_gone {
            self.renaming = None;
            self.focus_selected = true;
        }
        if rescoped {
            self.jobs_model_changed(cx);
        }
        self.send_layout(cx);
        self.run_pending_jump(cx);
        self.refresh_status(cx);
        self.leave_stale(stale, cx);
        cx.notify();
    }

    /// Moves chasmd's selection off `stale`, a worktree that is no longer
    /// listed, to one that is. Each is tried once, so a refused move
    /// doesn't repeat.
    fn leave_stale(&mut self, stale: Option<WorktreeRef>, cx: &mut Context<Self>) {
        let Some(stale) = stale else {
            return;
        };
        if self.left_stale.as_ref() == Some(&stale) || !self.hub.read(cx).state().can_act() {
            return;
        }
        self.left_stale = Some(stale.clone());
        if let Some(to) = workspace::fallback(&self.model, &stale) {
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
            self.navigation.cancel();
        }
        self.ops.push_with_intent(action, intent);
        self.send_layout(cx);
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
        self.navigation.cancel();
        self.ops.push_showing(action, selection);
        self.send_layout(cx);
    }

    /// Sends the layout edits that can go now, against the current view.
    /// A close goes once the drafts of the agents it closes are saved, so
    /// chasmd discards a blank tab's session only if it holds no draft.
    fn send_layout(&mut self, cx: &mut Context<Self>) {
        let closing = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), true)) => self.ops.closing(view),
            _ => return,
        };
        let actions = Actions::global(cx);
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

    /// Shows an agent or shell: the pane that shows it, else a new tab of
    /// its worktree. One outside every worktree shows by itself.
    fn show(&mut self, selection: Selection, cx: &mut Context<Self>) {
        // A subagent on its way waits for its own session alone, through
        // the profile switch or layout change showing it.
        if (self.pending_subagent.as_ref())
            .is_some_and(|open| selection != Selection::Agent(open.session))
        {
            self.pending_subagent = None;
        }
        if (self.pending_turn).is_some_and(|(session, _)| selection != Selection::Agent(session)) {
            self.pending_turn = None;
        }
        if (self.pending_cmd.as_ref()).is_some_and(|p| selection != Selection::Agent(p.session())) {
            self.pending_cmd = None;
        }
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
        let found = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), _)) => workspace::find(view, selection),
            _ => None,
        };
        // A tab of another profile's project isn't this profile's to show.
        let found = found.filter(|place| self.in_scope(&place.worktree.project));
        if let Some(place) = found {
            // A saved pane can outlive its checkout. Selecting that checkout
            // would send the workspace back to a live fallback instead.
            if self.loaded && !workspace::listed(&self.model, &place.worktree) {
                self.unfold(&place.worktree.project);
                self.show_loose(selection, cx);
                return;
            }
            self.show_place(place, Some(selection), cx);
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
        if !self.hub.read(cx).state().can_act() {
            self.notice = Some(Notice::Failed(
                "Opening it in a tab waits until chasmd is back.".to_owned(),
            ));
            cx.notify();
            return;
        }
        let target = workspace::target(&worktree);
        let action = match selection {
            Selection::Agent(session) => LayoutAction::OpenAgent { target, session },
            Selection::Terminal(_) => LayoutAction::Place {
                target,
                resource: PlaceResource::Existing {
                    binding: selection.binding(),
                },
                at: Placement::NewTab {
                    name: None,
                    activate: true,
                },
            },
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
        }
    }

    /// Shows an agent or shell by itself, outside any tab: no tab can
    /// show it, as when its worktree is gone.
    fn show_loose(&mut self, selection: Selection, cx: &mut Context<Self>) {
        if let Some(project) = self.model.project_of(selection).cloned() {
            self.unfold(&project);
            self.save_ui_state(cx);
        }
        self.notice = None;
        self.showing = Some(selection);
        self.recovery = None;
        self.returning = None;
        self.loose = Some(selection);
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
        self.note_navigation();
        if !self.workspace_loaded || !self.loaded || self.switch_pending() {
            return;
        }
        let (project, worktree, shows) = match self.loose {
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
        match resume {
            Some(Resume::Show(selection)) => self.show(selection, cx),
            Some(Resume::Worktree(worktree)) => self.select_worktree(worktree, cx),
            None => self.hint("That project has nothing to show.", cx),
        }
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
        let Some(worktree) = self.worktree.clone() else {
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
                    self.focus_selected = true;
                }
                self.layout(LayoutAction::SelectTab { target, window: id }, cx);
                cx.notify();
            }
            TabEvent::Close(id, panes) => {
                if self.hub.read(cx).state().can_act() {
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
            TabEvent::NewShell => self.new_shell(worktree, cx),
            TabEvent::TogglePopup => self.toggle_popup(window, cx),
            TabEvent::DragOver(at) => {
                if self.tab_drop != at {
                    self.tab_drop = at;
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

    fn sidebar_event(&mut self, event: SidebarEvent, cx: &mut Context<Self>) {
        match event {
            SidebarEvent::Select(selection) => {
                self.chosen.clear();
                self.show(selection, cx)
            }
            SidebarEvent::Choose(session, how) => self.choose(session, how, cx),
            SidebarEvent::OpenSubagent(open) => self.open_subagent(open, cx),
            SidebarEvent::SelectWorktree(worktree) => self.select_worktree(worktree, cx),
            SidebarEvent::NewAgentIn(worktree) => {
                if self.model.worktree(&worktree).is_some() {
                    self.open_in(worktree, Opens::Agent, cx);
                }
            }
            SidebarEvent::NewShell(worktree) => self.new_shell(worktree, cx),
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
            SidebarEvent::DragOver(at) => self.project_dragged(at, cx),
            SidebarEvent::DropProject(project, fallback) => {
                self.project_dropped(project, fallback, cx)
            }
            SidebarEvent::DragWorktreeOver(at) => {
                if self.worktree_drop != at {
                    self.worktree_drop = at;
                    cx.notify();
                }
            }
            SidebarEvent::DropWorktree(worktree, fallback) => {
                self.worktree_dropped(worktree, fallback, cx)
            }
            SidebarEvent::DragTabOver(at) => {
                if self.tab_drop != at {
                    self.tab_drop = at;
                    cx.notify();
                }
            }
            SidebarEvent::DropTab(worktree, window, fallback) => {
                self.tab_dropped(worktree, window, fallback, cx)
            }
            SidebarEvent::ToggleFocus => self.toggle_focus(cx),
            SidebarEvent::ShowAllProjects => self.set_focused(false, cx),
            SidebarEvent::NewAgent => self.new_agent(cx),
            // It needs the window, so it is taken where it arrives.
            SidebarEvent::OpenProject
            | SidebarEvent::SelectProject(_)
            | SidebarEvent::FlipProject(_)
            | SidebarEvent::Search
            | SidebarEvent::History
            | SidebarEvent::Settings
            | SidebarEvent::OpenChanges(..)
            | SidebarEvent::HideSidebar
            | SidebarEvent::Mention(_)
            | SidebarEvent::MentionWorktree(_)
            | SidebarEvent::ToggleProfileSwitcher => {}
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
                    target => target,
                };
                // The press that opens it closed it.
                if chasm_ui::menu::closed_by(&target, at, cx) {
                    return;
                }
                self.worktree_hover.update(cx, |h, cx| h.dismiss(false, cx));
                self.menus_opened += 1;
                self.menu = Some(OpenMenu {
                    target,
                    at,
                    opened: sidebar::local_now(),
                    key: self.menus_opened,
                    picks: None,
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
        if self.terminal_focused(window, cx) {
            self.step_terminal_size(larger, cx);
        } else {
            self.step_text_size(larger, cx);
        }
    }

    /// [`Self::step_text_size`] for the terminals' size, which the UI's
    /// text size leaves alone.
    fn step_terminal_size(&mut self, larger: Option<bool>, cx: &mut Context<Self>) {
        if !self.workspace_loaded {
            return;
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
            return self.hint(format!("Terminal size {size}pt, the {limit}"), cx);
        };
        if next != self.terminal_size {
            self.terminal_size = next;
            chasm_ui::theme::set_terminal_offset(f32::from(next.offset), cx);
            self.display_dirty = true;
            self.save_display_state(cx);
        }
        self.hint(format!("Terminal size {}pt", next.size()), cx);
    }

    /// ⌘= (`Some(true)`), ⌘- (`Some(false)`) or ⌘0 (`None`): the text
    /// size a step larger, smaller or back at `ui.text_size`, stored, and
    /// said for a moment.
    fn step_text_size(&mut self, larger: Option<bool>, cx: &mut Context<Self>) {
        // Until the workspace is in, neither the size to step from nor the
        // state to keep it in is known.
        if !self.workspace_loaded {
            return;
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
            return self.hint(format!("Text size {percent}%, the {limit}"), cx);
        };
        if next != self.text_size {
            self.text_size = next;
            chasm_ui::theme::set_zoom(next.scale(), cx);
            self.display_dirty = true;
            self.save_display_state(cx);
        }
        self.hint(format!("Text size {}%", next.percent()), cx);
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
        if self.shown_worktree().is_none_or(|w| w.project != project) {
            let busy = (self.all_projects(cx).projects.iter())
                .find(|p| p.group.id == project)
                .and_then(|p| {
                    (p.cards.iter().find(|c| c.tabs))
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
        if self.heading_clicked(project) {
            return;
        }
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
        let Some(blob) =
            (self.folds.patch(current)).and_then(|blob| self.visits.patch(Some(&blob)))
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
        if !self.display_dirty || self.display_sent.is_some() || !self.workspace_loaded {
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
            .and_then(|blob| self.changes_prefs.patch(Some(&blob)))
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
        Actions::global(cx).update(cx, |a, cx| a.focus_act(session, title, op, cx));
    }

    /// Does `op` to each session as one batch, which one undo undoes, and
    /// lets go of the lines chosen.
    fn focus_act_all(&mut self, sessions: Vec<SessionId>, op: FocusOp, cx: &mut Context<Self>) {
        let sessions = (sessions.into_iter())
            .map(|id| (id, sidebar::model::agent_name(self.model.agent(id))))
            .collect();
        self.chosen.clear();
        Actions::global(cx).update(cx, |a, cx| a.focus_group(sessions, op, cx));
    }

    /// Starts a session continuing `session`'s conversation from its reply
    /// `at`, in a new tab beside it, and shows it once chasmd made it.
    /// `chat` shows the reply's fork as pending until chasmd answers.
    pub(super) fn fork(
        &mut self,
        session: SessionId,
        at: ItemId,
        chat: &Entity<ChatView>,
        cx: &mut Context<Self>,
    ) {
        if !self.hub.read(cx).state().can_act() || self.forking.is_some() {
            return;
        }
        self.notice = None;
        chat.update(cx, |chat, cx| chat.set_forking(Some(at.clone()), cx));
        let action = Action::ForkSession { session, at };
        let id = self.act_then(action, cx, Self::forked);
        self.forking = Some((id, chat.downgrade()));
        cx.notify();
    }

    /// Starts an agent of `to` that carries on `session`'s conversation,
    /// in a new tab beside it, and shows it once chasmd made it.
    fn hand_over(&mut self, session: SessionId, to: Harness, cx: &mut Context<Self>) {
        if !self.hub.read(cx).state().can_act() || self.handing_over.is_some() {
            return;
        }
        self.notice = None;
        let action = Action::HandOver { session, to };
        self.handing_over = Some(self.act_then(action, cx, Self::handed_over));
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
        if !self.hub.read(cx).state().can_act() {
            return;
        }
        // A page or a loose session can cover even the selected worktree.
        let select = self.page_open() || self.shown_worktree() != Some(&worktree);
        self.layout_with_intent(
            LayoutAction::Place {
                target: workspace::target(&worktree),
                resource: PlaceResource::Agent {
                    cwd: None,
                    harness: self.new_harness(Some(&worktree.project)),
                    ask_approvals: false,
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
        if !self.hub.read(cx).state().can_act() || self.new_agent.is_some() || self.modal_open() {
            return;
        }
        let worktree = match &self.loose {
            Some(_) => None,
            None => self
                .worktree
                .clone()
                .filter(|w| self.listed_in_sidebar(w, cx))
                .or_else(|| {
                    let target = self.sidebar_agent_target(None, intent, cx)?;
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
        let Some(target) = self.sidebar_agent_target(self.selected(), intent, cx) else {
            self.notice = Some(Notice::Failed("No project to start an agent in.".into()));
            cx.notify();
            return;
        };
        let action = Action::NewSession {
            parent: None,
            cwd: target.cwd,
            harness: self.new_harness(target.project.as_ref()),
            resume: None,
            fork: false,
            ask_approvals: false,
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
        intent: AgentIntent,
        cx: &App,
    ) -> Option<sidebar::model::Target> {
        let focus = self.all_projects(cx);
        let listed =
            |p: &sidebar::model::ProjectGroup| focus.projects.iter().any(|f| f.group.id == p.id);
        if intent == AgentIntent::Chat {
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
    fn new_harness(&self, project: Option<&ProjectId>) -> Harness {
        crate::harness::default_for(&self.model, project)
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
        self.show(Selection::Agent(session), cx);
        self.open_pending_subagent(cx);
        cx.notify();
    }

    /// Shows the session `mention` names, scrolled to the turn it names.
    fn show_mentioned(&mut self, mention: chasm_model::SessionMention, cx: &mut Context<Self>) {
        self.pending_turn = mention.turn.map(|turn| (mention.session, turn));
        self.show(Selection::Agent(mention.session), cx);
        self.open_pending_turn(cx);
        cx.notify();
    }

    fn open_pending_turn(&mut self, cx: &mut Context<Self>) {
        let Some((session, turn)) = self.pending_turn else {
            return;
        };
        if self.panes_covered() || self.selected() != Some(Selection::Agent(session)) {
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
        if self.panes_covered() || self.selected() != Some(Selection::Agent(open.session)) {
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

    fn new_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_worktree(window, cx);
    }

    /// Starts an agent in a new worktree: the composer of a blank session
    /// takes the branch and base, the one ⌘N starts if none is shown.
    pub(super) fn start_worktree(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.commit_rename(cx);
        if self.modal_open() || !self.hub.read(cx).state().can_act() {
            return;
        }
        let in_view = (self.selected_worktree().map(|w| w.project))
            .and_then(|id| self.model.projects.iter().find(|p| p.id == id));
        if let Some(no_git) = in_view.and_then(|p| p.no_git()) {
            self.notice = Some(Notice::Failed(format!("{no_git}.")));
            cx.notify();
            return;
        }
        let Some(_) = in_view.or_else(|| self.model.new_worktree_project(self.selected())) else {
            self.notice = Some(Notice::Failed("No project to create a worktree in.".into()));
            cx.notify();
            return;
        };
        if let Some(chat) = self.selected_chat().cloned()
            && chat.update(cx, |chat, cx| chat.toggle_new_worktree(cx))
        {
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
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let worktree = view.read(cx).worktree().clone();
        let shown = self
            .sheet
            .as_ref()
            .is_some_and(|(v, _)| v.entity_id() == view.entity_id());
        match event {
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
                    None => self.toast(format!("{merged}Removed {name}"), restore, cx),
                }
            }
            RemoveEvent::Merged { worktree, text } => self.toast(
                text.clone(),
                Some(ToastAction::Remove(worktree.clone())),
                cx,
            ),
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
            return;
        }
        let sheet: (gpui::AnyView, Subscription) = match pending {
            PendingSheet::Remove { worktree, merge } => {
                if self.show_background_removal(&worktree, window, cx) {
                    return;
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
                let view =
                    cx.new(|cx| RemoveWorktree::new(worktree, name, titles, merge, window, cx));
                let sub = cx.subscribe_in(&view, window, Self::remove_event);
                (view.into(), sub)
            }
            PendingSheet::DeleteHistory(hit) => {
                let view = cx.new(|cx| DeleteHistory::new(*hit, window, cx));
                let sub = cx.subscribe_in(&view, window, |this, _, e: &DeleteEvent, _, cx| {
                    if let DeleteEvent::Deleted { harness, native_id } = e
                        && let Some(open) = &this.history
                    {
                        open.view
                            .update(cx, |h, cx| h.forget(*harness, native_id, cx));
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
                let view = cx.new(|cx| CloseProject::new(name, ends, window, cx));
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
                        let view = cx.new(|cx| Cleanup::new(scope, names, window, cx));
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
            pending @ (PendingSheet::RecentlyRemoved(_) | PendingSheet::Recover(..)) => {
                let (project, hit) = match pending {
                    PendingSheet::RecentlyRemoved(project) => (project, None),
                    PendingSheet::Recover(project, hit) => (project, Some(hit)),
                    _ => unreachable!(),
                };
                let name = self
                    .all
                    .projects
                    .iter()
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
        // A loose start takes its result in agent_started.
        let dismissed = if matches!(self.new_agent, Some((id, ..)) if id == acked.id) {
            None
        } else {
            self.dismissed_worktree_forms.remove(&acked.id)
        };
        let before_loose = self.loose_after.contains(&acked.id);
        let picking = |this: &Self| {
            let tab = this.tab.as_ref()?;
            this.ops.selecting_pane(&tab.worktree)
        };
        let picked = picking(self);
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
        if picking(self) != picked {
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
            match outcome {
                Outcome::Done => {}
                Outcome::OpenWorktreeForm(session) => {
                    if dismissed.is_none_or(|sessions| !sessions.contains(&session)) {
                        self.pending_worktree_forms.insert(session);
                    }
                }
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
                self.hide_popup(cx);
                self.notice = Some(Notice::Failed(format!(
                    "No popup shell: {}",
                    describe(reason)
                )));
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
                self.open_in(worktree, opens, cx);
            }
            ActResult::Done { .. } => {}
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "Couldn't open the project: {}",
                    describe(reason)
                )));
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
            } => self.show(Selection::Agent(*session), cx),
            ActResult::Done { .. } => {}
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "Couldn't hand over: {}",
                    describe(reason)
                )));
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
            } => self.show(Selection::Agent(*session), cx),
            ActResult::Done { .. } => {}
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "Couldn't fork: {}",
                    describe(reason)
                )));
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
                self.show(Selection::Agent(*session), cx);
            }
            ActResult::Done { .. } => {}
            ActResult::Rejected {
                reason: Rejection::ProfileRequired { path },
            } if self.asks_place(path) => {
                let retry = profiles::Retry::Act(Box::new(action), intent);
                self.unplaced = Some(profiles::Unplaced::new(path.clone(), retry));
            }
            ActResult::Rejected { reason } => {
                self.notice = Some(Notice::Failed(format!(
                    "No new agent: {}",
                    describe(reason)
                )));
            }
        }
        if let Some(retry) = self.worktree_retry.take() {
            self.start_agent(*retry, AgentIntent::NewWorktree, cx);
        }
        cx.notify();
    }

    /// Opens a view of terminal `id`'s run `run`. A popup's view is
    /// followed so the popup ends when its shell does.
    fn mount(
        &mut self,
        id: TerminalId,
        run: RunSeq,
        popup: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.paths.clone();
        let router = Self::link_router(id, cx);
        let pane = cx.new(|cx| {
            let mut pane = TerminalPane::open(paths, id, run, window, cx);
            pane.set_padding(terminal_padding(), cx);
            pane.set_link_router(router, cx);
            // A split pane's own line says it ended, and how to go on.
            if !popup {
                pane.hide_exit_notice();
            }
            pane
        });
        let events = cx.subscribe_in(
            &pane,
            window,
            move |this, _, event, window, cx| match event {
                // The shim keeps a hidden view the owner until another takes
                // over, so only the shell on screen may set the clipboard.
                TerminalPaneEvent::Clipboard(text) => {
                    if this.shown_terminal() == Some(id) {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    }
                }
                // The `Index` row's counters mark the shell, whether or not
                // a view hears the bell.
                TerminalPaneEvent::Bell | TerminalPaneEvent::Notify { .. } => {}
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
                            selection: *selection,
                        },
                        at: *at,
                        opened: sidebar::local_now(),
                        key: this.menus_opened,
                        picks: None,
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

    /// Gives focus to the selection once, when its view exists.
    fn focus_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The popup and the armed prefix keep focus until they're done.
        if self.holds_focus() {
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
        if let Some(open) = &self.settings {
            self.focus_selected = false;
            let handle = open.view.focus_handle(cx);
            return window.focus(&handle, cx);
        }
        let handle = match self.selected() {
            Some(Selection::Terminal(id)) => match self.terminals.get(&id) {
                Some(mounted) => mounted.pane.focus_handle(cx),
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

    /// Whether a sheet, the popup or the chooser is open. Each takes the
    /// keys and the pointer, so nothing that opens another of them, or
    /// starts a rename, runs meanwhile.
    fn modal_open(&self) -> bool {
        self.sheet.is_some() || self.popup.is_some() || self.chooser.is_some()
    }

    /// Whether the keys go to an overlay's own input: [`Self::modal_open`],
    /// or a name being edited in place. The keymap's commands don't run
    /// then, and neither does a popup or the switcher open.
    fn keys_taken(&self) -> bool {
        self.modal_open() || self.renaming.is_some()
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
    /// the resource popover.
    fn holds_focus(&self) -> bool {
        self.overlays_panes()
            || self.prefix.is_armed()
            || self.menu.is_some()
            || self.processes.is_some()
    }

    /// Whether the prefix can't be armed now: a sheet, the chooser, a name
    /// being edited, a menu or the processes overlay has the keys, or it
    /// is armed already. The popup doesn't prevent it, as the prefix works
    /// in it.
    fn prefix_blocked(&self) -> bool {
        self.sheet.is_some()
            || self.chooser.is_some()
            || self.renaming.is_some()
            || self.prefix.is_armed()
            || self.menu.is_some()
            || self.processes.is_some()
    }

    /// Whether the sidebar's hover cards and the peek must stay hidden:
    /// [`Self::covered`], or the chooser.
    fn sidebar_covered(&self) -> bool {
        self.covered() || self.chooser.is_some()
    }

    /// Whether an overlay covers the window and takes the pointer. The
    /// chooser isn't counted: see [`Self::sidebar_covered`].
    fn covered(&self) -> bool {
        self.processes.is_some()
            || self.sheet.is_some()
            || self.popup.is_some()
            || self.prefix.is_armed()
            || self.renaming.is_some()
            || self.menu.is_some()
            || self.switcher.is_some()
    }

    /// Starts the app again, for a newer chasmd that refused this one, once
    /// the drafts allow ([`Actions::may_restart`]), and quits once the new
    /// process runs.
    fn restart(&mut self, cx: &mut Context<Self>) {
        if cfg!(windows)
            || self.restarting
            || !Actions::global(cx).update(cx, |a, cx| a.may_restart(cx))
        {
            return;
        }
        self.restarting = true;
        cx.notify();
        // The new app opens its window where this one is.
        crate::window_state::flush(cx);
        let started = cx.background_spawn(async { crate::relaunch::spawn() });
        cx.spawn(async move |this, cx| {
            let started = started.await;
            this.update(cx, |this, cx| match started {
                Ok(()) => crate::dev_control::quit(cx),
                Err(err) => {
                    this.restarting = false;
                    this.notice = Some(Notice::Failed(format!(
                        "Couldn't restart Chasm ({err:#}). Quit it and open it again."
                    )));
                    cx.notify();
                }
            })
        })
        .detach();
    }

    /// The banner's Restart Chasm button, with its key when the keymap
    /// leaves it free.
    fn restart_button(&self, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let label = if self.restarting {
            "Restarting…"
        } else {
            "Restart Chasm"
        };
        button("restart", label)
            .debug_selector(|| "restart-app".to_owned())
            .flex()
            .items_center()
            .gap(style::space::S6)
            .border_color(style::accent())
            .children(
                crate::keymap::restart_shortcut(cx)
                    .map(|key| chat::ui::kbd(key, chat::ui::Cap::Outline)),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.restart(cx)))
    }

    fn banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let held = self.actions_shown.close_held.clone();
        let notice = (self.notice.clone())
            .or_else(|| (self.actions_shown.notice.clone()).map(Notice::Failed));
        if held.is_none()
            && let Some(notice) = notice
        {
            let tone = style::fail();
            let action = match &notice {
                Notice::Failed(_) => None,
                Notice::RebaseStopped { worktree, .. } => {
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
            };
            return Some(
                strip(tone, notice.into_text(), None, cx)
                    .children(action)
                    .children(self.diagnose_button("diagnose", cx))
                    .child(button("dismiss-notice", "Dismiss").on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            if this.notice.take().is_none() {
                                Actions::global(cx).update(cx, |a, cx| a.dismiss_focus_notice(cx));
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
        let state = self.hub.read(cx).state();
        let failed = match &self.model.daemon {
            Some(DaemonPhase::Failed { errors }) => Some(errors.join("; ")),
            _ => None,
        };
        let (tone, message, retry) = match state.conn() {
            ConnState::Ready if failed.is_some() => (
                style::fail(),
                format!(
                    "chasmd hit errors and takes no actions until it is restarted (`chasm ctl \
                     restart`): {}",
                    failed.unwrap_or_default()
                ),
                false,
            ),
            ConnState::Ready if state.daemon_ready() => {
                return match held {
                    Some(held) => Some(strip(style::wait(), held, None, cx).into_any_element()),
                    // The settings page lists the file's problems itself.
                    None if self.settings.is_some() || self.diagnostics.is_some() => None,
                    None => self.config_banner(cx),
                };
            }
            ConnState::Ready => {
                let progress = match &self.model.daemon {
                    Some(DaemonPhase::Recovering { done, total }) if *total > 0 => {
                        format!(" ({done}/{total})")
                    }
                    _ => String::new(),
                };
                (
                    style::wait(),
                    format!("chasmd is recovering sessions{progress}. Read-only until it is done."),
                    false,
                )
            }
            ConnState::Incompatible(reason @ Incompatible::Refused(Refusal::UiLocked {})) => {
                (style::wait(), refusal_text(reason), true)
            }
            ConnState::Incompatible(reason) if superseded(reason) => {
                let message = held.unwrap_or_else(|| refusal_text(reason));
                return Some(
                    strip(style::accent(), message, None, cx)
                        .children(self.diagnose_button("diagnose", cx))
                        .child(self.restart_button(cx))
                        .into_any_element(),
                );
            }
            ConnState::Incompatible(reason) => (style::fail(), refusal_text(reason), true),
            ConnState::Synchronizing => (style::muted(), "Syncing with chasmd…".to_owned(), false),
            ConnState::CrashLoop { .. } => (
                style::fail(),
                "chasmd keeps exiting, so Chasm stopped starting it. Fix the cause, then Retry."
                    .to_owned(),
                true,
            ),
            _ if !state.welcomed() && state.error().is_none() => {
                (style::muted(), "Connecting to chasmd…".to_owned(), false)
            }
            _ if state.welcomed() => (
                style::wait(),
                "Lost connection to chasmd. Reconnecting; open shells keep working, but agents, \
                 and creating or closing shells, wait until it is back."
                    .to_owned(),
                state.error().is_some(),
            ),
            _ => (
                style::fail(),
                "Cannot connect to chasmd. Retrying.".to_owned(),
                true,
            ),
        };
        let detail = match state.conn() {
            ConnState::CrashLoop { detail } if !detail.is_empty() => {
                Some(SharedString::from(detail.clone()))
            }
            _ => state.error().map(|e| SharedString::from(e.to_owned())),
        };
        // The held close's notice keeps the connection's Retry, which a
        // save may need first.
        let (tone, message) = match held {
            Some(held) => (style::wait(), held),
            None => (tone, message),
        };
        Some(
            strip(
                tone,
                message,
                detail.map(|d| {
                    chasm_ui::selectable::SelectableText::new("banner-detail-text", d)
                        .into_any_element()
                }),
                cx,
            )
            .when(
                retry
                    || matches!(state.conn(), ConnState::Disconnected)
                    || matches!(state.conn(), ConnState::Ready)
                        && matches!(self.model.daemon, Some(DaemonPhase::Failed { .. }))
                    || state.welcomed()
                        && !matches!(state.conn(), ConnState::Ready | ConnState::Synchronizing),
                |d| d.children(self.diagnose_button("diagnose", cx)),
            )
            .children(retry.then(|| {
                button("retry", "Retry").on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.hub.update(cx, |hub, cx| hub.retry(cx))
                }))
            }))
            .into_any_element(),
        )
    }

    /// The main area, with the changes panel at its right when it shows.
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
                .child(div().flex_1().min_h_0().child(changes.clone()));
        }
        let main = self.main_area(window, cx);
        let Some(changes) = self.shown_changes() else {
            return main;
        };
        div().flex_1().min_w_0().h_full().flex().child(main).child(
            div()
                .flex_none()
                .w(relative(0.45))
                .min_w(style::r(320.))
                .h_full()
                .flex()
                .flex_col()
                .border_l_1()
                .border_color(style::border())
                .children(self.changes_title_row())
                .child(div().flex_1().min_h_0().child(changes.clone())),
        )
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
        let worktree = self
            .worktree
            .clone()
            .filter(|_| self.loose.is_none())
            .filter(|w| self.tab.is_some() || self.listed_in_sidebar(w, cx));
        let area = match &worktree {
            Some(w) => area.child(self.tab_strip(w, window, cx)),
            None => area.children(self.title_row(cx)),
        };
        let area = area
            .children(self.crash_banner(cx))
            .children(self.banner(cx))
            .child(edge(self.main_edge.clone()));
        if let Some(loose) = self.loose {
            return area
                .child(self.loose_leaf(loose, cx))
                .children(self.checkout_notice(cx));
        }
        let Some(worktree) = worktree else {
            if self.workspace_loaded && self.loose.is_none() {
                return area.child(self.nothing_open(cx));
            }
            let text = if self.workspace_loaded {
                "Select a worktree, an agent or a shell"
            } else {
                "Loading…"
            };
            return area.child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(placeholder(text))
                    // With no tab strip, the top row is the title bar.
                    .child(
                        self.drag
                            .area("empty-title-space")
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(px(titlebar::ROW_HEIGHT)),
                    ),
            );
        };
        match &self.tab {
            Some(tab) => area.child(self.render_tab(tab, cx)),
            None => area.child(self.empty_worktree(&worktree, cx)),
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
                .map(|layout| workspace::tabs(layout, &self.model, |id| self.mark(id))),
            _ => None,
        };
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
                worktree: worktree.clone(),
                tabs: tabs.unwrap_or_default(),
                // A drag let go anywhere takes its indicator with it.
                drop: self.tab_drop.clone().filter(|_| cx.has_active_drag()),
                shell_target: crate::dev_control::targets_enabled()
                    .then(|| format!("new-shell-{}", crate::paths::basename(&worktree.path))),
                can_act: self.hub.read(cx).state().can_act(),
                renaming,
                popup,
                drag: self.drag.clone(),
                lead: self.title_lead(cx),
                trail: self.main_trail().map(IntoElement::into_any_element),
                title_bar: self.strip_is_title_bar(),
            },
            move |event, window, cx| {
                let _ = this.update(cx, |this, cx| this.tab_event(event, window, cx));
            },
        )
    }

    /// Whether the sidebar lists `worktree`'s project. A selection of one
    /// it doesn't is not shown and nothing acts on it.
    fn listed_in_sidebar(&self, worktree: &WorktreeRef, cx: &App) -> bool {
        !self.workspace_loaded
            || !self.loaded
            || workspace::in_sidebar(&self.all_projects(cx), worktree)
    }

    /// What the main area says when the sidebar lists nothing selected:
    /// a way to open a project, or to start in Home.
    fn nothing_open(&self, cx: &mut Context<Self>) -> Div {
        let can_act = self.hub.read(cx).state().can_act();
        let home = (self.model.projects.iter())
            .find(|p| p.kind == ProjectKind::Home)
            .and_then(|p| {
                self.main_worktree(&p.id).or_else(|| {
                    Some(WorktreeRef {
                        project: p.id.clone(),
                        path: p.worktrees.first()?.path.clone(),
                    })
                })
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
                            .child("Open a project"),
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
                        button(
                            "empty-open-project",
                            match self.keymap.shortcut(prefix::Cmd::NewShellIn) {
                                Some(key) => format!("Open project… {key}"),
                                None => "Open project…".to_owned(),
                            },
                        )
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
            .child(
                self.drag
                    .area("empty-title-space")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(titlebar::ROW_HEIGHT)),
            )
    }

    /// A worktree without tabs offers to open one, says where its branch
    /// stands and what it has of its own, and offers to remove it.
    fn empty_worktree(&self, worktree: &WorktreeRef, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let can_act = self.hub.read(cx).state().can_act();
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
            .child(actions)
            .children(self.worktree_commits(worktree))
            .children(self.recent_sessions(worktree, cx));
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
        .child("read-only")
}

/// A line across the window's top, about the connection or a failure.
/// Its text and the buttons added after it share a centre line; the dot
/// sits beside the text's first line.
fn strip(
    tone: gpui::Rgba,
    message: String,
    detail: Option<gpui::AnyElement>,
    cx: &App,
) -> gpui::Stateful<Div> {
    div()
        .id("banner")
        .flex_none()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py_2()
        .bg(style::panel2())
        .border_b_1()
        .border_color(style::border())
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
        )
}

fn button(id: &'static str, label: impl Into<SharedString>) -> gpui::Stateful<Div> {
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

/// The window's root view: the [`Shell`]'s frame, which holds its own
/// pane as a cached view. GPUI renders the root on every frame, so a frame
/// drawn for something outside the pane, as a spinner's tick or the
/// sidebar's scroll, renders this and the frame but not the pane.
pub struct Root {
    shell: Entity<Shell>,
}

impl Root {
    pub fn new(paths: ChannelPaths, window: &mut Window, cx: &mut Context<Self>) -> Self {
        chasm_ui::theme::sync_window(window, cx);
        cx.observe_window_appearance(window, |_, window, cx| {
            chasm_ui::theme::sync_window(window, cx);
        })
        .detach();
        let shell = cx.new(|cx| Shell::new(paths, window, cx));
        Self { shell }
    }

    pub fn shell(&self) -> &Entity<Shell> {
        &self.shell
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Before anything lays out: the tokens, in rems, follow it.
        window.set_rem_size(chasm_ui::theme::rem(cx));
        self.shell.update(cx, |shell, cx| shell.frame(window, cx))
    }
}

/// What the pane shows that can change without the shell being notified
/// for the frame drawing it: changes made while drawing, as reconciling
/// the shell or moving focus, take effect for the next frame only. The
/// pane draws from its cache only while this is as it was last rendered.
#[derive(PartialEq)]
struct PaneStamp {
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
    changes: Option<EntityId>,
    renaming: Option<EntityId>,
    /// The window's controls the main area's top row holds, while the
    /// sidebar is hidden.
    lead: Option<titlebar::Controls>,
    /// The past sessions a worktree without tabs lists: whose, and how
    /// many.
    recent: Option<(ProjectId, Option<String>, usize)>,
    /// Whose log a worktree without tabs shows, and whether it is read.
    worktree_log: Option<(WorktreeRef, bool)>,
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
            recent: self.recent.as_ref().map(projects::Recent::stamp),
            worktree_log: self.worktree_log.as_ref().map(worktree_log::Shown::stamp),
            changes: self.shown_changes().map(|v| v.entity_id()),
            renaming: self.renaming.as_ref().map(|r| r.editor.entity_id()),
            lead: self.sidebar_hidden.then_some(self.controls),
        }
    }

    /// The window's frame: the sidebar, the pane, the spinners' layer and
    /// what covers them, after bringing the shell up to date with the
    /// window.
    fn frame(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        self.open_pending_sheet(window, cx);
        self.open_edit_popup(window, cx);
        self.ask_place(window, cx);
        self.sync_showing(cx);
        #[cfg(test)]
        tests::FRAMES.with(|n| n.set(n.get() + 1));
        // A popup that ended gives input back to the chat in this frame.
        self.reconcile_popup(window, cx);
        self.settle_preview(cx.has_active_drag());
        self.reconcile_panes(window, cx);
        self.open_pending_worktree_form(cx);
        self.open_pending_subagent(cx);
        self.open_pending_turn(cx);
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
        self.focus_selection(window, cx);
        let selected = self.selected();
        let state = self.hub.read(cx).state();
        let connection = state.connected().then(|| state.connection());
        self.controls = titlebar::Controls::for_window(window, cx);
        self.sidebar_width = if self.sidebar_hidden {
            0.
        } else {
            sidebar::width(
                window.rem_size() / chasm_ui::tokens::REM,
                f32::from(window.viewport_size().width),
            )
        };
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
            id.filter(|&id| selected != Some(Selection::Agent(id)) && self.peekable(id, cx))
        });
        self.peek.update(cx, |peek, _| {
            peek.reconcile(now, |id| peekable.contains(&Some(id)))
        });
        self.reconcile_resources(window, cx);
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
            cx.notify();
        }
        let menu = (self.menu.as_ref())
            .zip(items.filter(|_| still))
            .map(|(open, items)| self.menu_overlay(open, items, cx));
        let (sidebar, spinners) = self.sidebar_child(window, cx);
        let resources = self.resource_overlays(window, cx);
        let chats = self.visible_chats();
        self.show_chat_ink(&chats, cx);
        self.aim_changes(cx);
        let stamp = self.pane_stamp(window, cx);
        // A pane showing more than one chat or terminal isn't cached
        // itself: a cached view that renders again renders every cached
        // view inside it again, so typing in one chat, or one busy
        // terminal, would draw the others again. They keep their own
        // caches. A pane not yet rendered has no cache to replay.
        let leaves = self.visible_terminals().len() + chats.len();
        let cached = leaves < 2 && self.pane_drawn.as_ref().is_none_or(|drawn| *drawn == stamp);
        self.pane_replay.frame(cached);
        let pane = if cached {
            let mut style = div().flex_1().min_w_0().h_full();
            cx.entity().cached(style.style().clone()).into_any_element()
        } else {
            cx.entity().into_any_element()
        };
        let toasts = self.toast_stack(window, cx);
        let (pane, toasts) = self.browser_split(pane, toasts, !resources.is_empty(), cx);
        let menu_commands = !self.overlays_panes() && !self.prefix.is_armed();
        self.drag
            .follow(div())
            .key_context("Shell")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ArmPrefix, window, cx| this.arm_prefix(window, cx)))
            .on_action(cx.listener(|this, Run(cmd): &Run, window, cx| {
                // Where no page shows to annotate its key does nothing,
                // and goes on to the focused page or field.
                if *cmd == prefix::Cmd::AnnotatePage && !this.annotate_key_applies(cx) {
                    return cx.propagate();
                }
                this.run(*cmd, window, cx)
            }))
            // The menu bar's commands, which dim while an overlay holds
            // the keys, and its session's without a session shown.
            .when(menu_commands, |el| {
                el.on_action(cx.listener(|this, Command(cmd): &Command, window, cx| {
                    this.run(*cmd, window, cx)
                }))
            })
            // The undo key past every field that keeps it: the newest
            // undo a toast offers.
            .when(menu_commands, |el| {
                el.on_action(cx.listener(|this, _: &chasm_editor::Undo, _, cx| {
                    if !this.undo_latest(cx) {
                        cx.propagate();
                    }
                }))
            })
            .when(menu_commands && self.shown_agent().is_ok(), |el| {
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
                    let file = crate::file_actions::FileTarget::linked(None, &asked.path, None);
                    let asked = crate::file_actions::FileMenuRequested { file, at: asked.at };
                    this.open_file_menu(&asked, cx);
                }),
            )
            .on_action(
                cx.listener(|this, show: &crate::chat::ShowMentionedSession, _, cx| {
                    this.show_mentioned(show.0, cx);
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
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                    this.release_drag(event.position, cx);
                    this.release_browser_divider(event, cx);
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
            .on_key_down(cx.listener(Self::unclaimed_esc))
            .on_action(|_: &Quit, window, cx| crate::app_window::quit(window, cx))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(style::bg())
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
                    .children(toasts),
            )
            .child(self.status_bar.clone().cached(StatusBar::frame()))
            .child(spinners)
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
            .children(titlebar::resize_handles(window))
            .child(
                div()
                    .absolute()
                    .size_0()
                    .track_focus(&self.prefix.focus)
                    .key_context(prefix::KEY_CONTEXT)
                    .on_key_down(cx.listener(Self::prefix_key)),
            )
    }
}

impl Shell {
    /// Has the spinners' layer draw the ink of `shown`, the chats on
    /// screen, each painted in its own scope, and of the sidebar while it
    /// shows, and forgets what hidden chats and a hidden sidebar last
    /// painted: the layer would go on turning it where they were.
    fn show_chat_ink(&mut self, shown: &[EntityId], cx: &mut Context<Self>) {
        let mounted = (self.slots.values().filter_map(|slot| slot.chat.as_ref()))
            .chain(self.loose_chat.as_ref())
            .map(Entity::entity_id);
        for hidden in mounted.filter(|id| !shown.contains(id)) {
            forget_spin_scope(hidden, cx);
        }
        if let Some((sidebar, spinners)) = &self.sidebar {
            let sidebar = sidebar.entity_id();
            if self.sidebar_hidden {
                forget_spin_scope(sidebar, cx);
            }
            let scopes = (!self.sidebar_hidden)
                .then_some(sidebar)
                .into_iter()
                .chain([cx.entity_id()])
                .chain(shown.iter().copied())
                .collect();
            spinners.update(cx, |spinners, _| spinners.set_scopes(scopes));
        }
    }
}

/// An element of no height that keeps where it was last painted in
/// `cell`: the top edge of what follows it, across its parent's width.
pub(crate) fn edge(cell: Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>) -> impl IntoElement {
    gpui::canvas(move |bounds, _, _| cell.set(Some(bounds)), |_, _, _, _| {})
        .w_full()
        .h_0()
}

impl Render for Shell {
    /// The pane, which [`Root`] holds as a cached view: it renders when
    /// the shell or a view in the pane was notified.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        tests::PANES.with(|n| n.set(n.get() + 1));
        self.want_recent(cx);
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
        use crate::notifications::Notifier;
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use crate::sidebar::model::tests::{id, session};
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_ui::notify::{self, Tag};

        let (shell, cx) = mount(cx);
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
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| Notifier::enabled(cx)), Some(false));
        cx.cx.update(Notifier::toggle);
        cx.run_until_parked();
        cx.cx.simulate_prompt_answer("Turn On");
        cx.run_until_parked();
        assert!(cx.update(|_, cx| notify::opted_in(cx)));
        cx.deactivate_window();
        cx.run_until_parked();
        let click = |cx: &mut VisualTestContext, channel: &str, n| {
            let tag = Tag::new(channel, id(n).to_string()).unwrap();
            cx.cx
                .update(|cx| Notifier::on_click(tag, Some("token".into()), cx));
            cx.run_until_parked();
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

    /// With the window closed the notifier lets go of it, and a banner
    /// click opens a new window and shows its agent there.
    #[gpui::test]
    fn a_banner_click_with_no_window_opens_one_at_its_agent(cx: &mut gpui::TestAppContext) {
        use super::{Root, Selection};
        use crate::notifications::Notifier;
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use crate::sidebar::model::tests::{id, session};
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_ui::notify::{self, Tag};
        use gpui::AppContext as _;

        let (_, vcx) = mount(cx);
        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test").unwrap(), dir.path(), 0);
        let root = vcx.update(|window, cx| {
            let served = notify::Status::Authorized {
                alerts: true,
                badges: false,
            };
            notify::init_for_tests(cx, served);
            Notifier::init(&paths, cx);
            window.window_handle().downcast::<Root>().unwrap()
        });
        vcx.cx.update(|cx| {
            Notifier::attach(root, cx);
            let paths = paths.clone();
            crate::app_window::init(
                move |cx| {
                    let paths = paths.clone();
                    let window = cx.open_window(Default::default(), |window, cx| {
                        cx.new(|cx| Root::new(paths, window, cx))
                    })?;
                    Notifier::attach(window, cx);
                    Ok(window)
                },
                cx,
            );
        });
        let hub = vcx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events(vcx, 0, vec![]);
        hub.update(vcx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            let rows =
                [1, 2].map(|n| session(n, "/w", None, chasm_protocol::SessionStatus::New {}));
            hub.apply_events(index_events(handle, true, 0, rows.into()), cx);
            hub.apply_events(workspace, cx);
        });
        vcx.run_until_parked();
        #[cfg(target_os = "linux")]
        {
            vcx.cx.update(Notifier::toggle);
            vcx.run_until_parked();
            vcx.cx.simulate_prompt_answer("Turn On");
            vcx.run_until_parked();
        }

        vcx.update(|window, _| window.remove_window());
        cx.run_until_parked();
        assert!(cx.update(|cx| crate::app_window::current(cx)).is_none());

        let tag = Tag::new("test", id(2).to_string()).unwrap();
        cx.update(|cx| Notifier::on_click(tag, None, cx));
        cx.run_until_parked();
        let reopened = cx
            .update(|cx| crate::app_window::current(cx))
            .expect("a window opened");
        assert_ne!(reopened, root);
        let selected = reopened
            .update(cx, |root, _, cx| root.shell().read(cx).selected())
            .unwrap();
        assert_eq!(selected, Some(Selection::Agent(id(2))));
    }

    /// An agent asking something the user has looked at leaves the Dock
    /// alone, even after the user looks away, until it asks something new.
    /// Showing it in a window without focus isn't looking.
    #[gpui::test]
    fn the_dock_leaves_out_what_the_user_has_looked_at(cx: &mut gpui::TestAppContext) {
        use super::Selection;
        use crate::notifications::Notifier;
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use crate::sidebar::model::tests::{id, session};
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_protocol::{AttentionReason, EffectiveAttention, SessionStatus};

        let (shell, cx) = mount(cx);
        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test").unwrap(), dir.path(), 0);
        let root = cx.update(|window, cx| {
            let status = chasm_ui::notify::Status::Unavailable;
            chasm_ui::notify::init_for_tests(cx, status);
            Notifier::init(&paths, cx);
            window.window_handle().downcast::<super::Root>().unwrap()
        });
        // Outside the window's update, as the app attaches it.
        cx.cx.update(|cx| Notifier::attach(root, cx));
        let asking = |n, cause: &str| {
            let Row::Session(mut s) = session(n, "/w", None, SessionStatus::Blocked {}) else {
                unreachable!()
            };
            let reason = AttentionReason::Question {};
            s.effective_attention = Some(EffectiveAttention {
                rank: reason.rank(),
                reason,
                cause_id: cause.into(),
                cause_ms: 1,
            });
            Row::Session(s)
        };
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(handle, true, 0, vec![asking(1, "q1")]), cx);
        });
        let badge = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| Notifier::badge(cx))
        };
        assert_eq!(badge(cx), Some(1));

        shell.update(cx, |shell, cx| {
            shell.window_visible = true;
            shell.loose = Some(Selection::Agent(id(1)));
            cx.notify();
        });
        assert_eq!(badge(cx), Some(1), "the window without focus saw it");

        cx.update(|window, _| window.activate_window());
        shell.update(cx, |_, cx| cx.notify());
        assert_eq!(badge(cx), Some(0), "the agent in view counted");

        cx.deactivate_window();
        assert_eq!(badge(cx), Some(0), "the seen question counted again");
        cx.update(|window, _| window.activate_window());
        shell.update(cx, |shell, cx| {
            shell.loose = Some(Selection::Agent(id(2)));
            cx.notify();
        });
        assert_eq!(badge(cx), Some(0), "the agent left counted again");

        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(handle, true, 1, vec![asking(1, "q2")]), cx);
        });
        assert_eq!(badge(cx), Some(1), "the new question didn't count");
    }

    #[gpui::test]
    fn new_agent_uses_the_sidebar_projects_worktree_at_a_shared_path(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{Action, LayoutAction, PlaceResource, ProjectId, SidebarModel, WorktreeRef};
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use crate::sidebar::model::tests::{project, session, worktree};
        use std::rc::Rc;

        let (shell, cx) = mount(cx);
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
                .sidebar_agent_target(None, super::AgentIntent::Chat, cx)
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
        use crate::shell::sidebar_view::tests::{index_events, mount};
        use crate::sidebar::model::tests::{project, session, worktree};
        use chasm_protocol::SessionStatus;
        use std::rc::Rc;

        let (shell, cx) = mount(cx);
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
        cx.run_until_parked();

        let open_sheet = |rows: &[Row], cx: &mut VisualTestContext| {
            shell.update(cx, |shell, cx| {
                shell.model = Rc::new(SidebarModel::build(rows));
                shell.close_project(project_id.clone(), cx);
            });
            cx.run_until_parked();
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
        cx.run_until_parked();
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
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(matches!(&shell.notice, Some(Notice::Failed(text)) if text.contains("try closing it again")));
            assert!(shell.sheet.is_none());
        });

        open_sheet(&rows, cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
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

        let (shell, cx) = mount(cx);
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events(cx, 0, vec![]);
        hub.update(cx, |hub, cx| {
            let handle = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(handle, true, 0, vec![]), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked();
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
        cx.run_until_parked();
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
        serve_chats_with(cx, crate::chat::tests::live(1, ""));
    }

    /// [`serve_chats`], each session in the state `live`.
    pub(super) fn serve_chats_with(cx: &mut VisualTestContext, live: chasm_protocol::LiveSnapshot) {
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let stale = hub.update(cx, |hub, _| hub.stale());
        let events = (stale.into_iter().enumerate()).flat_map(|(n, (handle, topic))| {
            let body = match topic {
                Topic::Live { .. } => TopicSnapshot::Live {
                    live: Box::new(live.clone()),
                },
                Topic::Timeline { .. } => TopicSnapshot::Timeline {
                    rows: Vec::new(),
                    len: 0,
                    older: None,
                },
                _ => return Vec::new(),
            };
            let sub = SubId(300 + n as u32);
            vec![
                Event::Resubscribed { handle, sub },
                Event::Topic {
                    handle,
                    msg: ServerMsg::Snapshot { sub, seq: 0, body },
                },
            ]
        });
        let events = events.collect();
        hub.update(cx, |hub, cx| hub.apply_events(events, cx));
        cx.run_until_parked();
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
        cx.run_until_parked();
    }

    pub(super) fn workspace_events(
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

    pub(super) fn theme_app_config(
        theme: chasm_config::ThemeSetting,
        light_theme: chasm_config::ThemeId,
        dark_theme: chasm_config::ThemeId,
    ) -> chasm_protocol::AppConfig {
        chasm_protocol::AppConfig {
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
            usage_meters: Default::default(),
            spinner: Default::default(),
            spinner_color: Default::default(),
            inactive_pane_opacity: chasm_config::Ui::DEFAULT_INACTIVE_PANE_OPACITY,
            ghostty: None,
            terminal_font: Default::default(),
            interaction: Box::default(),
            idle_stop_secs: None,
            outside_processes: Default::default(),
            sidebar_sort: Default::default(),
            notification_sounds: Default::default(),
            default_modes: Default::default(),
            hide_older_codex_models: false,
            diagnostics: Vec::new(),
            settings: Vec::new(),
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
        cx.run_until_parked();
    }

    #[gpui::test]
    fn live_theme_switching_updates_two_windows_and_preserves_scheme_on_new_window(
        cx: &mut gpui::TestAppContext,
    ) {
        use chasm_config::{ThemeId, ThemeSetting};
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_ui::{scheme, theme, tokens};

        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test").unwrap(), dir.path(), 0);
        cx.update(|cx| {
            theme::init(cx);
            crate::init_window_appearance(cx);
            chasm_editor::init(cx);
            chasm_ui::menu::init(cx);
            chasm_markup_view::init(cx);
            super::init(cx);
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });

        let paths1 = paths.clone();
        let win1 = cx.add_window(|window, cx| super::Root::new(paths1, window, cx));
        cx.run_until_parked();

        let shell1 = win1.read_with(cx, |root, _| root.shell().clone()).unwrap();
        let status_bar1 = shell1.read_with(cx, |s, _| s.status_bar.clone());
        let status_notifies = std::rc::Rc::new(Cell::new(0usize));
        let status_notifies_c = status_notifies.clone();
        let _status_sub = cx.update(|cx| {
            cx.observe(&status_bar1, move |_, _| {
                status_notifies_c.set(status_notifies_c.get() + 1);
            })
        });

        // Switch Default -> CatppuccinLatte via Workspace AppConfig.
        let status_before = status_notifies.get();
        apply_workspace_config(
            cx,
            1,
            Some(theme_app_config(
                ThemeSetting::Fixed(ThemeId::CatppuccinLatte),
                ThemeId::CatppuccinLatte,
                ThemeId::Default,
            )),
        );
        cx.update(|cx| {
            assert_eq!(theme::resolved(cx), ThemeId::CatppuccinLatte);
            assert_eq!(theme::color_revision(cx), 1);
            assert_eq!(tokens::color::bg(), scheme::LATTE.bg);
        });
        shell1.read_with(cx, |s, _| {
            assert_eq!(s.pane_drawn.as_ref().map(|p| p.color_revision), Some(1));
        });
        assert!(status_notifies.get() > status_before);

        // Non-colour Theme changes (zoom, terminal offset) do not notify StatusBar.
        let status_before_zoom = status_notifies.get();
        cx.update(|cx| {
            theme::set_zoom(1.25, cx);
            theme::set_terminal_offset(2., cx);
        });
        cx.run_until_parked();
        assert_eq!(status_notifies.get(), status_before_zoom);

        // Opening a second window while Latte is active must not reset the active scheme.
        let paths2 = paths.clone();
        let win2 = cx.add_window(|window, cx| super::Root::new(paths2, window, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(theme::resolved(cx), ThemeId::CatppuccinLatte);
            assert_eq!(theme::color_revision(cx), 1);
            assert_eq!(tokens::color::bg(), scheme::LATTE.bg);
        });

        // A Workspace snapshot with config: None also preserves the active scheme.
        apply_workspace_config(cx, 2, None);
        cx.update(|cx| {
            assert_eq!(theme::resolved(cx), ThemeId::CatppuccinLatte);
            assert_eq!(theme::color_revision(cx), 1);
        });

        // Switch CatppuccinLatte -> CatppuccinMocha -> Default across both open windows.
        let shell2 = win2.read_with(cx, |root, _| root.shell().clone()).unwrap();
        for (seq, target, rev, expected_bg) in [
            (3, ThemeId::CatppuccinMocha, 2, scheme::MOCHA.bg),
            (4, ThemeId::Default, 3, scheme::DEFAULT.bg),
        ] {
            let status_before = status_notifies.get();
            apply_workspace_config(
                cx,
                seq,
                Some(theme_app_config(
                    ThemeSetting::Fixed(target),
                    ThemeId::CatppuccinLatte,
                    ThemeId::Default,
                )),
            );
            cx.update(|cx| {
                assert_eq!(theme::resolved(cx), target);
                assert_eq!(theme::color_revision(cx), rev);
                assert_eq!(tokens::color::bg(), expected_bg);
            });
            // Both open windows independently painted their pane at the new color_revision.
            for shell in [&shell1, &shell2] {
                shell.read_with(cx, |s, _| {
                    assert_eq!(s.pane_drawn.as_ref().map(|p| p.color_revision), Some(rev));
                });
            }
            assert!(status_notifies.get() > status_before);
        }
    }

    #[gpui::test]
    fn system_theme_tracks_config_and_os_appearance(cx: &mut gpui::TestAppContext) {
        use chasm_config::{ThemeId, ThemeSetting};
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_ui::{scheme, theme, tokens};

        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test").unwrap(), dir.path(), 0);
        cx.update(|cx| {
            theme::init(cx);
            crate::init_window_appearance(cx);
            chasm_editor::init(cx);
            chasm_ui::menu::init(cx);
            chasm_markup_view::init(cx);
            super::init(cx);
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });

        let _window = cx.add_window(|window, cx| super::Root::new(paths, window, cx));
        cx.run_until_parked();

        // Start in light OS appearance and enter System mode with custom presets.
        cx.update(|cx| theme::set_system_dark(false, cx));
        apply_workspace_config(
            cx,
            1,
            Some(theme_app_config(
                ThemeSetting::System,
                ThemeId::CatppuccinLatte,
                ThemeId::CatppuccinMocha,
            )),
        );
        cx.update(|cx| {
            assert!(theme::follows_system(cx));
            assert_eq!(theme::resolved(cx), ThemeId::CatppuccinLatte);
            assert_eq!(tokens::color::bg(), scheme::LATTE.bg);
        });

        // Flip OS appearance to dark -> switches live to dark_theme and redraws pane.
        let panes_before = panes();
        cx.update(|cx| theme::set_system_dark(true, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(theme::resolved(cx), ThemeId::CatppuccinMocha);
            assert_eq!(tokens::color::bg(), scheme::MOCHA.bg);
        });
        assert!(panes() > panes_before);

        // Flip OS appearance back to light -> switches live to light_theme.
        cx.update(|cx| theme::set_system_dark(false, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(theme::resolved(cx), ThemeId::CatppuccinLatte);
            assert_eq!(tokens::color::bg(), scheme::LATTE.bg);
        });

        // Changing light/dark presets while in System mode updates live.
        apply_workspace_config(
            cx,
            2,
            Some(theme_app_config(
                ThemeSetting::System,
                ThemeId::TokyoNightDay,
                ThemeId::Nord,
            )),
        );
        cx.update(|cx| assert_eq!(theme::resolved(cx), ThemeId::TokyoNightDay));
        cx.update(|cx| theme::set_system_dark(true, cx));
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(theme::resolved(cx), ThemeId::Nord));

        // Switching back to Fixed ignores subsequent OS appearance changes.
        apply_workspace_config(
            cx,
            3,
            Some(theme_app_config(
                ThemeSetting::Fixed(ThemeId::Dracula),
                ThemeId::TokyoNightDay,
                ThemeId::Nord,
            )),
        );
        let fixed_rev = cx.update(|cx| {
            assert!(!theme::follows_system(cx));
            assert_eq!(theme::resolved(cx), ThemeId::Dracula);
            theme::color_revision(cx)
        });
        cx.update(|cx| theme::set_system_dark(false, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(!theme::system_dark(cx));
            assert_eq!(theme::resolved(cx), ThemeId::Dracula);
            assert_eq!(theme::color_revision(cx), fixed_rev);
        });
    }

    #[gpui::test]
    fn spinner_style_and_color_follow_config_and_active_theme(cx: &mut gpui::TestAppContext) {
        use crate::style;
        use chasm_config::{SpinnerColor, SpinnerStyle, ThemeId, ThemeSetting};
        use chasm_core::channel::{Channel, ChannelPaths};
        use chasm_ui::{scheme, spin, theme};

        let dir = tempfile::tempdir().unwrap();
        let paths = ChannelPaths::new(Channel::parse("test").unwrap(), dir.path(), 0);
        cx.update(|cx| {
            theme::init(cx);
            crate::init_window_appearance(cx);
            chasm_editor::init(cx);
            chasm_ui::menu::init(cx);
            chasm_markup_view::init(cx);
            super::init(cx);
            SyncHub::init_offline(cx);
            crate::actions::Actions::init(cx);
        });
        let _window = cx.add_window(|window, cx| super::Root::new(paths, window, cx));
        cx.run_until_parked();

        let mut cfg = theme_app_config(
            ThemeSetting::Fixed(ThemeId::Default),
            ThemeId::CatppuccinLatte,
            ThemeId::Default,
        );
        cfg.spinner = SpinnerStyle::PulseBars;
        cfg.spinner_color = SpinnerColor::Accent;
        apply_workspace_config(cx, 1, Some(cfg.clone()));

        let rev1 = cx.update(|cx| {
            assert_eq!(spin::spinner_style(), SpinnerStyle::PulseBars);
            assert_eq!(style::working(), scheme::DEFAULT.accent);
            assert_eq!(style::run(), scheme::DEFAULT.run);
            theme::color_revision(cx)
        });

        // Switching to a light theme adapts the named Accent colour automatically.
        cfg.theme = ThemeSetting::Fixed(ThemeId::CatppuccinLatte);
        apply_workspace_config(cx, 2, Some(cfg.clone()));
        cx.update(|cx| {
            assert_eq!(style::working(), scheme::LATTE.accent);
            assert!(theme::color_revision(cx) > rev1);
        });

        // Custom #rrggbb stays exact regardless of theme.
        cfg.spinner = SpinnerStyle::LogTail;
        cfg.spinner_color = SpinnerColor::Hex {
            r: 0x33,
            g: 0x66,
            b: 0x99,
        };
        apply_workspace_config(cx, 3, Some(cfg));
        cx.update(|_| {
            assert_eq!(spin::spinner_style(), SpinnerStyle::LogTail);
            assert_eq!(style::working(), gpui::rgb(0x336699));
        });
    }
}
