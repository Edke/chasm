//! Which commands can run where the window is, and the action palette
//! that lists them.
//!
//! [`Shell::blocked`] is the one place that says why a command can't run:
//! a key shows its reason as a hint, and the palette shows it on the row.

use chasm_client::View;
use chasm_model::PaneId;
use chasm_protocol::layout::{Binding, Direction, Node};
use gpui::{App, AppContext as _, Context, Modifiers, SharedString, Window};

use super::automation_commands;
use super::chosen::{ActsOn, CHOSEN_HIDDEN};
use super::keys::{OverHistory, over_history};
use super::navigation::Destination;
use super::server_ports::PortUse;
use super::{MenuFor, Rc, SessionId, Shell, WindowEvent};
use crate::hosts::Hosted;
use crate::palette::{self, Item, List, Palette, PaletteEvent, Run as Chosen, State};
use crate::prefix::{Cmd, Held};
use crate::sidebar::SidebarEvent;
use crate::sidebar::automation_acts::Act;
use crate::sidebar::automations;
use crate::themes::Target;
use crate::workspace::Selection;

/// Said where a key or a row would run what needs chasmd, when it's away.
pub(super) const CHASMD_AWAY: &str = "chasmd isn't connected; the layout can't change now.";

/// Whether `cmd` opens a chat or terminal, or goes to another one.
fn opens_or_selects(cmd: Cmd) -> bool {
    matches!(
        cmd,
        Cmd::NewShellTab
            | Cmd::NewShellIn
            | Cmd::OpenProject
            | Cmd::NewAgentTab
            | Cmd::NewAgentIn
            | Cmd::Split { .. }
            | Cmd::StepTab { .. }
            | Cmd::Tab(_)
            | Cmd::LastTab
            | Cmd::ChooseWindow
            | Cmd::StepLine { .. }
            | Cmd::Line(_)
            | Cmd::Focus(_)
            | Cmd::Navigate { .. }
            | Cmd::Cycle { .. }
            | Cmd::NextAttention
            | Cmd::Search
            | Cmd::NewWorktree
            | Cmd::OpenBranch
            | Cmd::ReopenSideChat
            | Cmd::ForkSession
            | Cmd::SwitchProject
            | Cmd::LastProject
    )
}

/// Whether `cmd` does something to the chat, terminal or tab that shows,
/// which isn't the one just asked for until that is there.
fn acts_on_shown(cmd: Cmd) -> bool {
    matches!(
        cmd,
        Cmd::RenameTab
            | Cmd::CloseTab
            | Cmd::ClosePane
            | Cmd::CloseTerminal
            | Cmd::ToggleZoom
            | Cmd::SwapCycle { .. }
            | Cmd::Swap(_)
            | Cmd::RotatePanes
            | Cmd::NextLayout
            | Cmd::Resize(_)
            | Cmd::RenameSession
            | Cmd::ArchiveSession
            | Cmd::SnoozeSession
            | Cmd::ToggleRead
            | Cmd::StopAgent
            | Cmd::StopTurn
            | Cmd::ApproveRequest
            | Cmd::DenyRequest
            | Cmd::ForkSession
            | Cmd::EditLastPrompt
            | Cmd::HandOver
            | Cmd::MoveToWorktree
            | Cmd::ChooseModel
            | Cmd::ChooseMode
            | Cmd::ChooseAgent
            | Cmd::ChooseEffort
            | Cmd::AttachFiles
    )
}

/// Said when nothing needs the user.
pub(super) const NOTHING_NEEDS_YOU: &str = "No agent is waiting or finished unread";

