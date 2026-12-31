//! The window commands of the ⌃F prefix and the direct shortcuts: each
//! acts on what is selected when it runs, through the same edits as the
//! tab strip, the pane headers and the sidebar.

use std::collections::HashSet;
use std::time::Duration;

use chasm_client::View;
use chasm_model::ActionId;
use chasm_protocol::layout::{
    Binding, Direction, LayoutAction, Node, PlaceResource, Placement, Ratio, Side,
};
use chasm_protocol::{
    ActResult, Action, AttentionRank, Created, FetchBody, FetchReq, HistoryHit, Interaction,
    SessionStatus, WorktreeRef,
};
use gpui::{
    AnyView, App, AppContext, Context, FocusHandle, Focusable, Modifiers, SharedString,
    Subscription, Task, Window,
};

use super::opening::{ChatAhead, Spot};
use super::rebase::BranchBusy;
use super::toasts::ToastAction;
use super::{Notice, PendingSheet, Shell};
use crate::changes::{ChangesEvent, ChangesView, Recipient};
use crate::chooser::{self, Chooser, ChooserEvent, Opens, Target};
use crate::history::{HistoryAct, HistoryBrowser, HistoryEvent};
use crate::hosts::Hosted;
use crate::keymap::Keymap;
use crate::palette::List;
use crate::prefix::{Cmd, Held};
use crate::search::{self, SearchEvent, SearchPalette};
use crate::settings::{SettingsEvent, SettingsPage};
use crate::sidebar::menu::OpenIn;
use crate::sidebar::model::AgentRow;
use crate::sidebar::traversal::{self, Step};
use crate::sidebar::{self, SidebarEvent};
use crate::tabs::TabEvent;
use crate::themes;
use crate::workspace::{self, AgentIntent, Selection};

/// The keys, popups and scripts of this machine's config, which the shells of
/// servers use too.
#[derive(Clone)]
pub(super) struct OwnInteraction(pub Interaction);

impl gpui::Global for OwnInteraction {}

/// How long a hint shows in the bar's place.
const HINT: Duration = Duration::from_millis(1800);

/// `row` as someone comments can go to.
fn recipient(row: &AgentRow) -> Recipient {
    Recipient {
        id: row.id,
        title: row.title.clone(),
        working: matches!(
            row.status,
            SessionStatus::Working {} | SessionStatus::Blocked {}
        ),
        harness: Some(row.harness),
    }
}

/// The open History view.
pub(super) struct OpenHistory {
    pub view: gpui::Entity<HistoryBrowser>,
    _events: Subscription,
}

/// The open settings page.
pub(super) struct OpenSettings {
    pub view: gpui::Entity<SettingsPage>,
    _events: Subscription,
}

/// The changes panel, and whether it shows.
pub(super) struct Changes {
    pub view: gpui::Entity<ChangesView>,
    pub open: bool,
    /// It covers the tabs, rather than sitting beside them.
    pub max: bool,
    /// Running, it puts the comments on disk ([`crate::kept`]).
    pub(super) keeping: Option<gpui::Task<()>>,
    _events: Subscription,
    _kept: Vec<Subscription>,
}

/// The open chooser or search palette.
pub(super) struct Open {
    pub view: AnyView,
    /// What had focus when it opened, given back when it is dismissed.
    pub(super) restore: Option<FocusHandle>,
    /// The selection it opened over.
    pub(super) over: Option<Selection>,
    _events: Subscription,
}

impl Open {
    pub(super) fn new(
        view: AnyView,
        restore: Option<FocusHandle>,
        over: Option<Selection>,
        events: Subscription,
    ) -> Self {
        Self {
            view,
            restore,
            over,
            _events: events,
        }
    }
}

/// What a command does while a page, History or Settings, shows.
#[derive(Debug, PartialEq)]
pub(super) enum OverHistory {
    /// It shows a new tab in the page's place.
    Closes,
    /// It runs as usual: it doesn't act on the tabs.
    Runs,
    /// It acts on the tabs the page covers, so it waits until it is closed.
    Waits,
}

pub(super) fn over_history(cmd: Cmd) -> OverHistory {
    match cmd {
        Cmd::NewShellTab | Cmd::NewAgentTab | Cmd::ReopenSideChat => OverHistory::Closes,
        Cmd::ToggleFocus
        | Cmd::OpenFile
        | Cmd::SearchFiles
        | Cmd::OpenInEditor
        | Cmd::RemoveWorktree
        | Cmd::CleanUpWorktrees
        | Cmd::SetUpWorktrees
        | Cmd::SetUpGit
        | Cmd::RenameProject
        | Cmd::MuteProject
        | Cmd::ClearBrowserData
        | Cmd::RebaseWorktree
        | Cmd::MergeWorktree
        | Cmd::UpdateMain
        | Cmd::MergeAndRemoveWorktree
        | Cmd::CopyBranchName
        | Cmd::OpenProject
        | Cmd::NewShellIn
        | Cmd::NewAgentIn
        | Cmd::ChooseWindow
        | Cmd::Search
        | Cmd::StepLine { .. }
        | Cmd::Line(_)
        | Cmd::Script(_)
        | Cmd::Popup(_)
        | Cmd::NewWorktree
        | Cmd::OpenBranch
        | Cmd::OpenConfig
        | Cmd::CheckForUpdates
        | Cmd::WhatsNew
        | Cmd::ShowSettings
        | Cmd::ShowDiagnostics
        | Cmd::ShowUsage
        | Cmd::OpenDocs
        | Cmd::OpenTutorial
        | Cmd::RevealLogs
        | Cmd::OpenDaemonLog
        | Cmd::RevealDataFolder
        | Cmd::RevealCrashReports
        | Cmd::CopySupportInfo
        | Cmd::AddProjectRoot
        | Cmd::AddServer
        | Cmd::CommandPalette
        | Cmd::SwitchProfile
        | Cmd::LastProfile
        | Cmd::SwitchProject
        | Cmd::LastProject
        | Cmd::StepProject { .. }
        | Cmd::ShowProcesses
        | Cmd::OpenPort
        | Cmd::StopProcess
        | Cmd::SelectTheme
        | Cmd::StepTheme { .. }
        | Cmd::Find
        | Cmd::FindNext
        | Cmd::FindPrev
        | Cmd::TextLarger
        | Cmd::TextSmaller
        | Cmd::TextReset
        | Cmd::ShowKeys
        | Cmd::NextAttention
        | Cmd::ArchiveSession
        | Cmd::RestoreSession
        | Cmd::SnoozeSession
        | Cmd::WakeSession
        | Cmd::ToggleRead
        | Cmd::StopAgent
        | Cmd::ShowHistory
        | Cmd::RevealInFileManager
        | Cmd::RecentlyRemoved
        | Cmd::ToggleSidebar
        | Cmd::CloseProject => OverHistory::Runs,
        _ => OverHistory::Waits,
    }
}

/// Whether `cmd` acts on what a maximised browser covers, so the browser
/// goes back beside the chat first. What selects something else doesn't
/// count: the browser goes back once that shows.
fn needs_panes(cmd: Cmd) -> bool {
    over_history(cmd) == OverHistory::Waits
        && !matches!(
            cmd,
            Cmd::StepTab { .. }
                | Cmd::Tab(_)
                | Cmd::LastTab
                | Cmd::CloseTab
                | Cmd::Navigate { .. }
                | Cmd::StopTurn
                | Cmd::CopySessionLink
                | Cmd::CopyDebugInfo
                | Cmd::CopyLastCommand
                | Cmd::ToggleZoom
                | Cmd::ToggleChanges
                | Cmd::MaximiseChanges
                | Cmd::AnnotatePage
                | Cmd::ToggleBrowser
                | Cmd::ToggleBrowserNotes
                | Cmd::MaximiseBrowser
                | Cmd::ToggleDevice
                | Cmd::CloseDevice
                | Cmd::LookBackDevice
                | Cmd::InspectDevice
                | Cmd::FoldDevice
                | Cmd::ChooseDevice
        )
}

/// What a find command asks of the focused pane's find bar.
#[derive(Clone, Copy)]
enum Find {
    Open,
    Next,
    Previous,
}

impl Shell {
    /// Asks the chat, terminal, changes panel, History or browser that has
    /// focus to find, as its own find bar's keys do: the action goes to
    /// whichever handles it.
    fn dispatch_find(&mut self, find: Find, window: &mut Window, cx: &mut Context<Self>) {
        use super::browser::find as browser;
        use crate::changes as panel;
        use crate::chat::find as chat;
        use crate::history::find as history;
        use chasm_terminal_view as terminal;
        type Act = Box<dyn gpui::Action>;
        let (in_chat, in_terminal, in_panel, in_history, in_browser): (Act, Act, Act, Act, Act) =
            match find {
                Find::Open => (
                    Box::new(chat::FindInChat),
                    Box::new(terminal::Find),
                    Box::new(panel::Find),
                    Box::new(history::Find),
                    Box::new(browser::Find),
                ),
                Find::Next => (
                    Box::new(chat::FindNext),
                    Box::new(terminal::FindOlder),
                    Box::new(panel::FindNext),
                    Box::new(history::FindNext),
                    Box::new(browser::FindNext),
                ),
                Find::Previous => (
                    Box::new(chat::FindPrevious),
                    Box::new(terminal::FindNewer),
                    Box::new(panel::FindPrevious),
                    Box::new(history::FindPrevious),
                    Box::new(browser::FindPrevious),
                ),
            };
        // An action no focused element handles does nothing.
        window.dispatch_action(in_chat, cx);
        window.dispatch_action(in_terminal, cx);
        window.dispatch_action(in_panel, cx);
        window.dispatch_action(in_history, cx);
        window.dispatch_action(in_browser, cx);
    }

    /// Gives `action` to the terminal that has the keys.
    fn dispatch_terminal(
        &mut self,
        action: Box<dyn gpui::Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.is_action_available(&*action, cx) {
            window.dispatch_action(action, cx);
        } else {
            self.hint("No terminal has the keys.", cx);
        }
    }