impl Shell {
    /// Why `cmd` can't run now, in a sentence a hint and a palette row
    /// both say; `None` if it can.
    pub(super) fn blocked(&self, cmd: Cmd, cx: &App) -> Option<SharedString> {
        let why = |text: &str| Some(SharedString::from(text.to_owned()));
        match cmd {
            Cmd::Script(i) => return self.capture_script(i, cx).err().map(SharedString::from),
            Cmd::SendPrefix
            | Cmd::Popup(_)
            | Cmd::CommandPalette
            | Cmd::Find
            | Cmd::FindNext
            | Cmd::FindPrev
            | Cmd::TerminalSelectAll
            | Cmd::TerminalClear
            | Cmd::TerminalScroll(_)
            | Cmd::TextLarger
            | Cmd::TextSmaller
            | Cmd::TextReset
            | Cmd::ToggleSidebar
            | Cmd::CheckForUpdates
            | Cmd::WhatsNew
            | Cmd::SelectTheme
            | Cmd::StepTheme { .. }
            | Cmd::ShowKeys => return None,
            Cmd::LastProfile if !self.all.multi() => return why("There is only one profile."),
            Cmd::LastProfile if self.last_profile().is_none() => {
                return why("Waiting for the active profile.");
            }
            Cmd::SwitchProfile => {
                return (!self.all.multi()).then(|| "There is only one profile.".into());
            }
            Cmd::TogglePopup => {
                let of = self.scoped_popup(self.selected_worktree());
                return of.is_none().then(|| {
                    "A popup shell opens in a worktree, and this selection has none.".into()
                });
            }
            _ => {}
        }
        if self.page_open() && over_history(cmd) == OverHistory::Waits {
            return why(match self.settings.is_some() {
                _ if self.diagnostics.is_some() => "Diagnostics covers the tabs. Esc closes it.",
                _ if self.usage.is_some() => "Usage covers the tabs. Esc closes it.",
                _ if self.archive.is_some() => {
                    "The archived session covers the tabs. Esc closes it."
                }
                true => "Settings cover the tabs; Esc closes them.",
                false => "History covers the tabs; Esc closes it.",
            });
        }
        // The app's own: they don't wait for chasmd.
        match cmd {
            Cmd::AnnotatePage => return self.annotate_blocked(cx).and_then(why),
            Cmd::ToggleBrowserNotes => return self.browser_notes_blocked(cx).and_then(why),
            Cmd::ToggleBrowser => return self.browser_toggle_blocked(cx).and_then(why),
            Cmd::MaximiseBrowser => return self.beside_maximise_blocked(cx).and_then(why),
            Cmd::ClearBrowserData => return self.clear_browser_data_blocked().and_then(why),
            Cmd::ToggleDevice | Cmd::ChooseDevice => return self.device_blocked(cx).and_then(why),
            Cmd::LookBackDevice => return self.device_past_blocked(cx).and_then(why),
            Cmd::InspectDevice => return self.device_inspect_blocked(cx).and_then(why),
            Cmd::FoldDevice => return self.device_fold_blocked(cx),
            Cmd::CloseDevice => return self.device_close_blocked(cx).and_then(why),
            Cmd::ToggleFocus => return self.focus_blocked(cx).and_then(why),
            Cmd::StepProject { .. } => {
                return self.project_blocked(cmd, cx).and_then(why);
            }
            Cmd::ToggleZoom => {
                if self.beside_maximised() || self.changes_maximised() {
                    return None;
                }
                if !self.tab_zoomed() {
                    if self.shown_changes().is_some() {
                        return None;
                    }
                    if self.browser_shown_for(cx).is_some() || self.device_shown(cx) {
                        if self.is_split_tab()
                            && self.hub.read(cx).state().can_act()
                            && self.stage().is_none()
                        {
                            return None;
                        }
                        return self.beside_maximise_blocked(cx).and_then(why);
                    }
                }
            }
            Cmd::ToggleChanges | Cmd::MaximiseChanges | Cmd::ShowProcesses => return None,
            Cmd::StepComment { .. }
            | Cmd::OpenComment
            | Cmd::ChooseComment
            | Cmd::ChooseRecipient
            | Cmd::SendComments => {
                let Some(changes) = self.shown_changes().map(|c| c.read(cx)) else {
                    return why("The Changes panel is closed.");
                };
                return match cmd {
                    Cmd::OpenComment => changes.open_blocked().and_then(why),
                    Cmd::ChooseComment => changes.choose_blocked().and_then(why),
                    Cmd::ChooseRecipient => changes.recipient_blocked().and_then(why),
                    Cmd::SendComments => changes.send_blocked().and_then(why),
                    _ if changes.has_some_comment() => None,
                    _ => why("There are no comments."),
                };
            }
            Cmd::ShowSettings
            | Cmd::ShowDiagnostics
            | Cmd::ShowUsage
            | Cmd::AddProjectRoot
            | Cmd::AddServer => {
                return None;
            }
            Cmd::OpenDocs
            | Cmd::OpenTutorial
            | Cmd::RevealLogs
            | Cmd::OpenDaemonLog
            | Cmd::RevealDataFolder
            | Cmd::RevealCrashReports
            | Cmd::CopySupportInfo => return None,
            Cmd::FocusComposer | Cmd::AttachFiles | Cmd::ShowHistory | Cmd::RevealInFileManager => {
                return self.session_blocked(cmd, cx).map(Into::into);
            }
            Cmd::OpenPort => {
                return (self.port_items(cx).is_empty())
                    .then(|| "Nothing listens on a port.".into());
            }
            Cmd::StopProcess => {
                if !self.hub.read(cx).state().can_act() {
                    return why("chasmd isn't connected; nothing can be stopped now.");
                }
                return (self.job_items(cx).is_empty())
                    .then(|| "Nothing Chasm can stop is running.".into());
            }
            // The link is the session's ID, so it needs nothing of chasmd.
            Cmd::CopySessionLink => {
                return match self.chat_in_view() {
                    Some(id) if self.model.agent(id).is_some() => None,
                    _ => why("No session is shown."),
                };
            }
            // The chat may have the command, or the prompt, already.
            Cmd::CopyLastCommand | Cmd::StepMessage { .. } | Cmd::ToggleSteps => {
                return self.session_blocked(cmd, cx).map(Into::into);
            }
            Cmd::CopyDebugInfo if !self.hub.read(cx).state().can_act() => {
                return why("chasmd isn't connected; it knows the session's details.");
            }
            Cmd::CopyBranchName => return self.selected_branch().err().and_then(why),
            Cmd::OpenInEditor => {
                let worktree = self.selected_worktree().is_some();
                if !worktree && self.file_in_view(cx).is_none() {
                    return why("No worktree is selected to open.");
                }
                return self.editor_blocked(worktree, cx).map(Into::into);
            }
            Cmd::OpenFile => {
                return (self.selected_worktree().is_none())
                    .then(|| "No worktree is selected to open a file from.".into());
            }
            Cmd::SearchFiles if !self.host.id().is_local() => {
                return why("Files on a server can't be searched for text.");
            }
            Cmd::SearchFiles => {
                return (self.selected_worktree().is_none())
                    .then(|| "No worktree is selected to search the files of.".into());
            }
            Cmd::OpenConfig => {
                if self.app_config(cx).is_none() {
                    return why("chasmd hasn't sent the config file's place yet.");
                }
                return self.editor_blocked(false, cx).map(Into::into);
            }
            Cmd::TerminalAddToChat => return self.selection_blocked(cx).and_then(why),
            Cmd::TerminalSendToChat => return self.send_blocked(cx),
            // Another machine may have the visit to go to.
            Cmd::Navigate { forward } => {
                let to = self.navigation_target(forward, cx);
                let elsewhere = matches!(to, Some((_, Destination::Machine(_))));
                let settling =
                    self.switch_pending() || (self.all.multi() && self.profile.is_none());
                if settling && !elsewhere {
                    return why("Waiting for the active profile.");
                }
                if to.is_some() {
                    return None;
                }
                if self.hub.read(cx).state().can_act() {
                    return why(match forward {
                        true => "No next chat or terminal.",
                        false => "No previous chat or terminal.",
                    });
                }
            }
            // Another machine's can be restored while this one is away.
            Cmd::RestoreSession if !self.archives_elsewhere(cx).is_empty() => return None,
            _ => {}
        }
        // Only what the sidebar and the tabs show has to be known for these,
        // whatever chat loads.
        let ready = match opens_or_selects(cmd) {
            true => self.lists_current(cx),
            false => self.hub.read(cx).state().can_act(),
        };
        if !ready {
            return why(CHASMD_AWAY);
        }
        if self.stage().is_some() && acts_on_shown(cmd) {
            return why("What you opened isn't there yet.");
        }
        match cmd {
            Cmd::NewShellTab if self.selected_worktree().is_none() => {
                why("No worktree is selected")
            }
            Cmd::NewWorktree | Cmd::OpenBranch => {
                let in_view = self.selected_project();
                if let Some(no_git) = in_view.and_then(|p| p.no_git()) {
                    return Some(format!("{no_git}.").into());
                }
                (in_view.is_none()
                    && self
                        .model
                        .new_worktree_project(self.leaf_in_view())
                        .is_none())
                .then(|| "No project to create a worktree in.".into())
            }
            Cmd::RenameSession => match self.chat_in_view() {
                Some(id) => match self.model.agent(id) {
                    Some(a) if a.role.is_side_chat() => why("A side chat keeps its name."),
                    Some(_) => None,
                    None => why("No session is shown to rename."),
                },
                _ => why("No session is shown to rename."),
            },
            Cmd::RenameProject => match self.selected_project() {
                None => why("No project is selected to rename."),
                Some(p) if p.kind == chasm_protocol::ProjectKind::Home => {
                    why("Home can't be renamed.")
                }
                Some(p)
                    if !self
                        .focus_model(cx)
                        .projects
                        .iter()
                        .any(|listed| listed.group.id == p.id) =>
                {
                    why("This project isn't shown in the sidebar.")
                }
                Some(_) => None,
            },
            Cmd::SetUpWorktrees => match self.selected_project() {
                None => why("No project is selected to set up."),
                Some(p) if !p.kind.is_git() => why("Worktrees need a git repository."),
                Some(_) => None,
            },
            Cmd::MuteProject => (self.selected_project().is_none())
                .then(|| "No project is selected to mute.".into()),
            Cmd::ReopenSideChat => (self.side_chat_to_reopen(cx).is_none())
                .then(|| "No closed side chat to reopen.".into()),
            Cmd::CopyDebugInfo => match self.chat_in_view() {
                Some(id) if self.model.agent(id).is_some() => None,
                _ => why("No session is shown."),
            },
            Cmd::ArchiveSession
            | Cmd::RestoreSession
            | Cmd::SnoozeSession
            | Cmd::WakeSession
            | Cmd::ToggleRead
            | Cmd::StopAgent
            | Cmd::StopTurn
            | Cmd::ApproveRequest
            | Cmd::DenyRequest
            | Cmd::ForkSession
            | Cmd::EditLastPrompt
            | Cmd::EditQueuedPrompt
            | Cmd::HandOver
            | Cmd::MoveToWorktree
            | Cmd::ChooseModel
            | Cmd::ChooseMode
            | Cmd::ChooseAgent
            | Cmd::ChooseEffort
            | Cmd::RecentlyRemoved
            | Cmd::CloseProject => self.session_blocked(cmd, cx).map(Into::into),
            Cmd::SwitchProject => (self.all_projects(cx).projects.is_empty())
                .then(|| "The sidebar lists no project.".into()),
            Cmd::LastProject => (self.last_project(cx).is_none())
                .then(|| "No other project listed has been visited.".into()),
            Cmd::RebaseWorktree | Cmd::MergeWorktree
                if self
                    .selected_worktree()
                    .and_then(|w| self.background_removals.get(&w))
                    .is_some_and(|(view, _)| view.read(cx).in_progress()) =>
            {
                why("A removal is in progress for this worktree.")
            }
            Cmd::RebaseWorktree => self.rebase_blocked().and_then(why),
            Cmd::MergeWorktree => self.merge_blocked().and_then(why),
            Cmd::UpdateMain => self.update_blocked().and_then(why),
            Cmd::MergeAndRemoveWorktree => self.merge_and_remove_blocked().and_then(why),
            Cmd::SetUpGit => {
                let in_view = self
                    .selected_worktree()
                    .and_then(|w| self.model.projects.iter().find(|p| p.id == w.project));
                match in_view.map(|p| p.kind) {
                    None => why("No folder project is selected."),
                    Some(chasm_protocol::ProjectKind::Folder) => None,
                    Some(chasm_protocol::ProjectKind::Home) => {
                        why("Chasm never sets up git in Home.")
                    }
                    Some(chasm_protocol::ProjectKind::Git) => {
                        why("The project is a git repository already.")
                    }
                }
            }
            Cmd::RemoveWorktree if self.acts_on(cx) == ActsOn::Hidden => why(CHOSEN_HIDDEN),
            Cmd::RemoveWorktree if let Some(removal) = self.chosen_removal(cx) => {
                removal.worktrees.is_empty().then(|| {
                    let only = removal.skipped.unwrap_or_default();
                    format!("Nothing chosen can be removed, only {only}.").into()
                })
            }
            Cmd::RemoveWorktree => {
                let Some(w) = self.selected_worktree() else {
                    return why("No worktree is selected to remove.");
                };
                let listed = self.model.worktree(&w).map(|(_, group)| group);
                match listed {
                    None => why("The selected worktree is no longer listed."),
                    Some(t) if t.folder => why("A folder project's folder isn't a worktree."),
                    Some(t) if t.main => why("The main worktree can't be removed."),
                    Some(_) => None,
                }
            }
            // Selecting a row while switching would ask to switch back.
            Cmd::NextAttention
                if self.switch_pending() || (self.all.multi() && self.profile.is_none()) =>
            {
                why("Waiting for the active profile.")
            }
            Cmd::NextAttention => {
                (self.attention_keys().next().is_none()).then(|| NOTHING_NEEDS_YOU.into())
            }
            Cmd::ClosePane | Cmd::CloseTerminal if self.loose.is_some() => {
                (self.loose.and_then(Selection::terminal).is_none()).then(|| match self.loose {
                    Some(Selection::Automation { .. }) => {
                        "An automation has no pane to close.".into()
                    }
                    _ => "An agent outside every worktree has no pane to close.".into(),
                })
            }
            Cmd::StepTab { .. }
            | Cmd::Tab(_)
            | Cmd::LastTab
            | Cmd::RenameTab
            | Cmd::CloseTab
            | Cmd::ClosePane
            | Cmd::CloseTerminal
            | Cmd::Split { .. }
            | Cmd::Focus(_)
            | Cmd::Cycle { .. }
            | Cmd::ToggleZoom
            | Cmd::SwapCycle { .. }
            | Cmd::Swap(_)
            | Cmd::RotatePanes
            | Cmd::NextLayout
            | Cmd::Resize(_) => self.tab_blocked(cmd, cx),
            _ => None,
        }
    }

    /// Why a command on the active tab can't run.
    fn tab_blocked(&self, cmd: Cmd, cx: &App) -> Option<SharedString> {
        let why = |text: &str| Some(SharedString::from(text.to_owned()));
        match self.loose {
            Some(Selection::Automation { .. }) => return why("An automation has no windows."),
            Some(_) => return why("A shell outside every worktree has no windows."),
            None => {}
        }
        let Some(worktree) = &self.worktree else {
            return why("No worktree is selected");
        };
        let layout = match self.hub.read(cx).view(&self.workspace) {
            Some((View::Workspace(view), true)) => {
                (view.layouts.get(worktree)).map(|l| self.ops.picked(l))
            }
            _ => None,
        };
        let (Some(layout), Some(tab)) = (layout, &self.tab) else {
            return why("This worktree has no window open");
        };
        let root = &tab.window.root;
        match cmd {
            Cmd::StepTab { .. } if layout.windows.len() < 2 => why("This worktree has one window"),
            Cmd::LastTab if layout.previous.is_none() => why("No window was selected before this"),
            Cmd::Focus(_)
            | Cmd::Cycle { .. }
            | Cmd::ToggleZoom
            | Cmd::SwapCycle { .. }
            | Cmd::Swap(_)
            | Cmd::RotatePanes
            | Cmd::NextLayout
            | Cmd::Resize(_)
                if !matches!(root, Node::Split { .. }) =>
            {
                why("This window has one pane")
            }
            Cmd::Resize(_) if tab.window.zoomed => why("The pane is zoomed; unzoom it to resize"),
            Cmd::Swap(direction) if swap_with(root, tab.window.selected, cmd).is_none() => {
                why(match direction {
                    Direction::Left => "No pane to the left to swap with",
                    Direction::Down => "No pane below to swap with",
                    Direction::Up => "No pane above to swap with",
                    Direction::Right => "No pane to the right to swap with",
                })
            }
            Cmd::CloseTerminal
                if !matches!(
                    root.binding(tab.window.selected),
                    Some(Binding::Terminal { .. })
                ) =>
            {
                why("The selected pane is the chat, not a terminal")
            }
            _ => None,
        }
    }