    /// Runs `cmd`. While the popup is up only its own commands run; while
    /// a sheet, a chooser or a rename has the keys, none do.
    pub(super) fn run(&mut self, cmd: Cmd, window: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            Cmd::TogglePopup => return self.toggle_popup(window, cx),
            Cmd::SendPrefix => return self.send_prefix(window, cx),
            Cmd::Popup(n) => {
                return match self.keymap.call(cmd).cloned() {
                    Some(call) => self.run_popup(call, window, cx),
                    None => self.hint(format!("No popup is bound as call {n}."), cx),
                };
            }
            // The popup is dismissed as a pane is closed.
            Cmd::ClosePane if self.popup.is_some() => return self.hide_popup(cx),
            // So is the changes panel when it has the keys or covers the
            // tabs, rather than what it covers.
            Cmd::ClosePane
                if self.changes_maximised()
                    || (self.shown_changes())
                        .is_some_and(|v| v.focus_handle(cx).contains_focused(window, cx)) =>
            {
                return self.close_changes(cx);
            }
            // So is a device.
            Cmd::ClosePane
                if self.device_has_keys(window, cx)
                    || self.beside_maximised() && self.device_shown(cx) =>
            {
                return self.hide_shown_device(window, cx);
            }
            // So is the browser when it has the keys or covers the tabs,
            // rather than the chat's pane.
            Cmd::ClosePane if self.beside_maximised() || self.browser_has_keys(window, cx) => {
                return self.close_shown_browser(cx);
            }
            // So is the open subagent's tab in the agent pane that has
            // the keys, rather than the chat's pane.
            Cmd::ClosePane
                if let Some(chat) = self.selected_chat().cloned()
                    && chat.read(cx).agent_pane_focused(window, cx) =>
            {
                return chat.update(cx, |chat, cx| chat.close_open_subagent_tab(window, cx));
            }
            // The text size is the window's, wherever the keys are, but a
            // focused terminal has a size of its own.
            Cmd::TextLarger => return self.step_size(Some(true), window, cx),
            Cmd::TextSmaller => return self.step_size(Some(false), window, cx),
            Cmd::TextReset => return self.step_size(None, window, cx),
            // The window's layout, wherever the keys are.
            Cmd::ToggleSidebar => return self.toggle_sidebar(window, cx),
            // With the keys, the changes panel steps through what it
            // showed before the window does through what it selected.
            Cmd::Navigate { forward }
                if self.panel_has_keys(window, cx)
                    && (self.shown_changes())
                        .is_some_and(|v| v.update(cx, |v, cx| v.step(forward, cx))) =>
            {
                return;
            }
            // With the keys, the changes panel is what the resize keys
            // size, rather than the pane beside it.
            Cmd::Resize(direction) if self.resizes_changes(cmd, window, cx) => {
                return self.step_changes_line(direction, window, cx);
            }
            // Find acts on what has focus: the chat, the terminal, the
            // changes panel or History.
            Cmd::Find => return self.dispatch_find(Find::Open, window, cx),
            Cmd::FindNext => return self.dispatch_find(Find::Next, window, cx),
            Cmd::FindPrev => return self.dispatch_find(Find::Previous, window, cx),
            Cmd::TerminalSelectAll => {
                return self.dispatch_terminal(
                    Box::new(chasm_terminal_view::SelectAll),
                    window,
                    cx,
                );
            }
            Cmd::TerminalClear => {
                return self.dispatch_terminal(Box::new(chasm_terminal_view::Clear), window, cx);
            }
            Cmd::TerminalScroll(scroll) => {
                return self.dispatch_terminal(Box::new(scroll), window, cx);
            }
            // The popup's terminal has a selection of its own.
            Cmd::TerminalAddToChat if self.popup.is_some() => return self.add_shown_selection(cx),
            Cmd::TerminalSendToChat if self.popup.is_some() => {
                return self.send_shown_selection(cx);
            }
            Cmd::ShowKeys => return self.toggle_keys(window, cx),
            _ => {}
        }
        if self.keys_taken() {
            return;
        }
        if let Some(why) = self.blocked(cmd, cx) {
            return self.hint(why, cx);
        }
        if self.page_open() && over_history(cmd) == OverHistory::Closes {
            self.close_page(cx);
        }
        if needs_panes(cmd) {
            self.unmaximise_beside(cx);
        }
        // The app's own: it doesn't wait for chasmd.
        match cmd {
            Cmd::Script(i) => {
                return match self.capture_script(i, cx) {
                    Ok(call) => self.run_script(Box::new(call), cx),
                    Err(why) => self.hint(why, cx),
                };
            }
            // What they change shows in the sidebar.
            Cmd::ToggleFocus => {
                self.reveal_sidebar(window, cx);
                return self.toggle_focus(cx);
            }
            Cmd::StepProject { down } => {
                self.reveal_sidebar(window, cx);
                if let Some(project) = self.current_project() {
                    self.step_project(&project, down, cx);
                }
                return;
            }
            Cmd::ToggleZoom => return self.toggle_zoom(window, cx),
            Cmd::ToggleChanges => return self.toggle_changes(window, cx),
            Cmd::AnnotatePage => return self.annotate_page(window, cx),
            Cmd::ToggleBrowserNotes => return self.show_browser_notes(window, cx),
            Cmd::ToggleBrowser => return self.toggle_browser(window, cx),
            Cmd::ClearBrowserData => return self.clear_browser_data(cx),
            Cmd::MaximiseBrowser => return self.maximise_beside(None, window, cx),
            Cmd::ToggleDevice => return self.toggle_device(window, cx),
            Cmd::CloseDevice => {
                if let Some(worktree) = self.selected_worktree() {
                    self.shut_device(&worktree, cx);
                }
                return;
            }
            Cmd::LookBackDevice => return self.look_back_on_device(window, cx),
            Cmd::InspectDevice => return self.inspect_device(window, cx),
            Cmd::FoldDevice => return self.fold_device(cx),
            Cmd::ChooseDevice => return self.open_palette(Some(List::Devices), window, cx),
            Cmd::ShowProcesses => return self.toggle_all_processes(window, cx),
            Cmd::MaximiseChanges => return self.maximise_changes(None, window, cx),
            Cmd::StepComment { .. }
            | Cmd::OpenComment
            | Cmd::ChooseComment
            | Cmd::ChooseRecipient
            | Cmd::SendComments => {
                if let Some(view) = self.shown_changes().cloned() {
                    view.update(cx, |view, cx| {
                        view.take_keys(window, cx);
                        match cmd {
                            Cmd::StepComment { forward } => view.step_comment(forward, cx),
                            Cmd::OpenComment => view.open_marked(cx),
                            Cmd::ChooseComment => view.choose_marked(cx),
                            Cmd::ChooseRecipient => view.choose_recipient(cx),
                            _ => view.send(cx),
                        }
                    });
                }
                return;
            }
            Cmd::CommandPalette => return self.open_palette(None, window, cx),
            Cmd::SwitchProfile => return self.toggle_switcher(window, cx),
            Cmd::OpenPort => return self.open_palette(Some(List::Ports), window, cx),
            Cmd::StopProcess => return self.open_palette(Some(List::Jobs), window, cx),
            Cmd::SelectTheme => return self.pick_theme(themes::Target::Theme, false, window, cx),
            Cmd::StepTheme { forward } => return self.step_theme(forward, cx),
            Cmd::OpenConfig => return self.open_config(None, cx),
            Cmd::CheckForUpdates | Cmd::WhatsNew => {
                if let Some(updates) = crate::updates::Updates::try_global(cx) {
                    updates.update(cx, |u, cx| match cmd {
                        Cmd::WhatsNew => u.whats_new(cx),
                        _ => u.check_for_updates(cx),
                    });
                }
                return;
            }
            Cmd::ShowSettings => return self.open_settings(window, cx),
            Cmd::ShowDiagnostics => return self.open_diagnostics(window, cx),
            Cmd::ShowUsage => return self.open_usage(None, window, cx),
            Cmd::OpenDocs => {
                return crate::dev_control::open_url(
                    &crate::menu_bar::docs_url("/getting-started/"),
                    cx,
                );
            }
            Cmd::OpenTutorial => {
                return crate::dev_control::open_url(&crate::menu_bar::docs_url("/tutorial/"), cx);
            }
            Cmd::RevealLogs => return self.reveal_logs(cx),
            Cmd::OpenDaemonLog => return self.open_daemon_log(cx),
            Cmd::RevealDataFolder => return self.reveal_data_folder(cx),
            Cmd::RevealCrashReports => return self.reveal_crash_reports(cx),
            Cmd::CopySupportInfo => return self.copy_support_info(cx),
            Cmd::AddProjectRoot => return self.add_project_root(window, cx),
            Cmd::AddServer => return self.add_server(window, cx),
            Cmd::OpenFile => return self.pick_file(window, cx),
            Cmd::SearchFiles => return self.search_files(window, cx),
            Cmd::OpenInEditor => {
                let worktree = self.selected_worktree();
                let in_view = self.file_in_view(cx).is_some();
                match worktree {
                    _ if in_view && self.panel_has_keys(window, cx) => self.edit_in_view(cx),
                    Some(worktree) => self.open_worktree(&worktree, OpenIn::Editor, cx),
                    // The file in view is all there is to open.
                    None if in_view => self.edit_in_view(cx),
                    None => {}
                }
                return;
            }
            Cmd::CopyBranchName => {
                if let Ok(branch) = self.selected_branch() {
                    self.copy(branch, cx);
                }
                return;
            }
            _ => {}
        }
        match cmd {
            Cmd::NewShellTab => {
                if let Some(worktree) = self.selected_worktree() {
                    self.new_shell(worktree, cx);
                }
            }
            Cmd::NewAgentTab => self.new_agent(cx),
            Cmd::TerminalAddToChat => self.add_shown_selection(cx),
            Cmd::TerminalSendToChat => self.send_shown_selection(cx),
            Cmd::ReopenSideChat => self.reopen_last_side_chat(cx),
            Cmd::NewWorktree => self.new_worktree(window, cx),
            Cmd::OpenBranch => self.open_branches(None, window, cx),
            Cmd::ArchiveSession
            | Cmd::RestoreSession
            | Cmd::SnoozeSession
            | Cmd::WakeSession
            | Cmd::ToggleRead
            | Cmd::StopAgent
            | Cmd::StopTurn
            | Cmd::ApproveRequest
            | Cmd::DenyRequest
            | Cmd::CopyLastCommand
            | Cmd::StepMessage { .. }
            | Cmd::ToggleSteps
            | Cmd::ForkSession
            | Cmd::EditLastPrompt
            | Cmd::EditQueuedPrompt
            | Cmd::HandOver
            | Cmd::MoveToWorktree
            | Cmd::ChooseModel
            | Cmd::ChooseMode
            | Cmd::ChooseAgent
            | Cmd::ChooseEffort
            | Cmd::FocusComposer
            | Cmd::AttachFiles
            | Cmd::ShowHistory
            | Cmd::RevealInFileManager
            | Cmd::RecentlyRemoved
            | Cmd::CloseProject => self.run_session_cmd(cmd, window, cx),
            Cmd::RenameSession => {
                if let Some(session) = self.chat_in_view() {
                    self.start_session_rename(session, cx);
                }
            }
            Cmd::CopySessionLink => {
                if let Some(session) = self.chat_in_view() {
                    self.copy_session_link(session, cx);
                }
            }
            Cmd::RenameProject => {
                if let Some(project) = self.selected_project().map(|p| p.id.clone()) {
                    self.start_project_rename(project, window, cx);
                }
            }
            Cmd::SetUpWorktrees => {
                if let Some(project) = self.selected_project().map(|p| p.id.clone()) {
                    self.set_up_worktrees(project, cx);
                }
            }
            Cmd::MuteProject => {
                if let Some(project) = self.selected_project() {
                    let (project, muted) = (project.id.clone(), !project.muted);
                    self.mute_project(project, muted, cx);
                }
            }
            Cmd::CopyDebugInfo => {
                if let Some(session) = self.chat_in_view() {
                    self.copy_debug_info(session, cx);
                }
            }
            Cmd::RemoveWorktree => {
                let worktrees = match self.chosen_removal(cx) {
                    Some(removal) => removal.worktrees,
                    None => self.selected_worktree().into_iter().collect(),
                };
                self.unchoose(cx);
                self.ask_to_remove(worktrees, cx);
            }
            Cmd::CleanUpWorktrees => {
                self.pending_sheet = Some(PendingSheet::Cleanup(crate::cleanup::Scope::All));
                cx.notify();
            }
            Cmd::SetUpGit => {
                if let Some(worktree) = self.selected_worktree() {
                    self.set_up_git(&worktree.project, cx);
                }
            }
            Cmd::RebaseWorktree => self.rebase_worktree(cx),
            Cmd::MergeWorktree => self.merge_worktree(cx),
            Cmd::UpdateMain => self.update_main(cx),
            Cmd::MergeAndRemoveWorktree => {
                if let Some(worktree) = self.selected_worktree() {
                    self.pending_sheet = Some(PendingSheet::Remove {
                        worktree,
                        merge: true,
                    });
                    cx.notify();
                }
            }
            Cmd::OpenProject => self.open_project(window, cx),
            Cmd::NewShellIn => self.open_chooser(chooser::Mode::Projects(Opens::Shell), window, cx),
            Cmd::NewAgentIn => self.open_chooser(chooser::Mode::Projects(Opens::Agent), window, cx),
            Cmd::ChooseWindow => self.open_chooser(chooser::Mode::Windows, window, cx),
            Cmd::SwitchProject => self.open_chooser(chooser::Mode::Switch, window, cx),
            Cmd::Navigate { forward } => self.navigate(forward, cx),
            Cmd::LastProfile => {
                if self.switcher.is_none()
                    && let Some(profile) = self.last_profile().map(str::to_owned)
                {
                    self.choose_profile(&profile, cx);
                }
            }
            Cmd::LastProject => {
                if let Some(project) = self.last_project(cx) {
                    self.switch_project(project, cx);
                }
            }
            Cmd::Search => self.open_search(window, cx),
            Cmd::StepLine { forward } => self.step_line(forward, cx),
            Cmd::Line(number) => {
                if crate::hosts::HostRegistry::try_global(cx)
                    .is_some_and(|r| r.read(cx).is_multi_host())
                {
                    cx.emit(super::WindowEvent::SelectNumberedLine(number));
                    return;
                }
                let line = self.focus_model(cx).numbered(number.into());
                if let Some(selection) = line {
                    self.sidebar_event(SidebarEvent::Select(selection), cx);
                    self.reveal_line(selection, cx);
                }
            }
            Cmd::NextAttention => self.next_attention(None, cx),
            Cmd::ClosePane | Cmd::CloseTerminal if self.loose.is_some() => {
                // A shell outside every worktree closes; an agent there
                // has no pane to close.
                if let Some(id) = self.loose.and_then(Selection::terminal) {
                    self.close_shell(id, cx);
                }
            }
            _ => self.run_in_tab(cmd, window, cx),
        }
    }

    /// Runs a command on the selected worktree's tabs or its active tab.
    fn run_in_tab(&mut self, cmd: Cmd, window: &mut Window, cx: &mut Context<Self>) {
        self.run_in_pane(cmd, None, window, cx);
    }

    /// Whether the active tab has more than one pane to zoom.
    pub(super) fn is_split_tab(&self) -> bool {
        self.loose.is_none()
            && self
                .tab
                .as_ref()
                .is_some_and(|t| matches!(t.window.root, Node::Split { .. }))
    }

    /// Whether a pane of the active tab is zoomed.
    pub(super) fn tab_zoomed(&self) -> bool {
        self.loose.is_none() && self.tab.as_ref().is_some_and(|t| t.window.zoomed)
    }

    /// Expands what the keyboard is in — the browser, device, changes panel
    /// or a split pane — or the open panel beside a single-pane tab; puts
    /// back whatever is already expanded, keeping the keyboard where it is.
    fn toggle_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.beside_maximised() {
            return self.unmaximise_beside(cx);
        }
        if self.changes_maximised() {
            self.unmaximise_changes(cx);
            return cx.notify();
        }
        if self.tab_zoomed() {
            return self.run_in_pane(Cmd::ToggleZoom, None, window, cx);
        }
        if self.browser_has_keys(window, cx) || self.device_has_keys(window, cx) {
            if let Some(why) = self.beside_maximise_blocked(cx) {
                return self.hint(why, cx);
            }
            return self.maximise_beside(Some(true), window, cx);
        }
        if self.panel_has_keys(window, cx) {
            return self.maximise_changes(Some(true), window, cx);
        }
        if self.is_split_tab() {
            if !self.hub.read(cx).state().can_act() {
                return self.hint(super::commands::CHASMD_AWAY, cx);
            }
            if self.stage().is_some() {
                return self.hint("What you opened isn't there yet.", cx);
            }
            return self.run_in_pane(Cmd::ToggleZoom, None, window, cx);
        }
        if self.browser_shown_for(cx).is_some() || self.device_shown(cx) {
            if let Some(why) = self.beside_maximise_blocked(cx) {
                return self.hint(why, cx);
            }
            return self.maximise_beside(Some(true), window, cx);
        }
        if self.shown_changes().is_some() {
            self.maximise_changes(Some(true), window, cx);
        }
    }

    /// Runs a command on the selected worktree's tabs or its active tab,
    /// on pane `at` of that tab rather than its selected one when given.
    pub(super) fn run_in_pane(
        &mut self,
        cmd: Cmd,
        at: Option<chasm_model::PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.loose.is_some() {
            return;
        }
        let Some(worktree) = self.worktree.clone() else {
            return;
        };
        let layout = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), true)) => {
                (view.layouts.get(&worktree)).map(|l| self.ops.picked(l).into_owned())
            }
            _ => return,
        };
        let Some(layout) = layout else {
            return;
        };
        let Some(tab) = self.tab.clone() else {
            return;
        };
        let target = workspace::target(&worktree);
        let (id, pane) = (tab.window.id, at.unwrap_or(tab.window.selected));
        let root = &tab.window.root;
        match cmd {
            Cmd::StepTab { forward } => {
                let n = layout.windows.len();
                let at = layout.windows.iter().position(|w| w.id == id);
                if let Some(at) = at.filter(|_| n > 1) {
                    let to = if forward {
                        (at + 1) % n
                    } else {
                        (at + n - 1) % n
                    };
                    self.tab_event(TabEvent::Select(layout.windows[to].id), window, cx);
                }
            }
            Cmd::Tab(number) => {
                if let Some(w) = layout.numbered(number.into()) {
                    self.tab_event(TabEvent::Select(w.id), window, cx);
                }
            }
            Cmd::LastTab => {
                if let Some(previous) = layout.previous {
                    self.tab_event(TabEvent::Select(previous), window, cx);
                }
            }
            Cmd::RenameTab => self.tab_event(TabEvent::Rename(id), window, cx),
            Cmd::CloseTab => {
                let panes = root.leaves().into_iter().map(|(p, _)| p).collect();
                self.tab_event(TabEvent::Close(id, panes), window, cx);
            }
            Cmd::ClosePane => {
                self.closing_panes(&worktree, id, &[pane], cx);
                self.layout(
                    LayoutAction::ClosePane {
                        target,
                        window: id,
                        pane,
                    },
                    cx,
                );
            }
            Cmd::CloseTerminal => {
                if matches!(root.binding(pane), Some(Binding::Terminal { .. })) {
                    self.layout(
                        LayoutAction::ClosePane {
                            target,
                            window: id,
                            pane,
                        },
                        cx,
                    );
                }
            }
            Cmd::Split { agent, axis } => {
                let resource = if agent {
                    PlaceResource::Agent {
                        cwd: None,
                        harness: self.new_harness(Some(&worktree.project), cx),
                        ask_approvals: false,
                        last_picked: true,
                    }
                } else {
                    PlaceResource::Shell { cwd: None }
                };
                self.layout(
                    LayoutAction::Place {
                        target,
                        resource,
                        at: Placement::Split {
                            window: id,
                            pane,
                            axis,
                            side: Side::After,
                        },
                    },
                    cx,
                );
            }
            Cmd::Focus(direction) => {
                if let Some(to) = root.neighbour(pane, direction) {
                    self.select_pane(&worktree, id, to, cx);
                }
            }
            Cmd::Cycle { forward } => {
                if let Some(to) = root.cycle(pane, forward).filter(|to| *to != pane) {
                    self.select_pane(&worktree, id, to, cx);
                }
            }
            Cmd::ToggleZoom => {
                if matches!(root, Node::Split { .. }) {
                    let zoomed = !tab.window.zoomed;
                    self.layout(
                        LayoutAction::SetZoom {
                            target,
                            window: id,
                            zoomed,
                        },
                        cx,
                    );
                }
            }
            Cmd::Swap(_) | Cmd::SwapCycle { .. } => {
                if let Some(other) = super::commands::swap_with(root, pane, cmd) {
                    // Against the revision the other pane was found in.
                    self.layout_pinned(
                        LayoutAction::SwapPanes {
                            target,
                            window: id,
                            a: pane,
                            b: other,
                        },
                        tab.rev,
                        cx,
                    );
                }
            }
            Cmd::RotatePanes => {
                if matches!(root, Node::Split { .. }) {
                    // Only the panes on screen go round.
                    self.layout_pinned(
                        LayoutAction::RotatePanes {
                            target,
                            window: id,
                            forward: true,
                        },
                        tab.rev,
                        cx,
                    );
                }
            }
            Cmd::NextLayout => {
                if matches!(root, Node::Split { .. }) {
                    // Only the panes on screen are rearranged.
                    self.layout_pinned(
                        LayoutAction::NextLayout { target, window: id },
                        tab.rev,
                        cx,
                    );
                }
            }
            Cmd::Resize(direction) => self.resize(&tab, direction, cx),
            _ => {}
        }
    }

    /// Moves the divider nearest the selected pane along `direction`'s
    /// axis one step that way, as tmux's resize-pane does.
    fn resize(&mut self, tab: &super::split::Tab, direction: Direction, cx: &mut Context<Self>) {
        // A zoomed tab's dividers aren't on screen, and a dragged one is
        // the mouse's.
        if tab.window.zoomed || self.preview.is_some() {
            return;
        }
        let pane = tab.window.selected;
        let Some((divider, ratio)) = tab.window.root.resize_target(pane, direction.axis()) else {
            return;
        };
        let delta = match direction {
            Direction::Left | Direction::Up => -Ratio::STEP,
            Direction::Right | Direction::Down => Ratio::STEP,
        };
        let moved = ratio.moved(delta);
        if moved == ratio {
            return;
        }
        // Against the revision it was read from, as a drag is.
        self.layout_pinned(
            LayoutAction::SetRatio {
                target: workspace::target(&tab.worktree),
                window: tab.window.id,
                divider,
                ratio: moved,
            },
            tab.rev,
            cx,
        );
    }

    /// Shows the sidebar line after or before the one showing the
    /// selection, wrapping, as a click on it does.
    fn step_line(&mut self, forward: bool, cx: &mut Context<Self>) {
        if crate::hosts::HostRegistry::try_global(cx).is_some_and(|r| r.read(cx).is_multi_host()) {
            cx.emit(super::WindowEvent::StepLine { forward });
            return;
        }
        let next = {
            let focus = self.focus_model(cx);
            let lines: Vec<Selection> = focus.stops().map(|l| l.selection()).collect();
            // A terminal in a tab with agents is shown by their lines.
            let tab_agents: Vec<Selection> = (self.tab.iter())
                .flat_map(|t| t.window.root.leaves())
                .filter_map(|(_, b)| match b {
                    Binding::Agent { session } => Some(Selection::Agent(*session)),
                    Binding::Terminal { .. } => None,
                })
                .collect();
            let at = self.selected().and_then(|s| {
                (focus.stops().position(|l| l.shows(s))).or_else(|| {
                    focus
                        .stops()
                        .position(|l| tab_agents.iter().any(|a| l.shows(*a)))
                })
            });
            let n = lines.len();
            let passed = (self.line_gap(&focus).zip(self.selected()))
                .and_then(|(gap, own)| super::left_line::step(&lines, gap, &own, forward));
            match at {
                _ if n == 0 => None,
                _ if passed.is_some() => passed,
                Some(at) if forward => Some(lines[(at + 1) % n]),
                Some(at) => Some(lines[(at + n - 1) % n]),
                None if forward => lines.first().copied(),
                None => lines.last().copied(),
            }
        };
        if let Some(selection) = next {
            self.sidebar_event(SidebarEvent::Select(selection), cx);
            self.reveal_line(selection, cx);
        }
    }

    /// The active profile's agents, including those in folded projects.
    pub(super) fn attention_agents(&self) -> impl Iterator<Item = &AgentRow> {
        self.model.agents().chain(&self.model.archived)
    }

    /// The active profile's agents and automations' runs that need the
    /// user, as [`traversal::step`] visits them.
    pub(super) fn attention_keys(&self) -> impl Iterator<Item = traversal::Key> {
        (self.attention_agents().filter_map(traversal::Key::of))
            .chain((self.model.runs_counted()).map(|run| traversal::Key::of_run(&run)))
    }

    /// The agent or run in view, as an attention key has it.
    pub(super) fn visited(&self) -> Option<Selection> {
        self.selected().map(|shown| self.model.shown_as(shown))
    }

    /// Shows the next agent that needs the user, as a click on its line
    /// does; with a `rank`, the next of those of that rank.
    pub(super) fn next_attention(&mut self, rank: Option<AttentionRank>, cx: &mut Context<Self>) {
        if crate::hosts::HostRegistry::try_global(cx).is_some_and(|r| r.read(cx).is_multi_host()) {
            cx.emit(super::WindowEvent::NextAttention(rank));
            return;
        }
        let shown = self.visited();
        // Showing it ends the cursor, as other navigation does; this one
        // is kept.
        let mut cursor = self.traversal.take();
        let keys = (self.attention_keys()).filter(|key| rank.is_none_or(|r| key.rank() == r));
        let step = traversal::step(&mut cursor, keys, shown);
        match step {
            Step::Empty => self.hint(super::commands::NOTHING_NEEDS_YOU, cx),
            Step::Stay => {}
            Step::Go(selection) => {
                self.sidebar_event(SidebarEvent::Select(selection), cx);
                self.reveal_line(selection, cx);
            }
        }
        self.traversal = cursor;
    }

    /// Opens the project picker without forcing a new tab.
    pub(super) fn open_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = &self.chooser {
            // Asked for again, as from the menu bar, it goes to the next
            // machine.
            if let Ok(chooser) = open.view.clone().downcast::<Chooser>() {
                chooser.update(cx, |c, cx| c.switch_machine(cx));
            }
            return;
        }
        self.open_chooser(chooser::Mode::Projects(Opens::Project), window, cx);
    }

    /// Opens the project picker in place of another machine's, with what
    /// was typed there. Dismissed, it goes back to `from`, the machine
    /// shown when the first was opened.
    pub(super) fn carry_on_picker(
        &mut self,
        from: crate::hosts::HostId,
        query: &str,
        opens: Opens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_chooser(chooser::Mode::Projects(opens), window, cx);
        self.picker_from = Some(from);
        if let Some(open) = &mut self.chooser {
            // What had focus was the other picker.
            open.restore = None;
            if let Ok(chooser) = open.view.clone().downcast::<Chooser>() {
                chooser.update(cx, |c, cx| c.carry_on(query, cx));
            }
        }
    }

    fn open_chooser(&mut self, mode: chooser::Mode, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_from = None;
        let current = self.selected_worktree();
        let restore = window.focused(cx);
        let entity = match mode {
            chooser::Mode::Windows => {
                let view = match self.hub.read(cx).view(&self.workspace) {
                    Some((View::Workspace(view), _)) => Some(view),
                    _ => None,
                };
                let project = self.current_project();
                let place = chooser::Place {
                    view,
                    worktree: current.as_ref(),
                    project: project.as_ref(),
                    visits: &self.visits,
                };
                let as_of = self.hub.read(cx).as_of();
                let rows = chooser::rows_as_of(chooser::window_rows(&self.model, place), as_of);
                // With profiles to tell apart, every profile's too.
                let scopes = (self.profile.clone().filter(|_| self.all.multi())).map(|shown| {
                    let other = chooser::every_profile_rows(&self.all, &shown, place);
                    let other = chooser::rows_as_of(other, as_of);
                    chooser::Scopes {
                        all: self.all.clone(),
                        shown,
                        other,
                        everywhere: false,
                    }
                });
                let host = self.host.id().clone();
                cx.new(|cx| Chooser::windows(rows, scopes, window, cx).on(host))
            }
            chooser::Mode::Switch => {
                let view = match self.hub.read(cx).view(&self.workspace) {
                    Some((View::Workspace(view), _)) => Some(view),
                    _ => None,
                };
                let rows = chooser::switch_rows(
                    &self.all_projects(cx),
                    &self.model,
                    view,
                    &self.visits,
                    self.current_project().as_ref(),
                    crate::sidebar::now_ms(),
                );
                let host = self.host.id().clone();
                let rows = chooser::rows_as_of(rows, self.hub.read(cx).as_of());
                cx.new(|cx| Chooser::new(mode, rows, window, cx).on(host))
            }
            chooser::Mode::Projects(opens) => {
                let handle = self.host.clone();
                let model = self.model.clone();
                let profile = self.profile.clone().filter(|_| self.all.multi());
                cx.new(|cx| {
                    let host = handle.id().clone();
                    Chooser::projects_on(&handle, model, profile, opens, window, cx).on(host)
                })
            }
        };
        let events = cx.subscribe_in(
            &entity,
            window,
            |this, _, event: &ChooserEvent, window, cx| {
                let Some(open) = this.chooser.take() else {
                    return;
                };
                let from = this.picker_from.take();
                if let ChooserEvent::SwitchMachine { to, query, opens } = event {
                    cx.emit(super::WindowEvent::SwitchPicker {
                        from: from.unwrap_or_else(|| this.host.id().clone()),
                        to: to.clone(),
                        query: query.clone(),
                        opens: *opens,
                    });
                    return cx.notify();
                }
                if let Some(from) = from {
                    let dismissed = matches!(event, ChooserEvent::Dismissed(_));
                    cx.emit(super::WindowEvent::PickerEnded {
                        back_to: dismissed.then_some(from),
                    });
                }
                let key = match event {
                    ChooserEvent::Chose(_, _, key) | ChooserEvent::Dismissed(key) => *key,
                    ChooserEvent::Made { .. }
                    | ChooserEvent::SwitchMachine { .. }
                    | ChooserEvent::ProjectRoots
                    | ChooserEvent::OpenConfig => None,
                };
                // The key that ended it is still down: its repeats aren't
                // for what gets focus next. With ⌘ down, no release of it
                // comes; letting go of ⌘ ends it.
                if let Some(key) = key {
                    this.prefix.held = Some(Held::new(key, window.modifiers()));
                }
                match event {
                    ChooserEvent::Chose(target, opens, _) => this.chose(target.clone(), *opens, cx),
                    ChooserEvent::Made {
                        worktree,
                        opens,
                        notice,
                    } => {
                        this.focus_selected = true;
                        this.open_in(worktree.clone(), *opens, cx);
                        this.toast(notice.clone(), None, cx);
                    }
                    ChooserEvent::ProjectRoots => this.open_project_roots(window, cx),
                    ChooserEvent::OpenConfig => this.open_config(None, cx),
                    ChooserEvent::SwitchMachine { .. } => {}
                    ChooserEvent::Dismissed(_) => {
                        // Focus goes back where it was, unless the selection
                        // moved meanwhile.
                        match open.restore.filter(|_| open.over == this.leaf_in_view()) {
                            Some(handle) => this.refocus = Some(handle),
                            None => this.focus_selected = true,
                        }
                    }
                }
                this.mark_seen();
                cx.notify();
            },
        );
        self.chooser = Some(Open {
            view: entity.into(),
            restore,
            over: self.leaf_in_view(),
            _events: events,
        });
        cx.notify();
    }

    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let restore = window.focused(cx);
        let hub = self.hub.clone();
        let model = self.all.clone();
        let profile = self.profile.clone().filter(|_| self.all.multi());
        let my_host = self.host.id().clone();
        let extra_sources: Vec<crate::search::SearchSource> =
            crate::hosts::HostRegistry::try_global(cx)
                .map(|reg| {
                    let reg = reg.read(cx);
                    if !reg.is_multi_host() {
                        return Vec::new();
                    }
                    reg.handles()
                        .into_iter()
                        .filter(|h| h.id() != &my_host)
                        .map(|h| crate::search::SearchSource {
                            host: h.id().clone(),
                            host_name: reg.host_display_name(h.id()).to_owned(),
                            hub: h.hub().clone(),
                            model: (self.peers.get(h.id()))
                                .map(|shell| shell.read(cx).all.clone())
                                .unwrap_or_default(),
                        })
                        .collect()
                })
                .unwrap_or_default();
        let entity = cx.new(|cx| {
            SearchPalette::new_with_sources(hub, model, profile, extra_sources, window, cx)
        });
        let events = cx.subscribe_in(
            &entity,
            window,
            |this, palette, event: &SearchEvent, window, cx| {
                let Some(open) = this.chooser.take() else {
                    return;
                };
                let (SearchEvent::Chose(_, key)
                | SearchEvent::ChoseHosted(_, key)
                | SearchEvent::Dismissed(key)) = event;
                if let Some(key) = key {
                    this.prefix.held = Some(Held::new(key, Modifiers::default()));
                }
                match event {
                    SearchEvent::Chose(hit, _) => this.continue_hit(hit, Some(palette), window, cx),
                    SearchEvent::ChoseHosted(hosted, _) => {
                        if &hosted.host == this.host.id() {
                            this.continue_hit(&hosted.hit, Some(palette), window, cx);
                        } else {
                            let act = HistoryAct::Continue(Box::new(hosted.hit.clone()));
                            let act = Hosted::new(hosted.host.clone(), act);
                            cx.emit(super::WindowEvent::ActOnPast(act));
                        }
                    }
                    SearchEvent::Dismissed(_) => {
                        match open.restore.filter(|_| open.over == this.leaf_in_view()) {
                            Some(handle) => this.refocus = Some(handle),
                            None => this.focus_selected = true,
                        }
                    }
                }
                this.mark_seen();
                cx.notify();
            },
        );
        self.chooser = Some(Open {
            view: entity.into(),
            restore,
            over: self.leaf_in_view(),
            _events: events,
        });
        cx.notify();
    }

    /// Shows History in the main area, or gives it the keys if it shows.
    pub(super) fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_history(None, window, cx);
    }

    /// Shows History listing the archived sessions, whatever it listed.
    pub(super) fn open_archived_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_history(None, window, cx);
        if let Some(open) = &self.history {
            open.view.update(cx, |view, cx| view.show_archived(cx));
        }
    }

    /// Shows History listing the sessions of `place`, whatever it listed.
    pub(super) fn open_history_of(
        &mut self,
        place: crate::history::filter::Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_history(None, window, cx);
        if let Some(open) = &self.history {
            open.view.update(cx, |view, cx| view.show_place(place, cx));
        }
    }

    pub(super) fn show_history(
        &mut self,
        results: Option<search::SearchResults>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal_open() {
            return;
        }
        self.traversal = None;
        self.commit_rename(cx);
        if let Some(open) = &self.history
            && results.is_none()
        {
            let handle = open.view.read(cx).query_focus(cx);
            return window.focus(&handle, cx);
        }
        self.settings = None;
        self.diagnostics = None;
        self.usage = None;
        self.archive = None;
        let machines = self.history_machines(cx);
        let own = self.host.id().clone();
        let links = Self::web_links(super::web_links::LinkFrom::History, cx);
        let view = cx.new(|cx| {
            let mut view = HistoryBrowser::new(machines, own, results, window, cx);
            view.set_web_links(links);
            view
        });
        let events = cx.subscribe_in(
            &view,
            window,
            |this, _, event: &HistoryEvent, window, cx| match event {
                HistoryEvent::Act(act) => this.act_on_past(act.clone(), window, cx),
                HistoryEvent::Recover(project, hit) => {
                    this.pending_sheet = Some(PendingSheet::Recover(project.clone(), hit.clone()));
                    cx.notify();
                }
                HistoryEvent::CopyLink(session) => this.copy_session_link(*session, cx),
                HistoryEvent::Delete(hit) => {
                    this.pending_sheet = Some(PendingSheet::DeleteHistory(hit.clone()));
                    cx.notify();
                }
                HistoryEvent::Close => this.close_page(cx),
            },
        );
        self.history = Some(OpenHistory {
            view,
            _events: events,
        });
        self.refresh_status(cx);
        cx.notify();
    }

    /// Shows the settings page in the main area, or gives it the keys if
    /// it shows. Settings always belong to `HostId::Local`.
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_open() {
            return;
        }
        if !self.host.id().is_local() {
            cx.emit(super::WindowEvent::OpenSettings(
                super::SettingsRequest::General,
            ));
            return;
        }
        self.traversal = None;
        self.commit_rename(cx);
        if let Some(open) = &self.settings {
            let handle = open.view.focus_handle(cx);
            return window.focus(&handle, cx);
        }
        self.history = None;
        self.diagnostics = None;
        self.usage = None;
        self.archive = None;
        let hub = self.hub.clone();
        let view = cx.new(|cx| SettingsPage::new(hub, window, cx));
        let events = cx.subscribe_in(
            &view,
            window,
            |this, _, event: &SettingsEvent, window, cx| match event {
                SettingsEvent::Diagnostics => this.open_diagnostics(window, cx),
                SettingsEvent::SelectTheme(target) => this.pick_theme(*target, false, window, cx),
                SettingsEvent::OpenConfig(line) => this.open_config(*line, cx),
                SettingsEvent::OpenProblem(problem) => this.open_config_problem(problem, cx),
                SettingsEvent::OpenProgram(path) => this.edit_file(path.into(), None, None, cx),
                SettingsEvent::ProgramRemoved(file) => {
                    this.toast(format!("{file} is in the Trash"), None, cx)
                }
                SettingsEvent::AskForStatusItem => this.ask_for_status_item(cx),
                SettingsEvent::Close => {
                    this.close_page(cx);
                    cx.emit(super::WindowEvent::SettingsClosed);
                }
            },
        );
        window.focus(&view.focus_handle(cx), cx);
        self.settings = Some(OpenSettings {
            view,
            _events: events,
        });
        self.refresh_status(cx);
        cx.notify();
    }

    /// Shows the settings page at `section`.
    pub(super) fn open_settings_at(
        &mut self,
        section: crate::settings::Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.host.id().is_local() {
            cx.emit(super::WindowEvent::OpenSettings(
                super::SettingsRequest::Section(section),
            ));
            return;
        }
        self.open_settings(window, cx);
        if let Some(open) = &self.settings {
            open.view.update(cx, |page, cx| page.show(section, cx));
        }
    }

    /// Shows the settings page at the project roots.
    pub(super) fn open_project_roots(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_at(crate::settings::Section::Projects, window, cx);
    }

    /// Opens the settings' project roots with the root sheet over them.
    pub(super) fn add_project_root(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.host.id().is_local() {
            cx.emit(super::WindowEvent::OpenSettings(
                super::SettingsRequest::AddProjectRoot,
            ));
            return;
        }
        self.open_project_roots(window, cx);
        if let Some(open) = &self.settings {
            open.view.update(cx, |page, cx| page.add_root(window, cx));
        }
    }

    /// Shows Settings → Servers focused on `server_id`.
    pub(super) fn open_server_settings(
        &mut self,
        server_id: crate::hosts::ServerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.host.id().is_local() {
            cx.emit(super::WindowEvent::OpenSettings(
                super::SettingsRequest::Server(server_id),
            ));
            return;
        }
        self.open_settings(window, cx);
        if let Some(open) = &self.settings {
            open.view.update(cx, |page, cx| {
                page.focus_server(server_id, cx);
            });
        }
    }

    /// Opens Settings → Servers with the Add server modal open.
    pub(super) fn add_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.host.id().is_local() {
            cx.emit(super::WindowEvent::OpenSettings(
                super::SettingsRequest::AddServer,
            ));
            return;
        }
        self.open_settings(window, cx);
        if let Some(open) = &self.settings {
            open.view.update(cx, |page, cx| {
                page.open_add_server(window, cx);
            });
        }
    }

    /// Whether a page shows in the main area.
    pub(super) fn page_open(&self) -> bool {
        self.history.is_some()
            || self.settings.is_some()
            || self.diagnostics.is_some()
            || self.usage.is_some()
            || self.archive.is_some()
    }

    /// Shows the changes panel and gives it the keys, or hides it wherever
    /// the keys are.
    pub(super) fn toggle_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.changes.as_ref().is_some_and(|c| c.open) {
            return self.close_changes(cx);
        }
        let changes = self.changes.get_or_insert_with(|| {
            let links = Self::web_links(super::web_links::LinkFrom::Changes, cx);
            let host = self.host.clone();
            let kept = crate::kept::take_comments(host.id(), cx);
            let view = cx.new(|cx| {
                let mut view = ChangesView::new_for_host(host, cx);
                view.set_web_links(links);
                view.restore_comments(kept.unwrap_or_default(), cx);
                view
            });
            let events = cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
                ChangesEvent::Quote(session, text) => {
                    let Some(chat) = this.selected_chat().cloned() else {
                        return;
                    };
                    if this.shown_changes().is_none()
                        || chat.read(cx).session() != *session
                        || chat.read(cx).mode() != crate::chat::Mode::Active
                        || chat.read(cx).rewinding()
                    {
                        return;
                    }
                    if this.changes_maximised() {
                        this.maximise_changes(Some(false), window, cx);
                    }
                    this.focus_selected = false;
                    chat.update(cx, |chat, cx| chat.append_quote(text, window, cx));
                }
                ChangesEvent::Close => this.close_changes(cx),
                ChangesEvent::Maximise(max) => this.maximise_changes(Some(*max), window, cx),
                ChangesEvent::SetUpGit(project) => this.set_up_git(project, cx),
                ChangesEvent::FileMenu(asked) => this.open_file_menu(asked, cx),
                ChangesEvent::Viewed(path) => this.note_opened(path, cx),
                ChangesEvent::Edit => this.edit_in_view(cx),
                ChangesEvent::Copy(text) | ChangesEvent::NoCommit(text) => {
                    this.copy(text.clone(), cx)
                }
                ChangesEvent::CommitMenu(of, at) => this.sidebar_event(
                    SidebarEvent::OpenMenu(
                        crate::sidebar::menu::MenuTarget::Commit((**of).clone()),
                        *at,
                    ),
                    cx,
                ),
                ChangesEvent::CommentMenu(of, at) => this.sidebar_event(
                    SidebarEvent::OpenMenu(
                        crate::sidebar::menu::MenuTarget::Comment((**of).clone()),
                        *at,
                    ),
                    cx,
                ),
                ChangesEvent::ShowTurn {
                    session,
                    prompt,
                    title,
                } => this.show_prompt(*session, *prompt, title, cx),
                ChangesEvent::ShowChat(session) => {
                    let mention = chasm_model::SessionMention {
                        session: *session,
                        turn: None,
                    };
                    this.uncover_panes(cx);
                    if let Err(why) = this.show_session_link(mention, cx) {
                        this.hint(why, cx);
                    }
                }
                ChangesEvent::Said { text, undo } => {
                    let undo = undo.clone().map(ToastAction::UndoGit);
                    this.toast(text.clone(), undo, cx);
                }
                ChangesEvent::Undone(id) => this.retire_undo(*id, cx),
                ChangesEvent::Acting => {
                    if matches!(this.notice, Some(Notice::Refused(_))) {
                        this.notice = None;
                        cx.notify();
                    }
                }
                ChangesEvent::Failed(why) => {
                    this.notice = Some(Notice::Refused(why.clone()));
                    cx.notify();
                }
                ChangesEvent::Rebase(worktree, seen) => {
                    this.start_rebase(worktree.clone(), Some(seen.clone()), cx)
                }
                ChangesEvent::Merge(worktree) => this.merge_worktree_in(worktree.clone(), cx),
                ChangesEvent::MergeAndRemove(worktree) => {
                    this.pending_sheet = Some(PendingSheet::Remove {
                        worktree: worktree.clone(),
                        merge: true,
                    });
                    cx.notify();
                }
                ChangesEvent::CreatePullRequest(worktree) => {
                    this.create_pull_request_in(worktree.clone(), cx)
                }
                ChangesEvent::ChatStarting(id, worktree) => {
                    this.show_starting(*id, worktree.clone(), cx)
                }
                ChangesEvent::StartToCommit(worktree) => this.start_to_commit(worktree.clone(), cx),
                ChangesEvent::ChangeBase(worktree, at) => {
                    this.ask_base_branches(worktree.clone(), *at, cx)
                }
                ChangesEvent::SignIn(worktree, command) => this.agent_popup(
                    worktree.clone(),
                    worktree.path.clone(),
                    "Sign in to GitHub".to_owned(),
                    command.clone(),
                    super::command_popup::Then::ReadReview,
                    cx,
                ),
                ChangesEvent::EditAt(path, line, worktree) => {
                    this.edit_file(path.clone(), *line, Some(worktree), cx)
                }
                ChangesEvent::BringBack(worktree) => {
                    this.pending_sheet = Some(super::PendingSheet::BringBack {
                        worktree: worktree.clone(),
                    });
                    cx.notify();
                }
            });
            let kept = vec![
                cx.observe(&view, |this, _, cx| this.keep_comments(cx)),
                cx.subscribe(&view.read(cx).editor(), |this, _, event, cx| {
                    if matches!(event, chasm_editor::EditorEvent::Edited) {
                        this.keep_comments(cx);
                    }
                }),
            ];
            Changes {
                view,
                open: false,
                max: false,
                keeping: None,
                _events: events,
                _kept: kept,
            }
        });
        changes.open = true;
        let view = changes.view.clone();
        // The panel takes the browser's place beside the chat.
        self.unmaximise_beside(cx);
        view.update(cx, |view, cx| view.set_watching(true, cx));
        // Showing again, it reads the changes again.
        if !self.aim_changes(cx) {
            view.update(cx, |view, cx| view.refresh(cx));
        }
        window.focus(&view.focus_handle(cx), cx);
        self.keep_comments(cx);
        cx.notify();
    }

    /// Shows the file a chat cites in the changes panel, aimed at the
    /// chat's worktree, and gives the panel the keys.
    pub(super) fn open_file(
        &mut self,
        open: &crate::chat::OpenFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.changes_for_chat(&open.worktree, window, cx) {
            view.update(cx, |view, cx| {
                view.open_file(open.path.clone(), open.line, cx)
            });
            self.focus_panel(&view, window, cx);
        }
    }

    /// Shows a commit a chat names in the changes panel, aimed at the
    /// chat's worktree, and gives the panel the keys.
    pub(super) fn open_commit(
        &mut self,
        open: &crate::chat::OpenCommit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.changes_for_chat(&open.worktree, window, cx) {
            view.update(cx, |view, cx| view.show_commit(open.commit.clone(), cx));
            self.focus_panel(&view, window, cx);
        }
    }

    /// Shows what a turn of a chat changed in the changes panel, aimed at
    /// the chat's worktree, and gives the panel the keys.
    pub(super) fn open_turn_changes(
        &mut self,
        open: &crate::chat::OpenTurnChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.changes_for_chat(&open.worktree, window, cx) {
            let scope = chasm_protocol::ChangeScope::Turn {
                session: open.session,
                prompt: open.prompt,
            };
            view.update(cx, |view, cx| {
                view.show_scope(scope, cx);
                if let Some(file) = open.file.clone() {
                    view.show_turn_file(file, cx);
                }
            });
            self.focus_panel(&view, window, cx);
        }
    }

    /// The changes panel, opened and aimed at a chat's `worktree`.
    fn changes_for_chat(
        &mut self,
        worktree: &WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Entity<ChangesView>> {
        self.close_page(cx);
        if !self.changes.as_ref().is_some_and(|c| c.open) {
            self.toggle_changes(window, cx);
        }
        self.aim_changes_at(Some(worktree.clone()), cx);
        self.shown_changes().cloned()
    }

    /// Shows the file a chat links to, on the machine the chat runs on, in
    /// the changes panel's viewer, over the changes until the panel closes,
    /// and gives the panel the keys. A video of this machine plays in the system's default app instead,
    /// or is revealed if it is marked executable.
    pub(super) fn view_file(
        &mut self,
        view: &crate::chat::ViewFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::chat::attachments::video;
        let here = self.host.id().is_local();
        if here && video::is_video_path(&view.path) && view.path.is_file() {
            video::open(&view.path, cx);
            return;
        }
        self.close_page(cx);
        if !self.changes.as_ref().is_some_and(|c| c.open) {
            self.toggle_changes(window, cx);
        }
        if view.worktree.is_some() {
            self.aim_changes_at(view.worktree.clone(), cx);
        }
        let Some(panel) = self.shown_changes().cloned() else {
            return;
        };
        panel.update(cx, |panel, cx| {
            panel.view_local(view.path.clone(), view.line, cx)
        });
        self.focus_panel(&panel, window, cx);
    }

    /// Gives the changes panel, showing what a link in the chat opened,
    /// the keys. The click on the link doesn't hand them back to the
    /// chat's composer.
    fn focus_panel(
        &mut self,
        panel: &gpui::Entity<ChangesView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_selected = false;
        window.focus(&panel.focus_handle(cx), cx);
    }

    /// Shows the changes panel on `worktree`'s `scope`, and gives it the
    /// keys.
    pub(super) fn open_changes_at(
        &mut self,
        worktree: WorktreeRef,
        scope: chasm_protocol::ChangeScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.open_changes(worktree, window, cx) {
            view.update(cx, |view, cx| view.show_scope(scope, cx));
        }
    }

    /// Opens the changes panel on `worktree` at the `count` commits a merge
    /// brought, `last` being the last of them.
    pub(super) fn open_merge(
        &mut self,
        worktree: WorktreeRef,
        last: chasm_protocol::HistoryCommit,
        count: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = self.host.id().clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut run = vec![last];
            while (run.len() as u64) < count {
                // The commits of a branch merged into this one count too,
                // so where the run starts can't be told.
                let [parent] = &run[run.len() - 1].parents[..] else {
                    run.truncate(1);
                    break;
                };
                let (at, named) = (worktree.clone(), vec![parent.clone()]);
                let read =
                    cx.update(|_, cx| crate::chat::commit_links::lookup_on(&host, at, named, cx));
                let Ok(read) = read else { return };
                match read.await.and_then(|mut found| found.pop()?) {
                    Some(commit) => run.push(commit),
                    None => {
                        run.truncate(1);
                        break;
                    }
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(view) = this.open_changes(worktree, window, cx) {
                    view.update(cx, |view, cx| view.show_run(run, cx));
                }
            });
        })
        .detach();
    }

    /// Opens the changes panel on `worktree` at the first review comment of
    /// its pull request, in place of what floats over the panes.
    pub(super) fn open_review(
        &mut self,
        worktree: WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // It chose a worktree, as picking a row does.
        if self.chooser.take().is_some() && self.picker_from.take().is_some() {
            cx.emit(super::WindowEvent::PickerEnded { back_to: None });
        }
        self.close_processes(cx);
        if self.review_elsewhere(&worktree, cx) {
            return cx.notify();
        }
        if let Some(view) = self.open_changes(worktree, window, cx) {
            view.update(cx, |view, cx| view.show_review(cx));
        }
    }

    /// Opens the review comments asked for of another profile's worktree,
    /// once that profile shows.
    pub(super) fn open_wanted_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switch_pending() {
            return;
        }
        let Some(worktree) = self.review_wanted.take() else {
            return;
        };
        if crate::workspace::gone(&self.model, &worktree) {
            return self.hint("That worktree is gone", cx);
        }
        self.open_review(worktree, window, cx);
        // Opened in a frame: shown in the next.
        cx.defer_in(window, |_, _, cx| cx.notify());
    }

    /// Opens the changes panel on `worktree` and gives it the keys.
    pub(super) fn open_changes(
        &mut self,
        worktree: WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Entity<ChangesView>> {
        self.close_page(cx);
        // The panel follows the selection. A worktree already in view, as
        // a pane header's is, stays as it is shown, loose or placed.
        if self.selected_worktree().as_ref() != Some(&worktree) {
            self.select_worktree(worktree, cx);
        }
        if !self.changes.as_ref().is_some_and(|c| c.open) {
            self.toggle_changes(window, cx);
        }
        self.aim_changes(cx);
        let view = self.shown_changes().cloned()?;
        window.focus(&view.focus_handle(cx), cx);
        Some(view)
    }

    /// Puts what is maximised over the tabs, the changes panel or a
    /// browser, back beside them, so what's selected shows.
    pub(super) fn uncover_panes(&mut self, cx: &mut Context<Self>) {
        self.unmaximise_changes(cx);
        self.unmaximise_beside(cx);
    }

    /// Puts a maximised changes panel back beside the tabs, so what's
    /// selected shows.
    pub(super) fn unmaximise_changes(&mut self, cx: &mut Context<Self>) {
        if let Some(changes) = self.changes.as_mut().filter(|c| c.max) {
            changes.max = false;
            let view = changes.view.clone();
            view.update(cx, |view, cx| view.set_maximised(false, cx));
        }
    }

    /// Hides the changes panel; what's selected takes the keys again.
    pub(super) fn close_changes(&mut self, cx: &mut Context<Self>) {
        if let Some(changes) = &mut self.changes
            && changes.open
        {
            changes.open = false;
            changes.max = false;
            (changes.view).update(cx, |view, cx| {
                view.reset_places(cx);
                view.set_watching(false, cx);
                view.set_maximised(false, cx);
            });
            self.focus_selected = true;
            self.keep_comments(cx);
            cx.notify();
        }
    }

    /// Shows the changes panel over the tabs, the sidebar staying, or
    /// back beside them; `None` toggles. It opens if hidden.
    pub(super) fn maximise_changes(
        &mut self,
        max: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.changes.as_ref().is_some_and(|c| c.open) {
            if max == Some(false) {
                return;
            }
            self.toggle_changes(window, cx);
        }
        let Some(changes) = &mut self.changes else {
            return;
        };
        changes.max = max.unwrap_or(!changes.max);
        let max = changes.max;
        let view = changes.view.clone();
        view.update(cx, |view, cx| view.set_maximised(max, cx));
        let inside = view.focus_handle(cx).contains_focused(window, cx);
        if max && !inside {
            // What had the keys is covered.
            window.focus(&view.focus_handle(cx), cx);
        } else if !max && !inside {
            self.focus_selected = true;
        }
        cx.notify();
    }

    /// Whether History, or the changes panel or browser maximised, takes
    /// the main area, so no pane of the tabs, or shown by itself, is drawn. The
    /// popup still shows over either.
    pub(super) fn panes_covered(&self) -> bool {
        self.page_open() || self.tabs_covered()
    }

    /// Whether the changes panel, a browser or a device covers the tabs.
    pub(super) fn tabs_covered(&self) -> bool {
        self.changes_maximised() || self.beside_maximised()
    }

    /// The changes panel covers the tabs.
    pub(super) fn changes_maximised(&self) -> bool {
        self.shown_changes().is_some() && self.changes.as_ref().is_some_and(|c| c.max)
    }

    /// The changes panel, while it shows: a page covers it.
    pub(super) fn shown_changes(&self) -> Option<&gpui::Entity<ChangesView>> {
        (self.changes.as_ref())
            .filter(|c| c.open && !self.page_open())
            .map(|c| &c.view)
    }

    /// Points the changes panel at the selected worktree and the agent its
    /// comments go to: the selected agent if it works there, else the one
    /// there that was active last.
    /// True if the panel asked for its changes.
    pub(super) fn aim_changes(&mut self, cx: &mut Context<Self>) -> bool {
        self.aim_changes_at(self.selected_worktree(), cx)
    }

    /// Closes the changes panel once the worktree it shows, that of the run
    /// in view, is gone, as after a merge. For a frame's drawing, before it
    /// aims the panel: one opened on such a run stays.
    pub(super) fn close_changes_of_gone_run(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.shown_changes().cloned() else {
            return;
        };
        if self.selected_worktree().is_some() {
            return;
        }
        let run = (self.chat_in_view())
            .and_then(|id| self.model.agent(id))
            .and_then(|a| Some(a.run_of?.1));
        let tree = run.and_then(|run| {
            let mut runs = (self.all.automations.iter())
                .flat_map(crate::sidebar::automations::runs)
                .chain(&self.automations.list.loaded);
            let of_run = runs.find(|r| crate::workspace::RunKey::of(&r.id) == Some(run))?;
            of_run.worktree.clone()
        });
        if tree.is_some() && tree.as_deref() == view.read(cx).worktree_path() {
            view.update(cx, |view, cx| view.set_target(None, None, cx));
            self.close_changes(cx);
        }
    }

    /// Points the changes panel at `worktree`, as [`Self::aim_changes`]
    /// does at the selected one.
    fn aim_changes_at(&mut self, worktree: Option<WorktreeRef>, cx: &mut Context<Self>) -> bool {
        let Some(view) = self.shown_changes().cloned() else {
            return false;
        };
        let folder = worktree.as_ref().and_then(|w| {
            let project = self.model.projects.iter().find(|p| p.id == w.project)?;
            project.kind.is_folder().then(|| crate::changes::NoGit {
                project: project.id.clone(),
                name: project.name.clone(),
                path: w.path.clone(),
                home: project.kind == chasm_protocol::ProjectKind::Home,
            })
        });
        let target = self
            .selected_chat()
            .map(|chat| chat.read(cx))
            .filter(|chat| self.selected_worktree() == worktree && !chat.rewinding())
            .map(|chat| chat.session());
        view.update(cx, |view, cx| {
            view.set_quote_target(target, cx);
            view.set_folder(folder.clone(), cx);
        });
        // A folder's changes aren't asked for.
        let worktree = worktree.filter(|_| folder.is_none());
        let selected = self.chat_in_view();
        let recipient = worktree.as_ref().and_then(|w| {
            let here = |a: &&AgentRow| self.takes_comments(a, w);
            let row = (selected.and_then(|id| self.model.agent(id)))
                .filter(here)
                .or_else(|| {
                    (self.model.agents().filter(here)).max_by_key(|a| a.last_activity_ms)
                })?;
            Some(recipient(row))
        });
        let offered = (worktree.as_ref())
            .filter(|_| view.read(cx).has_comments())
            .map(|w| self.offered(w, cx))
            .unwrap_or_default();
        let titles = (self.model.agents())
            .filter(|a| a.worktree.is_some() && a.worktree == worktree)
            .map(|a| (a.id, a.title.clone()))
            .collect();
        let chat = self.selected_chat().map(|chat| chat.downgrade());
        let sent_to = view.read(cx).sent_to();
        // While chasmd is away they are called what they were.
        let names = (sent_to.is_empty() || self.index_current(cx)).then(|| {
            (sent_to.into_iter())
                .map(|id| {
                    let row = self
                        .all
                        .agent(id)
                        .filter(|_| !self.gone.sessions.contains(&id));
                    let name = row.map(|row| crate::changes::ChatName {
                        title: row.title.clone(),
                        archived: row.archived(),
                        starting: crate::actions::prompts::starting(&row.status),
                    });
                    (id, name)
                })
                .collect()
        });
        let standing = (worktree.as_ref())
            .map(|w| self.standing(w, cx))
            .unwrap_or_default();
        view.update(cx, |view, cx| {
            view.set_agents(titles, chat, cx);
            view.set_offered(offered, cx);
            if let Some(names) = names {
                view.set_chat_names(names, cx);
            }
            let asked = view.set_target(worktree, recipient, cx);
            view.set_standing(standing, cx);
            asked
        })
    }

    /// Whether `agent` can get comments on `worktree`'s changes: it works
    /// there and isn't being archived.
    fn takes_comments(&self, agent: &AgentRow, worktree: &WorktreeRef) -> bool {
        agent.worktree.as_ref() == Some(worktree)
            && !agent.archived()
            && !self.gone.sessions.contains(&agent.id)
    }

    /// Who can get comments on `worktree`'s changes: its chats, in the
    /// sidebar's order and then those it doesn't list, such as snoozed ones,
    /// or a new one.
    fn offered(&self, worktree: &WorktreeRef, cx: &App) -> crate::changes::Offered {
        let mut rows = self.focus_model(cx).agents_in(worktree);
        rows.extend(self.model.agents());
        let mut seen = HashSet::new();
        rows.retain(|a| self.takes_comments(a, worktree) && seen.insert(a.id));
        let now = sidebar::now_ms();
        let as_of = self.hub.read(cx).as_of();
        let chats = rows.into_iter().map(|row| crate::changes::Chat {
            to: recipient(row),
            glyph: sidebar::agent_glyph_as_of(Some(row), as_of),
            detail: match row.status {
                SessionStatus::Working {} if as_of.lost() => "was working".to_owned(),
                SessionStatus::Working {} => "working".to_owned(),
                SessionStatus::Blocked {} => "waiting".to_owned(),
                _ => sidebar::ago(row.changed_at_ms(), now),
            },
            worker: row.parent.is_some(),
        });
        crate::changes::Offered {
            chats: chats.collect(),
            new: Some(self.new_harness(Some(&worktree.project), cx)),
        }
    }

    /// Shows the chat that action `id` starts in `worktree`, unless the user
    /// has gone elsewhere by then.
    fn show_starting(&mut self, id: ActionId, worktree: WorktreeRef, cx: &mut Context<Self>) {
        self.notice = None;
        if self.shown_worktree() == Some(&worktree) {
            let ahead = ChatAhead::new(&AgentIntent::Chat);
            self.await_chat(Some(id), ahead, Spot::Tab, cx);
        }
        let me = cx.weak_entity();
        self.hub.update(cx, |hub, _| {
            hub.on_acked(id, me, move |this: &mut Self, id, result, cx| {
                match result {
                    ActResult::Done {
                        created: Some(Created::Session { session }),
                        ..
                    } => {
                        this.chat_made(id, session);
                        if this.shown_worktree() == Some(&worktree) {
                            this.show(Selection::Agent(session), cx);
                        }
                    }
                    _ => this.ask_refused(id, cx),
                }
                cx.notify();
            })
        });
    }

    /// What the changes panel can't tell of `worktree` by itself.
    fn standing(&self, worktree: &WorktreeRef, cx: &App) -> crate::changes::Standing {
        use chasm_protocol::MergeState;
        let merge = self.worktree_merge(worktree).map(|m| &m.state);
        let busy = match (self.branch_busy(worktree), merge) {
            (Some(BranchBusy::Rebasing), _) => Some("rebasing"),
            (_, Some(MergeState::Queued { .. })) => Some("waiting to merge"),
            (_, Some(MergeState::Running { hook: Some(_), .. })) => Some("running the checks"),
            (Some(BranchBusy::Merging), _) | (_, Some(MergeState::Running { .. })) => {
                Some("merging")
            }
            _ => None,
        };
        let group = self.model.worktree(worktree).map(|(_, group)| group);
        let at_work = |a: &&AgentRow| {
            matches!(
                a.status,
                SessionStatus::Working {} | SessionStatus::Blocked {}
            )
        };
        crate::changes::Standing {
            offline: !self.hub.read(cx).state().can_act(),
            pr: group.and_then(|g| g.pr.clone()),
            busy: busy.map(str::to_owned),
            landed: matches!(merge, Some(MergeState::Landed { .. })),
            working: group
                .and_then(|g| g.agents.iter().find(at_work))
                .map(|a| crate::harness::short_name(a.harness)),
            starts: (group.is_some_and(|g| g.agents.iter().all(|a| a.archived())))
                .then(|| crate::harness::short_name(self.new_harness(Some(&worktree.project), cx))),
            branch: group.filter(|g| !g.detached).map(|g| g.label.clone()),
            head: group.and_then(|g| g.head.clone()),
            commits: group.map_or(0, |g| g.commits as usize),
        }
    }

    /// Stops showing a page, so what's selected takes
    /// the keys again.
    pub(super) fn close_page(&mut self, cx: &mut Context<Self>) {
        if self.page_open() {
            let had_settings = self.settings.take().is_some();
            self.history = None;
            self.diagnostics = None;
            self.usage = None;
            self.archive = None;
            self.focus_selected = true;
            if had_settings {
                cx.emit(super::WindowEvent::ClearSettingsReturn);
            }
            self.refresh_status(cx);
            cx.notify();
        }
    }

    /// Starts a chasm session of its own continuing a past session: a
    /// Claude one from its last reply, another whole. The past session
    /// stays as it was.
    pub(super) fn fork_hit(&mut self, hit: &HistoryHit, cx: &mut Context<Self>) {
        if !self.lists_current(cx) {
            return self.hint("chasmd isn't connected; nothing can start now.", cx);
        }
        if let Some(why) = &hit.no_fork {
            return self.hint(format!("This session can't be forked: {why}."), cx);
        }
        let Some(cwd) = hit.cwd.clone() else {
            return self.hint("The agent didn't record where this session ran.", cx);
        };
        if self.host.id().is_local() && !std::path::Path::new(&cwd).is_dir() {
            return self.hint("The directory this session ran in is gone.", cx);
        }
        if self.new_agent.is_some() {
            return;
        }
        let action = Action::NewSession {
            parent: None,
            cwd,
            harness: hit.harness,
            resume: Some(hit.native_id.clone()),
            fork: true,
            ask_approvals: false,
            model: None,
            effort: None,
            mode: None,
            last_picked: false,
        };
        self.notice = None;
        self.start_agent(action, AgentIntent::Chat, cx);
        cx.notify();
    }

    /// Continues a past session the search found ([`Self::open_hit`]), or
    /// shows it in History while its directory is missing.
    pub(super) fn continue_hit(
        &mut self,
        hit: &HistoryHit,
        palette: Option<&gpui::Entity<SearchPalette>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host.id().is_local() && search::missing_directory(hit) {
            if palette.is_none()
                && let Some(open) = &self.history
            {
                open.view.update(cx, |view, cx| view.missing(hit, cx));
            } else {
                let results = match palette {
                    Some(palette) => palette.read(cx).results(hit, cx),
                    None => search::SearchResults {
                        query: String::new(),
                        hits: Vec::new(),
                        everywhere: false,
                        selected: hit.clone(),
                    },
                };
                self.show_history(Some(results), window, cx);
            }
            return;
        }
        self.focus_selected = true;
        if !self.lists_current(cx) {
            return self.hint("chasmd isn't connected; nothing can start now.", cx);
        }
        self.open_hit(hit, cx);
    }

    fn chose(&mut self, target: Target, opens: Opens, cx: &mut Context<Self>) {
        self.focus_selected = true;
        if let Target::OpenRemoteProject(server_id) = target {
            cx.emit(super::WindowEvent::OpenRemoteProject(server_id));
            return;
        }
        if let Target::CopyFromLocal(server_id) = target {
            cx.emit(super::WindowEvent::CopyFromLocal(server_id));
            return;
        }
        if !self.lists_current(cx) {
            return self.hint("chasmd isn't connected; the layout can't change now.", cx);
        }
        let shown = self.loose.is_none()
            && match &target {
                Target::Worktree(worktree) => self.worktree.as_ref() == Some(worktree),
                Target::Tab(worktree, window) => (self.tab.as_ref())
                    .is_some_and(|t| t.worktree == *worktree && t.window.id == *window),
                _ => false,
            };
        if let Some(selection) = self.selected().filter(|_| shown) {
            self.picked_again(selection, cx);
        }
        match target {
            Target::NewShell(worktree) => self.open_in(worktree, opens, cx),
            Target::OpenRepo(path) => self.open_repo(path, opens, cx),
            Target::Worktree(worktree) => self.select_worktree(worktree, cx),
            Target::Tab(worktree, window) => self.select_tab_of(worktree, window, cx),
            Target::Project(project) if self.current_project().as_ref() == Some(&project) => {
                self.close_page(cx)
            }
            Target::Project(project) => self.switch_project(project, cx),
            // The chooser makes the project, or does what its actions
            // do, before it ends.
            Target::OpenRemoteProject(_)
            | Target::CopyFromLocal(_)
            | Target::Create { .. }
            | Target::Unusable(_)
            | Target::OpenFolder
            | Target::AddRoot
            | Target::AddSuggestedRoot(_) => {}
        }
    }

    /// Shows tab `window` of `worktree`, which needn't be the one shown,
    /// nor the profile shown's.
    pub(super) fn select_tab_of(
        &mut self,
        worktree: WorktreeRef,
        window: chasm_model::WindowId,
        cx: &mut Context<Self>,
    ) {
        if self.worktree_elsewhere(&worktree, Some(window), cx) {
            return;
        }
        self.layout(
            LayoutAction::SelectTab {
                target: workspace::target(&worktree),
                window,
            },
            cx,
        );
        self.select_worktree(worktree, cx);
    }

    /// Opens the worktree in the editor or reveals it in the file manager, saying why if it can't.
    pub(super) fn open_worktree(
        &mut self,
        worktree: &WorktreeRef,
        how: OpenIn,
        cx: &mut Context<Self>,
    ) {
        if !self.host.id().is_local() {
            if how == OpenIn::Editor {
                return self.edit_on_server(&worktree.path, None, true, cx);
            }
            let what = crate::open_in::REVEAL;
            return self.hint(format!("{what} isn't available on remote servers."), cx);
        }
        let path = std::path::PathBuf::from(&worktree.path);
        match how {
            _ if !path.is_dir() => self.hint(format!("{} doesn't exist", path.display()), cx),
            OpenIn::FileManager => crate::shell::reveal(&path, cx),
            OpenIn::Editor => self.edit(path, None, Some(worktree), cx),
        }
    }

    /// Opens a changed file's menu where it was asked for.
    pub(super) fn open_file_menu(
        &mut self,
        asked: &crate::file_actions::FileMenuRequested,
        cx: &mut Context<Self>,
    ) {
        let target = crate::sidebar::menu::MenuTarget::File(asked.file.clone());
        self.sidebar_event(SidebarEvent::OpenMenu(target, asked.at), cx);
    }

    /// Opens an image's menu where it was asked for.
    pub(super) fn open_image_menu(
        &mut self,
        asked: &crate::file_actions::ImageMenuRequested,
        cx: &mut Context<Self>,
    ) {
        let target = crate::sidebar::menu::MenuTarget::Image {
            image: asked.image.clone(),
            source: asked.source.clone(),
        };
        self.sidebar_event(SidebarEvent::OpenMenu(target, asked.at), cx);
    }

    /// Opens the file at `path` on `host` in the editor at `line` or reveals
    /// it in the file manager, saying so if it's gone.
    pub(super) fn open_changed_file(
        &mut self,
        host: &crate::hosts::HostId,
        path: &str,
        line: Option<u32>,
        how: OpenIn,
        cx: &mut Context<Self>,
    ) {
        if !host.is_local() {
            if how == OpenIn::Editor {
                return self.edit_on_server(path, line, false, cx);
            }
            let what = crate::open_in::REVEAL;
            return self.hint(format!("{what} isn't available on remote servers."), cx);
        }
        let path = std::path::PathBuf::from(path);
        match how {
            _ if !path.exists() => {
                let shown = crate::paths::tilde(&path.display().to_string());
                self.hint(format!("{shown} doesn't exist"), cx)
            }
            OpenIn::FileManager => crate::shell::reveal(&path, cx),
            OpenIn::Editor => self.edit_file(path, line, None, cx),
        }
    }

    /// The file the changes panel shows, if it is open.
    pub(super) fn file_in_view(&self, cx: &App) -> Option<crate::changes::InView> {
        self.shown_changes()?.read(cx).file_in_view()
    }

    /// Whether the changes panel has the keys.
    pub(super) fn panel_has_keys(&self, window: &Window, cx: &App) -> bool {
        (self.shown_changes()).is_some_and(|c| c.focus_handle(cx).contains_focused(window, cx))
    }

    /// Opens the file the changes panel shows in the editor, at the line
    /// in view.
    pub(super) fn edit_in_view(&mut self, cx: &mut Context<Self>) {
        if let Some((path, line, worktree)) = self.file_in_view(cx) {
            self.edit_file(path, line, worktree.as_ref(), cx);
        }
    }

    /// Opens a path a prompt outside a chat mentions, as a chat's link to
    /// it opens: in the editor if asked, else a document or file in the
    /// changes panel's viewer, HTML in the browser, an image in the
    /// default app, and a folder or anything else in the file manager;
    /// saying so if it doesn't exist. HTML and images marked executable
    /// open in the viewer, as the system could run them, and so does
    /// anything on a server.
    pub(super) fn open_mentioned(
        &mut self,
        open: &crate::chat::OpenMentioned,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::chat::file_links::{is_html, is_image};
        let path = &open.path;
        if !self.host.id().is_local() {
            if open.edit {
                return self.edit_file(path.clone(), None, None, cx);
            }
            let view = crate::chat::ViewFile {
                worktree: None,
                path: path.clone(),
                line: None,
            };
            return self.view_file(&view, window, cx);
        }
        let Ok(meta) = std::fs::metadata(path) else {
            let shown = crate::paths::tilde(&path.display().to_string());
            return self.hint(format!("{shown} doesn't exist"), cx);
        };
        match () {
            _ if !crate::open_in::viewable_file(path, &meta) => crate::shell::reveal(path, cx),
            _ if open.edit => self.edit_file(path.clone(), None, None, cx),
            _ if (is_html(path) || is_image(path)) && crate::open_in::plain_file(path, &meta) => {
                crate::chat::file_links::open_externally(path, cx)
            }
            _ => {
                let view = crate::chat::ViewFile {
                    worktree: None,
                    path: path.clone(),
                    line: None,
                };
                self.view_file(&view, window, cx);
            }
        }
    }

    /// Uses the keys, popups and scripts of `interaction`.
    pub(super) fn set_interaction(&mut self, interaction: Interaction, cx: &mut Context<Self>) {
        self.keymap = Keymap::new(&interaction);
        self.interaction = interaction;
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

    /// Has a server's shell follow [`OwnInteraction`].
    pub(super) fn follow_own_interaction(&mut self, cx: &mut Context<Self>) {
        let take = |this: &mut Self, cx: &mut Context<Self>| {
            if let Some(OwnInteraction(own)) = cx.try_global::<OwnInteraction>().cloned()
                && own != this.interaction
            {
                this.set_interaction(own, cx);
            }
        };
        take(self, cx);
        cx.observe_global::<OwnInteraction>(take).detach();
    }

    /// Opens the file `problem` is in, at its line.
    pub(super) fn open_config_problem(
        &mut self,
        problem: &chasm_config::Diagnostic,
        cx: &mut Context<Self>,
    ) {
        match self.app_config(cx) {
            Some(config) if problem.file.is_some() => {
                let path = problem.path(&config.path);
                match self.host.id().is_local() {
                    true => self.edit(path.into(), problem.line, None, cx),
                    false => self.edit_on_server(&path.to_string(), problem.line, false, cx),
                }
            }
            _ => self.open_config(problem.line, cx),
        }
    }

    /// Opens the config file in the editor, at `line` if the editor takes
    /// one.
    pub(super) fn open_config(&mut self, line: Option<u32>, cx: &mut Context<Self>) {
        if !self.host.id().is_local() {
            return self.open_server_config(line, cx);
        }
        match self.app_config(cx) {
            Some(config) => {
                // A config that was never written is made empty to edit.
                let path = std::path::PathBuf::from(config.path);
                if !path.exists() {
                    let made = path
                        .parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .and_then(|()| std::fs::write(&path, ""));
                    if let Err(e) = made {
                        return self.hint(format!("Can't create {}: {e}", path.display()), cx);
                    }
                }
                self.edit(path, line, None, cx)
            }
            None => self.hint("chasmd hasn't sent the config file's place yet.", cx),
        }
    }

    /// Opens the server's config file in this machine's editor, as its other
    /// files open.
    fn open_server_config(&mut self, line: Option<u32>, cx: &mut Context<Self>) {
        if let Some(why) = self.editor_blocked(false, cx) {
            return self.hint(why, cx);
        }
        let this = cx.weak_entity();
        let reply = move |this: &mut Self, _, body, cx: &mut Context<Self>| match body {
            Ok(FetchBody::ConfigFile { path }) => this.edit_on_server(&path, line, false, cx),
            Ok(_) => {}
            Err(e) => {
                let why = crate::sheet::fetch_error(&e);
                this.hint(format!("Can't open the server's config: {why}"), cx)
            }
        };
        self.hub.update(cx, |hub, _| {
            hub.fetch_then(FetchReq::ConfigFile {}, this, reply)
        });
    }

    /// Puts a changed file's unified diff on the clipboard, fetching it from
    /// its turn snapshot on demand when not yet loaded.
    pub(super) fn copy_file_diff(
        &mut self,
        host: Option<crate::hosts::HostId>,
        diff: crate::file_actions::FileDiff,
        cx: &mut Context<Self>,
    ) {
        match diff {
            crate::file_actions::FileDiff::Ready(diff) => {
                cx.write_clipboard(
                    gpui::ClipboardKind::Standard,
                    gpui::ClipboardItem::new_string(diff),
                );
                self.hint("Copied diff", cx);
            }
            crate::file_actions::FileDiff::Turn(turn) => {
                let crate::file_actions::TurnFileDiff {
                    worktree,
                    session,
                    prompt,
                    path,
                    old_path,
                    status,
                } = *turn;
                let what = chasm_protocol::FetchReq::ChangedFile {
                    worktree,
                    scope: chasm_protocol::ChangeScope::Turn { session, prompt },
                    path: path.clone(),
                    old_path: old_path.clone(),
                    ignore_whitespace: false,
                };
                let hub = host
                    .as_ref()
                    .and_then(|h| self.hub_of(h, cx))
                    .unwrap_or_else(|| self.hub.clone());
                let me = cx.weak_entity();
                hub.update(cx, |hub, _| {
                    hub.fetch_then(what, me, move |shell, _, body, cx| match body {
                        Ok(chasm_protocol::FetchBody::ChangedFile {
                            patch: chasm_protocol::FilePatch::Hunks { hunks, .. },
                        }) => {
                            let mut out = String::new();
                            chasm_app_chat::chat::diff::unified_patch(
                                status,
                                &path,
                                old_path.as_deref(),
                                &hunks,
                                &mut out,
                            );
                            cx.write_clipboard(
                                gpui::ClipboardKind::Standard,
                                gpui::ClipboardItem::new_string(out),
                            );
                            shell.hint("Copied diff", cx);
                        }
                        Ok(chasm_protocol::FetchBody::ChangedFile {
                            patch: chasm_protocol::FilePatch::Binary {},
                        }) => {
                            shell.hint("Binary file: no diff to copy", cx);
                        }
                        Ok(chasm_protocol::FetchBody::ChangedFile {
                            patch: chasm_protocol::FilePatch::TooLarge {},
                        }) => {
                            shell.hint("Diff too large to copy", cx);
                        }
                        Ok(chasm_protocol::FetchBody::ChangedFile {
                            patch: chasm_protocol::FilePatch::Unchanged {},
                        }) => {
                            shell.hint("No content changes to copy", cx);
                        }
                        _ => {
                            shell.hint("Couldn't copy diff", cx);
                        }
                    })
                });
            }
        }
    }

    /// Puts the pixels of the image file at `path` on the clipboard and
    /// says so, or why not.
    pub(super) fn copy_image(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let copy = crate::image_clipboard::copy(path, cx);
        cx.spawn(async move |this, cx| {
            let said = match copy.await {
                Ok(()) => "Copied image".to_owned(),
                Err(error) => error,
            };
            let _ = this.update(cx, |this, cx| this.hint(said, cx));
        })
        .detach();
    }

    /// Puts `text` on the clipboard and says so.
    pub(super) fn copy(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_clipboard(
            gpui::ClipboardKind::Standard,
            gpui::ClipboardItem::new_string(text.clone()),
        );
        self.hint(format!("Copied {text}"), cx);
    }

    /// Says `text` in the bar's place for a moment.
    pub(super) fn hint(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.hint_for(text, HINT, cx);
    }

    /// Says `text` in the bar's place for as long as `time`.
    pub(super) fn hint_for(
        &mut self,
        text: impl Into<SharedString>,
        time: Duration,
        cx: &mut Context<Self>,
    ) {
        let task: Task<()> = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(time).await;
            let _ = this.update(cx, |this, cx| {
                this.hint = None;
                cx.notify();
            });
        });
        self.hint = Some((text.into(), task));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    const PREFIX_SPACE: &str = "ctrl-f space";
    use chasm_protocol::{
        AttentionRank, AttentionReason, DaemonPhase, DaemonRow, EffectiveAttention, Row, Topic,
    };
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::*;
    use crate::fixtures::{id, of, profile_row, session};
    use crate::shell::sidebar_view::tests::{index_events, mount};
    use crate::shell::tests::{serve_chats, workspace_events_for_profile};
    use crate::sync::SyncHub;

    fn waiting(n: u8, profile: &str, rank: AttentionRank) -> Row {
        let Row::Session(mut agent) = session(n, "/a", None, SessionStatus::Idle {}) else {
            unreachable!()
        };
        agent.effective_attention = Some(EffectiveAttention {
            rank,
            reason: match rank {
                AttentionRank::NeedsYou => AttentionReason::Question {},
                AttentionRank::FinishedUnread => AttentionReason::TurnCompleted {},
            },
            cause_id: n.to_string(),
            cause_ms: i64::from(n),
        });
        of(profile, Row::Session(agent))
    }

    fn attention_queue(
        cx: &mut TestAppContext,
        mut rows: Vec<Row>,
    ) -> (Entity<Shell>, VisualTestContext) {
        let (shell, mut window_cx) = mount(cx);
        let cx = &mut window_cx;
        // After the mount's own editor bindings, as the app binds them: on
        // macOS the editor's ⌃F would otherwise outrank the prefix in the
        // composer that a jump focuses.
        cx.update(|_, cx| crate::shell::init(cx));
        rows.push(Row::Daemon(DaemonRow {
            profiles: vec![profile_row("home", "Home"), profile_row("work", "Work")],
            phase: DaemonPhase::Ready {},
            harnesses: Vec::new(),
            usage: Vec::new(),
            plugin_problem: None,
            disk_full: false,
        }));
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events_for_profile(cx, 0, vec![], Some("home".into()));
        hub.update(cx, |hub, cx| {
            let index = hub.handle(&Topic::Index {}).unwrap();
            hub.apply_events(index_events(index, true, 0, rows), cx);
            hub.apply_events(workspace, cx);
        });
        cx.run_until_parked_with_frame();
        (shell, window_cx)
    }

    #[gpui::test]
    fn last_profile_reverses_pending_switches_and_tracks_workspace_visits(cx: &mut TestAppContext) {
        let (shell, mut cx) = attention_queue(cx, vec![]);
        let cx = &mut cx;
        shell.update(cx, |s, _| {
            std::rc::Rc::make_mut(&mut s.all)
                .profiles
                .push(profile_row("third", "Third"));
            assert_eq!(s.last_profile(), Some("work"));
        });
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events_for_profile(cx, 1, vec![], Some("work".into()));
        hub.update(cx, |hub, cx| hub.apply_events(workspace, cx));
        cx.run_until_parked_with_frame();
        shell.update_in(cx, |s, window, cx| {
            for target in ["home", "work", "home"] {
                s.run(Cmd::LastProfile, window, cx);
                assert_eq!(s.switching.as_ref().unwrap().to, target);
                assert!(s.switcher.is_none());
            }
        });
    }

    #[gpui::test]
    fn next_attention_wraps_in_the_active_profile_and_restarts_on_switch(cx: &mut TestAppContext) {
        use AttentionRank::{FinishedUnread, NeedsYou};
        let (shell, mut cx) = attention_queue(
            cx,
            vec![
                waiting(1, "work", NeedsYou),
                waiting(2, "home", NeedsYou),
                waiting(3, "work", NeedsYou),
                waiting(4, "home", FinishedUnread),
                waiting(5, "work", FinishedUnread),
            ],
        );
        let cx = &mut cx;
        assert_eq!(shell.read_with(cx, |s, _| s.selected()), None);
        let attention = chasm_editor::by_platform!("shift-cmd-a", "ctrl-shift-a");
        for (keys, expected) in [(PREFIX_SPACE, 2), (attention, 4), (PREFIX_SPACE, 2)] {
            cx.simulate_keystrokes(keys);
            if keys == PREFIX_SPACE {
                cx.simulate_event(gpui::KeyUpEvent {
                    keystroke: gpui::Keystroke::parse("space").unwrap(),
                });
            }
            serve_chats(cx);
            shell.read_with(cx, |s, _| {
                assert_eq!(s.selected(), Some(Selection::Agent(id(expected))));
                assert!(s.switching.is_none());
            });
        }

        // A switch before the last jump is observed must discard its cursor.
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let workspace = workspace_events_for_profile(cx, 1, vec![], Some("work".into()));
        hub.update(cx, |hub, cx| hub.apply_events(workspace, cx));
        cx.run_until_parked_with_frame();
        cx.simulate_keystrokes(PREFIX_SPACE);
        assert_eq!(
            shell.read_with(cx, |s, _| s.selected()),
            Some(Selection::Agent(id(1)))
        );
    }

    #[gpui::test]
    fn an_attention_count_cycles_through_its_own_rank(cx: &mut TestAppContext) {
        use AttentionRank::{FinishedUnread, NeedsYou};
        let (shell, mut cx) = attention_queue(
            cx,
            vec![
                waiting(1, "home", NeedsYou),
                waiting(2, "home", FinishedUnread),
                waiting(3, "home", NeedsYou),
                waiting(4, "work", NeedsYou),
                waiting(5, "home", FinishedUnread),
            ],
        );
        let cx = &mut cx;
        // The longest waiting first, the newest unread first, as
        // next-attention goes, and only the active profile's.
        for (rank, expected) in [
            (NeedsYou, 1),
            (NeedsYou, 3),
            (NeedsYou, 1),
            (FinishedUnread, 5),
            (FinishedUnread, 2),
            (FinishedUnread, 5),
            (NeedsYou, 1),
        ] {
            shell.update(cx, |s, cx| {
                s.sidebar_event(SidebarEvent::NextAttention(rank), cx)
            });
            serve_chats(cx);
            shell.read_with(cx, |s, _| {
                assert_eq!(
                    s.selected(),
                    Some(Selection::Agent(id(expected))),
                    "{rank:?}"
                );
            });
        }
    }

    #[gpui::test]
    fn next_attention_does_not_reverse_a_pending_profile_switch(cx: &mut TestAppContext) {
        let (shell, mut cx) =
            attention_queue(cx, vec![waiting(1, "home", AttentionRank::NeedsYou)]);
        let cx = &mut cx;
        shell.update(cx, |s, cx| assert!(s.switch_profile("work", cx)));
        cx.simulate_keystrokes(PREFIX_SPACE);
        shell.read_with(cx, |s, _| {
            assert_eq!(s.switching.as_ref().unwrap().to, "work");
            assert!(s.pending_jump.is_none());
            assert_eq!(s.selected(), None);
        });
    }

    #[gpui::test]
    fn terminal_editor_opens_in_the_target_project_at_a_shared_path(cx: &mut TestAppContext) {
        use crate::fixtures::{project, worktree};

        let (shell, mut cx) = super::super::sidebar_view::tests::mount(cx);
        let cx = &mut cx;
        let path = "/shared";
        let rows = [
            project("first", "First", "/first"),
            worktree("first", path, Some("first"), false),
            project("second", "Second", "/second"),
            worktree("second", path, Some("second"), false),
        ];
        let target = WorktreeRef {
            project: chasm_protocol::ProjectId("second".into()),
            path: path.into(),
        };
        shell.update(cx, |shell, cx| {
            shell.model = std::rc::Rc::new(crate::sidebar::SidebarModel::build(&rows));
            let selected = WorktreeRef {
                project: chasm_protocol::ProjectId("selected".into()),
                path: "/selected".into(),
            };
            shell.worktree = Some(selected.clone());
            shell.test_editor = Some(crate::open_in::Planned {
                argv: vec!["/bin/vim".into()],
                terminal: true,
            });
            let edit = |shell: &mut Shell, path: &str, requested, cx: &mut Context<Shell>| {
                shell.edit(path.into(), None, requested, cx);
                shell
                    .ops
                    .ready(&chasm_client::WorkspaceView::default(), |_| {
                        crate::actions::draft::Readiness::Ready
                    })
            };
            let placed = |action: &Action, expected: &WorktreeRef| {
                matches!(
                    action,
                    Action::Layout(LayoutAction::Place {
                        target: at,
                        resource: PlaceResource::Command { cwd: None, .. },
                        ..
                    }) if &at.worktree == expected
                )
            };
            assert!(
                edit(shell, path, Some(&target), cx)
                    .iter()
                    .any(|(_, action)| placed(action, &target))
            );

            shell.model = std::rc::Rc::new(crate::sidebar::SidebarModel::build(&rows[..3]));
            shell.worktree = Some(WorktreeRef {
                project: chasm_protocol::ProjectId("first".into()),
                path: path.into(),
            });
            let actions = edit(shell, path, Some(&target), cx);
            assert!(
                !actions.iter().any(|(_, action)| matches!(
                    action,
                    Action::Layout(LayoutAction::Place { .. })
                )),
                "{actions:?}"
            );
            assert_eq!(
                shell.hint.as_ref().unwrap().0.as_ref(),
                "The requested worktree is no longer listed."
            );

            shell.worktree = Some(selected.clone());
            assert!(
                edit(shell, "/unlisted/file", None, cx)
                    .iter()
                    .any(|(_, action)| placed(action, &selected))
            );
        });
    }

    /// What the changes panel maximised covers isn't in view, for
    /// notifications and marks as on screen; the popup over it is.
    #[gpui::test]
    fn the_changes_panel_maximised_hides_the_panes_but_not_the_popup(cx: &mut TestAppContext) {
        let (shell, mut cx) = super::super::sidebar_view::tests::mount(cx);
        let cx = &mut cx;
        let id = |n: u8| -> chasm_protocol::TerminalId { format!("{n:026}").parse().unwrap() };
        shell.update(cx, |shell, cx| {
            shell.window_active = true;
            shell.window_visible = true;
            shell.loose = Some(Selection::Terminal(id(1)));
            assert_eq!(shell.visible_leaves(), [Selection::Terminal(id(1))]);

            let view = cx.new(|cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
            let _events = cx.observe(&view, |_, _, _| {});
            shell.changes = Some(Changes {
                view,
                open: true,
                max: false,
                keeping: None,
                _events,
                _kept: Vec::new(),
            });
            // Beside the tabs, it covers nothing.
            assert_eq!(shell.visible_leaves(), [Selection::Terminal(id(1))]);
            shell.changes.as_mut().unwrap().max = true;
            assert!(shell.panes_covered());
            assert_eq!(shell.visible_leaves(), []);

            shell.popup = Some(super::super::Popup {
                of: super::super::PopupOf::Worktree(WorktreeRef {
                    project: chasm_protocol::ProjectId("p".into()),
                    path: "/w".into(),
                }),
                restore: None,
                over: None,
                shown: Some((id(2), chasm_model::RunSeq(1))),
                focus: cx.focus_handle(),
                pane: None,
                focus_pane: false,
                after: None,
                command: None,
                start_grace: None,
            });
            assert_eq!(shell.visible_leaves(), [Selection::Terminal(id(2))]);
            // Left as it was found, so nothing draws a terminal it lacks.
            shell.popup = None;
            shell.changes = None;
        });
    }
}