    /// Why focus mode can't be turned on: no project is in view.
    pub(super) fn focus_blocked(&self, cx: &App) -> Option<&'static str> {
        let focus = self.focus_model(cx);
        let here = (self.project_in_view())
            .is_some_and(|id| focus.projects.iter().any(|p| p.group.id == *id));
        (!focus.focused && !here).then_some("No project is in view to focus on.")
    }

    /// Why a popup can't open, if it can't.
    pub(super) fn popup_blocked(&self, cx: &App) -> Option<&'static str> {
        if self.selected_worktree().is_none() {
            return Some("A popup opens in a worktree, and this selection has none.");
        }
        (!self.lists_current(cx)).then_some("chasmd isn't connected; the popup can't start now.")
    }

    /// The ports "Open port…" lists, web pages first.
    pub(super) fn port_items(&self, cx: &App) -> Vec<palette::PortItem> {
        use chasm_protocol::JobOwner;
        let Some(jobs) = crate::resources::Latest::get_for(self.host.id(), cx) else {
            return Vec::new();
        };
        let server = self.server_ports(cx);
        (crate::resources::Ports::every(&jobs).into_iter())
            .map(|(port, job)| palette::PortItem {
                place: (server.as_ref()).map(|s| s.place(port.listener.port)),
                beside: self.port_browser(&port, None, cx).map(|(_, name)| name),
                command: job.command.clone(),
                owner: match &job.owner {
                    JobOwner::Agent { session } => {
                        crate::sidebar::model::agent_name(self.all.agent(*session))
                    }
                    // A shell's title is its command's; its worktree tells
                    // it apart.
                    JobOwner::Terminal { .. } => (job.worktree.as_ref())
                        .and_then(|w| self.all.worktree(w))
                        .map_or_else(|| "shell".to_owned(), |(_, g)| g.label.clone()),
                    JobOwner::Stray {} => "outside Chasm".to_owned(),
                },
                target: port,
            })
            .collect()
    }

    /// The jobs "Stop process…" lists: runaways first, then by memory.
    pub(super) fn job_items(&self, cx: &App) -> Vec<palette::JobItem> {
        use crate::fmt::bytes;
        use crate::resources::cpu;
        let Some(s) = crate::resources::Latest::get_for(self.host.id(), cx) else {
            return Vec::new();
        };
        (crate::resources::to_stop(&s).into_iter())
            .map(|job| {
                let what = match job.procs.len() {
                    0 | 1 => format!("pid {}", job.pid),
                    n if job.owner == (chasm_protocol::JobOwner::Stray {}) => {
                        format!("{n} processes")
                    }
                    n => format!("{n} processes, group {}", job.pgid),
                };
                let place = (job.worktree.as_ref())
                    .and_then(|w| self.all.worktree(w))
                    .map(|(p, g)| format!("{} › {}", p.name, g.label));
                palette::JobItem {
                    pid: job.pid,
                    start_us: job.start_us,
                    command: job.command.clone(),
                    figures: format!(
                        "{} · {}",
                        job.cpu5.or(job.cpu).map_or_else(|| "—".to_owned(), cpu),
                        bytes(job.footprint)
                    ),
                    runaway: job.runaway.is_some() && !job.dismissed,
                    place: match place {
                        Some(place) => format!("{place} · {what}"),
                        None => what,
                    },
                }
            })
            .collect()
    }

    /// The selected worktree's branch, or why it has none to copy.
    pub(super) fn selected_branch(&self) -> Result<String, &'static str> {
        let w = self.selected_worktree().ok_or("Not in a git worktree.")?;
        let (_, group) = self
            .model
            .worktree(&w)
            .ok_or("The selected worktree is no longer listed.")?;
        match (group.folder, group.detached) {
            (true, _) => Err("A folder isn't a git repository: it has no branch to copy."),
            (false, true) => Err("HEAD is detached: no branch to copy."),
            (false, false) => Ok(group.label.clone()),
        }
    }

    pub(super) fn palette_origin(&self, terminal: bool, cx: &App) -> palette::Origin {
        palette::Origin {
            terminal,
            script: self.script_origin(cx),
        }
    }

    /// The available palette commands and their titles for the current selection.
    pub(super) fn palette_items(&self, origin: &palette::Origin, cx: &App) -> Vec<palette::Item> {
        let group = self
            .selected_worktree()
            .and_then(|w| self.model.worktree(&w))
            .map(|(_, group)| group);
        let state = State {
            zoomed: self.tab.as_ref().is_some_and(|t| t.window.zoomed),
            changes_open: self.shown_changes().is_some(),
            changes_max: self.changes_maximised(),
            beside_max: self.beside_maximised(),
            device: self.device_shown(cx),
            device_unfolded: self.device_unfolded(cx),
            project_focus: self.focus_model(cx).focused,
            detailed_steps: (self.command_chat(cx)).is_ok_and(|c| c.read(cx).detailed_steps(cx)),
            sidebar_hidden: self.sidebar_hidden,
            folder: group.is_some_and(|w| w.folder),
            base: group.and_then(|w| w.base.clone()),
            update_source: self.update_source(),
            unread: (self.acted_agents(cx).ok())
                .and_then(|rows| crate::sidebar::menu::read_op(rows.first()?))
                == Some(crate::actions::focus::FocusOp::MarkRead),
            muted: self.selected_project().is_some_and(|p| p.muted),
            move_waits: self.chat_in_view().is_some_and(|id| self.move_waits(id)),
            chosen: self.chosen_titles(cx),
        };
        let popups: Vec<String> = self.interaction.popups.keys().cloned().collect();
        let hints = self.keymap.for_hints(origin.terminal);
        let mut items = palette::items(&hints, &popups, &state, |run| match run {
            Chosen::Cmd(cmd) => self.blocked(*cmd, cx),
            Chosen::Popup(_) => self.popup_blocked(cx).map(SharedString::from),
            Chosen::ToggleBanners
            | Chosen::Watches
            | Chosen::Wakeups
            | Chosen::Automations
            | Chosen::Automation(..)
            | Chosen::DeviceSettings => None,
            Chosen::Script(_) => None,
        });
        items.push(palette::watches_item());
        items.push(palette::wakeups_item());
        items.push(palette::automations_item());
        if let Some(id) = automation_commands::of(self.loose)
            && let Some(row) = self.model.automation(id)
        {
            let pause = Act::pause_or_resume(row);
            items.extend([Act::Edit, Act::RunNow, pause, Act::Delete].map(|act| {
                palette::automation_act_item(id, act, self.automation_blocked(row, act, cx))
            }));
        }
        if super::has_devices(cx) {
            items.push(palette::device_settings_item());
        }
        if let Some(enabled) = crate::notifications::Notifier::enabled(cx) {
            items.push(palette::banner_toggle(enabled));
        }
        items.extend(palette::scripts(&hints, |i| {
            self.script_at(i, &origin.script)
        }));
        // Profiles aren't named until there are two.
        if !self.all.multi() {
            items.retain(|i| !matches!(i.run, Chosen::Cmd(Cmd::SwitchProfile | Cmd::LastProfile)));
        }
        if !self.devices_on(cx) {
            let device = |cmd| {
                matches!(
                    cmd,
                    Cmd::ToggleDevice
                        | Cmd::CloseDevice
                        | Cmd::LookBackDevice
                        | Cmd::InspectDevice
                        | Cmd::FoldDevice
                        | Cmd::ChooseDevice
                )
            };
            items.retain(|i| !matches!(i.run, Chosen::Cmd(cmd) if device(cmd)));
        }
        if !self.device_can_fold(cx) {
            items.retain(|i| !matches!(i.run, Chosen::Cmd(Cmd::FoldDevice)));
        }
        items
    }

    pub(super) fn refresh_palette(&self, cx: &mut Context<Self>) {
        if let Some(open) = &self.chooser
            && let Ok(view) = open.view.clone().downcast::<Palette>()
        {
            let items = self.palette_items(&view.read(cx).origin, cx);
            let kinds = self.device_kinds(cx);
            let automations = self.automation_items(cx);
            view.update(cx, |palette, cx| {
                palette.set_automations(automations, cx);
                palette.set_devices(kinds, cx);
                palette.refresh(items, &self.keymap, cx)
            });
        }
    }

    /// Opens the palette over the window, listing every command with the
    /// keys that run it now, or `list` straight.
    pub(super) fn open_palette(
        &mut self,
        list: Option<List>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let restore = window.focused(cx);
        let origin = self.palette_origin(self.terminal_focused(window, cx), cx);
        let items = self.palette_items(&origin, cx);
        let file = self.app_config(cx).map_or_else(
            || "config.yaml".to_owned(),
            |c| {
                std::path::Path::new(&c.path).file_name().map_or_else(
                    || "config.yaml".into(),
                    |n| n.to_string_lossy().into_owned(),
                )
            },
        );
        let recent = self.palette_recent.clone();
        let keymap = self.keymap.clone();
        let lists = (self.port_items(cx), self.job_items(cx));
        let kinds = self.device_kinds(cx);
        let automations = self.automation_items(cx);
        let entity = cx.new(|cx| {
            let mut palette =
                Palette::new((origin, items), lists, recent, &keymap, &file, window, cx);
            palette.set_devices(kinds, cx);
            palette.set_automations(automations, cx);
            if let Some(list) = list {
                palette.open_on(list, cx);
            }
            palette
        });
        self.fetch_palette_watches(&entity, cx);
        self.fetch_palette_wakeups(&entity, cx);
        let events = cx.subscribe_in(
            &entity,
            window,
            |this, _, event: &PaletteEvent, window, cx| {
                let Some(open) = this.chooser.take() else {
                    return;
                };
                let (PaletteEvent::Chose(_, key)
                | PaletteEvent::Port(_, key, _)
                | PaletteEvent::PortOutside(_, key, _)
                | PaletteEvent::Stop(_, key, _)
                | PaletteEvent::Watch(_, key, _)
                | PaletteEvent::Wakeup(_, key, _)
                | PaletteEvent::Automation(_, palette::AutomationChoice { key, .. })
                | PaletteEvent::Device(_, key, _)
                | PaletteEvent::Dismissed(key)) = event;
                // The key that ended it is still down: its repeats aren't
                // for what gets focus next.
                if let Some(key) = key {
                    this.prefix.held = Some(Held::new(key, Modifiers::default()));
                }
                // Focus goes back where it was, unless the selection moved
                // meanwhile; a command then starts from there.
                // A command owns focus after it runs, so only dismissing
                // defers the return to the next frame.
                let back = open.restore.filter(|_| open.over == this.leaf_in_view());
                match (back, event) {
                    (
                        Some(handle),
                        PaletteEvent::Chose(..)
                        | PaletteEvent::Port(..)
                        | PaletteEvent::PortOutside(..)
                        | PaletteEvent::Stop(..)
                        | PaletteEvent::Watch(..)
                        | PaletteEvent::Wakeup(..)
                        | PaletteEvent::Automation(..)
                        | PaletteEvent::Device(..),
                    ) => window.focus(&handle, cx),
                    (Some(handle), PaletteEvent::Dismissed(_)) => this.refocus = Some(handle),
                    (None, _) => this.focus_selected = true,
                }
                // A list chosen from the commands counts as run there.
                match event {
                    PaletteEvent::Port(_, _, true) | PaletteEvent::PortOutside(_, _, true) => {
                        palette::remember(&mut this.palette_recent, "open-port")
                    }
                    PaletteEvent::Stop(_, _, true) => {
                        palette::remember(&mut this.palette_recent, "stop-process")
                    }
                    PaletteEvent::Watch(_, _, true) => {
                        palette::remember(&mut this.palette_recent, "watches")
                    }
                    PaletteEvent::Wakeup(_, _, true) => {
                        palette::remember(&mut this.palette_recent, "wake-ups")
                    }
                    PaletteEvent::Automation(_, how) if how.from_commands => {
                        palette::remember(&mut this.palette_recent, "automations")
                    }
                    PaletteEvent::Device(_, _, true) => {
                        palette::remember(&mut this.palette_recent, "choose-device")
                    }
                    _ => {}
                }
                match event {
                    PaletteEvent::Chose(item, _) => this.run_item(item, window, cx),
                    PaletteEvent::Port(port, ..) | PaletteEvent::PortOutside(port, ..)
                        if !crate::resources::Latest::get_for(this.host.id(), cx)
                            .is_some_and(|s| port.target.is_current(&s)) =>
                    {
                        this.toast("Port changed. Choose a port again.", None, cx);
                    }
                    PaletteEvent::Port(port, ..) | PaletteEvent::PortOutside(port, ..)
                        if port.target.can_open() =>
                    {
                        let outside = matches!(event, PaletteEvent::PortOutside(..));
                        this.open_port(&port.target, None, outside, window, cx)
                    }
                    PaletteEvent::Port(port, ..) | PaletteEvent::PortOutside(port, ..)
                        if !this.host.id().is_local() =>
                    {
                        this.use_port(port.target.listener.port, PortUse::CopyHost, cx)
                    }
                    PaletteEvent::Port(port, ..) | PaletteEvent::PortOutside(port, ..) => {
                        let text = port.target.raw_host();
                        if !crate::dev_control::enabled() {
                            cx.write_clipboard(
                                gpui::ClipboardKind::Standard,
                                gpui::ClipboardItem::new_string(text.clone()),
                            );
                        }
                        this.toast(format!("Copied {text}"), None, cx);
                    }
                    PaletteEvent::Stop(job, ..) => {
                        this.stop_job(job.pid, job.start_us, job.command.clone(), cx)
                    }
                    PaletteEvent::Watch(watch, ..) => this.open_watch(watch, cx),
                    PaletteEvent::Wakeup(wakeup, ..) => this.open_wakeup(wakeup, cx),
                    PaletteEvent::Automation(chosen, how) => {
                        let here = chosen.host == *this.host.id();
                        match how.run {
                            true if here => this.do_with_automation(chosen.id, Act::RunNow, cx),
                            false if here => this.show(chosen.page, cx),
                            run => cx.emit(WindowEvent::ActOn(Hosted {
                                host: chosen.host.clone(),
                                value: Box::new(match run {
                                    true => SidebarEvent::Automation(chosen.id, Act::RunNow),
                                    false => SidebarEvent::Select(chosen.page),
                                }),
                            })),
                        }
                    }
                    PaletteEvent::Device(kind, ..) => this.open_kind(kind, cx),
                    PaletteEvent::Dismissed(_) => {}
                }
                this.mark_seen();
                cx.notify();
            },
        );
        self.chooser = Some(super::keys::Open::new(
            entity.into(),
            restore,
            self.leaf_in_view(),
            events,
        ));
        cx.notify();
    }

    /// The automations of every machine, in the order of the sidebar.
    pub(super) fn automation_items(&self, cx: &App) -> Vec<palette::AutomationItem> {
        let mut items = self.own_automation_items(cx);
        for (_, shell) in self.peers.others(self.host.id()) {
            items.extend(shell.read(cx).own_automation_items(cx));
        }
        items.sort_by_key(|item| item.id.id());
        items
    }

    fn own_automation_items(&self, cx: &App) -> Vec<palette::AutomationItem> {
        let offline = self.automations_offline(cx);
        let now = crate::sidebar::now_ms();
        (self.model.automations.iter())
            .filter_map(|row| {
                let page = automations::page(row, &self.model)?;
                Some(palette::AutomationItem {
                    host: self.host.id().clone(),
                    id: automation_commands::of(Some(page))?,
                    name: row.name.clone(),
                    schedule: self.schedule_words(row, cx),
                    next: automations::Next::of(row, &self.model, offline.as_ref(), now).text(),
                    place: match automations::project_name(row, &self.model) {
                        Some(project) => format!(
                            "Runs in {project} on {}",
                            self.host_name(self.host.id(), cx)
                        ),
                        None => format!("Runs on {}", self.host_name(self.host.id(), cx)),
                    },
                    machine: (!self.host.id().is_local()).then(|| self.machine(cx)),
                    page,
                    held_back: self.automation_blocked(row, Act::RunNow, cx),
                })
            })
            .collect()
    }

    /// Asks for the watches of the profile shown, for the palette's
    /// "Watches…" and its paused count.
    fn fetch_palette_watches(&mut self, palette: &gpui::Entity<Palette>, cx: &mut Context<Self>) {
        let profile =
            (self.profile.clone()).unwrap_or_else(|| chasm_config::IMPLICIT_PROFILE.into());
        let what = chasm_protocol::FetchReq::Watches {
            scope: chasm_protocol::WatchScope::Profile { profile },
        };
        let me = cx.entity().downgrade();
        let palette = palette.downgrade();
        self.hub.update(cx, |hub, _| {
            hub.fetch_then(what, me, move |this, _, body, cx| {
                let watches = match body {
                    Ok(chasm_protocol::FetchBody::Watches { watches }) => {
                        Ok(this.watch_items(watches))
                    }
                    Ok(_) => Err("chasmd answered with something else".to_owned()),
                    Err(e) => Err(format!("{e:?}")),
                };
                palette
                    .update(cx, |palette, cx| palette.set_watches(watches, cx))
                    .ok();
            })
        });
    }

    /// The palette's rows of `watches`, each with the title of the chat
    /// it checks for.
    fn watch_items(&self, watches: Vec<chasm_protocol::WatchSummary>) -> Vec<palette::WatchItem> {
        let now = crate::sidebar::now_ms();
        watches
            .into_iter()
            .map(|w| {
                let (status, detail, warns) = crate::chat::watch_palette_state(&w, now);
                palette::WatchItem {
                    parent: (self.all.agent(w.session))
                        .map_or_else(|| "A chat not shown".to_owned(), |a| a.title.clone()),
                    status,
                    detail,
                    paused: matches!(w.state, chasm_protocol::WatchState::Paused { .. }),
                    warns,
                    session: w.session,
                    watch: w.id,
                    title: w.title,
                }
            })
            .collect()
    }

    /// Shows the chat `watch` checks for, with the popover of its watches
    /// open once the chat shows.
    fn open_watch(&mut self, watch: &palette::WatchItem, cx: &mut Context<Self>) {
        if self.all.agent(watch.session).is_none() {
            return self.hint("That watch's chat wasn't found.", cx);
        }
        let session = watch.session;
        self.menu_for = Some((session, MenuFor::Watch(watch.watch.clone())));
        self.show_chat(session, cx);
        self.open_wanted_menu(cx);
    }

    /// Asks for the wake-ups of the profile shown, for the palette's
    /// "Wake-ups…": of each chat whose row says that it has any.
    fn fetch_palette_wakeups(&mut self, palette: &gpui::Entity<Palette>, cx: &mut Context<Self>) {
        let profile = (self.profile.as_deref()).unwrap_or(chasm_config::IMPLICIT_PROFILE);
        let sessions: Vec<SessionId> = (self.all.agents())
            .filter(|a| a.profile == profile || a.profile.is_empty())
            .filter(|a| (a.armed.as_ref()).is_some_and(|a| a.wake_ups + a.repeating > 0))
            .map(|a| a.id)
            .collect();
        if sessions.is_empty() {
            return palette.update(cx, |palette, cx| palette.set_wakeups(Ok(Vec::new()), cx));
        }
        // The answers so far, shown once all are in.
        let left = Rc::new(std::cell::Cell::new(sessions.len()));
        let found = Rc::new(std::cell::RefCell::new(Ok(Vec::new())));
        for session in sessions {
            let me = cx.entity().downgrade();
            let palette = palette.downgrade();
            let (left, found) = (left.clone(), found.clone());
            let what = chasm_protocol::FetchReq::Wakeups { session };
            self.hub.update(cx, |hub, _| {
                hub.fetch_then(what, me, move |this, _, body, cx| {
                    match body {
                        Ok(chasm_protocol::FetchBody::Wakeups { wakeups }) => {
                            if let Ok(found) = &mut *found.borrow_mut() {
                                found.extend(this.wakeup_items(session, wakeups));
                            }
                        }
                        // It went meanwhile, its wake-ups with it.
                        Err(chasm_protocol::FetchError::NotFound {}) => {}
                        Ok(_) => {
                            *found.borrow_mut() =
                                Err("chasmd answered with something else".to_owned())
                        }
                        Err(e) => *found.borrow_mut() = Err(format!("{e:?}")),
                    }
                    left.set(left.get() - 1);
                    if left.get() > 0 {
                        return;
                    }
                    let mut items: Result<Vec<palette::WakeupItem>, String> =
                        std::mem::replace(&mut *found.borrow_mut(), Ok(Vec::new()));
                    if let Ok(items) = &mut items {
                        items.sort_by_key(|w| w.next_ms);
                    }
                    palette
                        .update(cx, |palette, cx| palette.set_wakeups(items, cx))
                        .ok();
                })
            });
        }
    }

    /// The palette's rows of the live ones of `session`'s `wakeups`.
    fn wakeup_items(
        &self,
        session: SessionId,
        wakeups: Vec<chasm_protocol::Wakeup>,
    ) -> Vec<palette::WakeupItem> {
        let now = crate::sidebar::now_ms();
        let parent = (self.all.agent(session))
            .map_or_else(|| "A chat not shown".to_owned(), |a| a.title.clone());
        (wakeups.into_iter())
            .filter(|w| w.ended.is_none())
            .map(|w| palette::WakeupItem {
                session,
                parent: parent.clone(),
                state: crate::chat::wakeup_palette_state(&w, now),
                next_ms: w.pending_ms.or(w.next_ms),
                title: (w.name).unwrap_or_else(|| {
                    let line = w.prompt.lines().find(|l| !l.trim().is_empty());
                    line.unwrap_or_default().trim().to_owned()
                }),
                id: w.id,
            })
            .collect()
    }

    /// Shows the chat `wakeup` wakes, with the popover of its wake-ups open
    /// once the chat shows.
    fn open_wakeup(&mut self, wakeup: &palette::WakeupItem, cx: &mut Context<Self>) {
        if self.all.agent(wakeup.session).is_none() {
            return self.hint("That wake-up's chat wasn't found.", cx);
        }
        let session = wakeup.session;
        self.menu_for = Some((session, MenuFor::Wakeup(wakeup.id.clone())));
        self.show_chat(session, cx);
        self.open_wanted_menu(cx);
    }

    pub(super) fn capture_script(
        &self,
        index: usize,
        cx: &App,
    ) -> Result<chasm_protocol::pane::Launch, &'static str> {
        self.script_at(index, &self.script_origin(cx))
    }

    fn script_origin(&self, cx: &App) -> Result<(crate::workspace::Place, String), &'static str> {
        if !self.hub.read(cx).state().can_act() {
            return Err(CHASMD_AWAY);
        }
        if self.switch_pending() || (self.all.multi() && self.profile.is_none()) {
            return Err("Waiting for the active profile.");
        }
        let place = self
            .place
            .as_ref()
            .filter(|_| self.loose.is_none() && self.popup.is_none())
            .ok_or("Select a chat or terminal pane.")?;
        Ok((
            place.clone(),
            self.profile
                .clone()
                .unwrap_or_else(|| chasm_config::IMPLICIT_PROFILE.into()),
        ))
    }

    fn script_at(
        &self,
        index: usize,
        origin: &Result<(crate::workspace::Place, String), &'static str>,
    ) -> Result<chasm_protocol::pane::Launch, &'static str> {
        let (place, profile) = origin.as_ref().map_err(|why| *why)?;
        let (name, expected) = self
            .keymap
            .scripts
            .get(index)
            .ok_or("Script is no longer configured.")?;
        Ok(chasm_protocol::pane::Launch {
            name: name.clone(),
            expected: expected.clone(),
            worktree: place.worktree.clone(),
            window: place.window,
            pane: place.pane,
            binding: place.shows.binding().ok_or("No pane is shown.")?,
            profile: profile.clone(),
        })
    }

    pub(super) fn run_script(
        &mut self,
        call: Box<chasm_protocol::pane::Launch>,
        cx: &mut Context<Self>,
    ) {
        use chasm_client::ctl::{self, Request, Response};
        let name = call.name.clone();
        if !self.host.id().is_local() {
            // The server's chasmd runs it as this machine's config says.
            let this = cx.weak_entity();
            let run = chasm_protocol::FetchReq::RunScript { call };
            self.hub.update(cx, |hub, _| {
                hub.fetch_then(run, this, move |this, _, body, cx| {
                    if let Err(e) = body {
                        let why = crate::sheet::fetch_error(&e);
                        this.script_failed(&name, &why, cx);
                    }
                })
            });
            return;
        }
        let paths = self.paths.clone();
        let result =
            cx.background_spawn(async move { ctl::request(&paths, &Request::RunScript(call)) });
        cx.spawn(async move |this, cx| {
            let why = match result.await {
                Ok(Response::Done) => return,
                Ok(Response::Error(message)) => message,
                _ => "Lost the reply from chasmd. Check the layout before retrying.".into(),
            };
            let _ = this.update(cx, |this, cx| this.script_failed(&name, &why, cx));
        })
        .detach();
    }

    fn script_failed(&mut self, name: &str, why: &str, cx: &mut Context<Self>) {
        self.notice = Some(super::Notice::Failed(format!("Script {name}: {why}")));
        cx.notify();
    }

    /// Runs what the palette chose, and remembers it.
    pub(super) fn run_item(&mut self, item: &Item, window: &mut Window, cx: &mut Context<Self>) {
        palette::remember(&mut self.palette_recent, &item.name);
        match &item.run {
            // Esc in the picker comes back to the palette.
            Chosen::Cmd(Cmd::SelectTheme) => self.pick_theme(Target::Theme, true, window, cx),
            Chosen::Cmd(cmd) => self.run(*cmd, window, cx),
            Chosen::Script(Some(call)) => self.run_script(call.clone(), cx),
            Chosen::Script(None) => {}
            Chosen::Popup(call) => self.run_popup(call.clone(), window, cx),
            Chosen::ToggleBanners => cx.defer(crate::notifications::Notifier::toggle),
            Chosen::DeviceSettings => {
                self.open_settings_at(crate::settings::Section::Devices, window, cx)
            }
            // The palette lists them itself.
            Chosen::Watches | Chosen::Wakeups | Chosen::Automations => {}
            Chosen::Automation(id, act) => self.do_with_automation(*id, *act, cx),
        }
    }
}

/// The pane a swap command trades places with `pane`, as focus would move
/// there; `None` if there is none or `cmd` isn't a swap.
pub(super) fn swap_with(root: &Node, pane: PaneId, cmd: Cmd) -> Option<PaneId> {
    match cmd {
        Cmd::Swap(direction) => root.neighbour(pane, direction),
        Cmd::SwapCycle { forward } => root.cycle(pane, forward).filter(|to| *to != pane),
        _ => None,
    }
}
