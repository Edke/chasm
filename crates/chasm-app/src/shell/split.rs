//! The selected tab's panes: its whole split tree, each leaf with a header
//! and its agent's chat or its terminal, the dividers between them, and
//! a terminal pane that ended and opens again on Enter.
//!
//! Each leaf's views are kept by its `PaneId`, so a split, a ratio, a
//! zoom or a selection elsewhere in the tab keeps its chat's scroll and
//! its terminal's screen. A terminal has one view, for its current run,
//! shared by whatever shows it.

use chasm_ui::tip::Beside as _;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use chasm_model::{ActionId, DividerId, PaneId, RunSeq, TerminalId, WindowId};
use chasm_protocol::layout::{
    Axis, Binding, LayoutAction, LayoutRev, Node, PlaceResource, Placement, Ratio, Side,
    Window as LayoutWindow,
};
use chasm_protocol::{Action, Rejection, TerminalLifecycle, WorktreeOpState, WorktreeRef};
use gpui::{
    AnimationExt, AnyElement, Bounds, ClickEvent, Context, CursorStyle, Div, DragMoveEvent,
    EmptyView, Entity, EntityId, FocusHandle, Focusable, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, Pixels, Point, SharedString, SpringAnimation, Stateful, Window, div,
    prelude::*, px, relative,
};

use super::command_popup::Then;
use super::opening::Stage;
use super::{MenuFor, Notice, Shell, placeholder, read_only};
use crate::chat::automations::FromCard;
use crate::chat::{self, ChatView};
use crate::hosts::{HostId, HostRegistry};
use crate::icons::{Icon, icon, status_icon};
use crate::prefix::Cmd;
use crate::sidebar::{self, SidebarEvent, menu::MenuTarget, model::AgentRow};
use crate::style;
use crate::style::Typed as _;
use crate::workspace::{self, Selection};

/// How wide the strip that drags a divider is: its 1 px line and 4 px to
/// either side.
const GRAB: f32 = 9.;

/// The showcase shell's cursor line distinguishes editing from a returned prompt.
#[cfg(debug_assertions)]
fn terminal_target(mounted: &super::Mounted, cx: &gpui::App) -> Option<&'static str> {
    if !crate::dev_control::targets_enabled() {
        return None;
    }
    let view = mounted.pane.read(cx).view().read(cx);
    if !view.is_live() {
        return None;
    }
    let screen = view.screen()?;
    let row = usize::from(screen.cursor.row);
    let line = screen.row_text(row);
    if line.ends_with("❯ echo chasm  ready") {
        Some("terminal-input")
    } else if line.ends_with('❯') {
        if row > 0 && screen.row_text(row - 1) == "chasm ready" {
            Some("terminal-output")
        } else {
            Some("terminal-ready")
        }
    } else {
        None
    }
}

#[cfg(not(debug_assertions))]
fn terminal_target(_: &super::Mounted, _: &gpui::App) -> Option<&'static str> {
    None
}

/// The tab on screen: the selected worktree's active window, as the
/// revision of its record has it.
#[derive(Clone, Debug)]
pub(super) struct Tab {
    pub worktree: WorktreeRef,
    pub rev: LayoutRev,
    pub window: LayoutWindow,
}

impl Tab {
    /// The leaves on screen: the selected one alone while zoomed.
    pub fn visible(&self) -> Vec<(PaneId, Binding)> {
        workspace::shown_leaves(&self.window)
            .into_iter()
            .map(|(pane, binding)| (pane, binding.clone()))
            .collect()
    }
}

/// A leaf's views, kept while its tab is on screen and it shows the same
/// thing.
pub(super) struct Slot {
    binding: Binding,
    /// Has the keys while it has no view that takes them: an ended or
    /// starting terminal.
    pub focus: FocusHandle,
    pub chat: Option<Entity<ChatView>>,
}

/// A divider being dragged: the divider of the tab's record at the
/// revision the user saw. A drag whose record moved on is let go.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SplitDrag {
    worktree: WorktreeRef,
    window: WindowId,
    divider: DividerId,
    axis: Axis,
    rev: LayoutRev,
    /// Its ratio when the drag started.
    from: Ratio,
}

/// Where a dragged divider is drawn until chasmd has its new ratio.
pub(super) struct Preview {
    drag: SplitDrag,
    ratio: Ratio,
    /// Let go and sent; drawn until its record moves on or it is refused.
    released: bool,
}

/// Where each split was last laid out, for the ratio at the point a
/// divider is let go, and the divider pressed last. GPUI starts a drag in
/// the move that crosses its threshold and reports moves only after it,
/// so a drag let go in that first move has no move of its own.
#[derive(Default)]
pub(super) struct Dividers {
    bounds: Rc<RefCell<HashMap<DividerId, Bounds<Pixels>>>>,
    pressed: Option<SplitDrag>,
}

impl Dividers {
    /// Forgets where the dividers were laid out, keeping a pressed one's
    /// until it is let go.
    pub(super) fn forget_laid_out(&mut self) {
        let pressed = self.pressed.as_ref().map(|d| d.divider);
        self.bounds
            .borrow_mut()
            .retain(|id, _| Some(*id) == pressed);
    }
}

/// The ratio that puts `axis`'s divider of a split laid out in `bounds`
/// at `at`.
fn ratio_at(axis: Axis, bounds: Bounds<Pixels>, at: Point<Pixels>) -> Ratio {
    let fraction = match axis {
        Axis::LeftRight => f32::from(at.x - bounds.origin.x) / f32::from(bounds.size.width).max(1.),
        Axis::TopBottom => {
            f32::from(at.y - bounds.origin.y) / f32::from(bounds.size.height).max(1.)
        }
    };
    Ratio::clamped((fraction * 1000.).round() as i32)
}

/// A terminal whose directory went away: Enter opens it in its worktree
/// instead.
pub(super) struct CwdGone {
    pub run: RunSeq,
    path: String,
    worktree: String,
}

impl Shell {
    /// Keeps the views of the leaves on screen: the selected tab's, or an
    /// agent or shell outside every worktree. The selected agent's chat
    /// takes input, unless an overlay has it, after the one it replaces
    /// lets go of it; every other chat is read-only.
    pub(super) fn reconcile_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let leaves: Vec<(PaneId, Binding)> = match (&self.loose, &self.tab) {
            (None, Some(tab)) => tab
                .window
                .root
                .leaves()
                .into_iter()
                .map(|(p, b)| (p, b.clone()))
                .collect(),
            _ => Vec::new(),
        };
        let visible: Vec<PaneId> = match (&self.loose, &self.tab) {
            (None, Some(tab)) => tab.visible().into_iter().map(|(p, _)| p).collect(),
            _ => Vec::new(),
        };
        let selected = match (&self.loose, &self.tab) {
            (None, Some(tab)) => Some(tab.window.selected),
            _ => None,
        };
        // Chats that go, and chats that stop being selected, let go of
        // input before another takes it.
        let gone: Vec<PaneId> = self
            .slots
            .iter()
            .filter(|(pane, slot)| !leaves.iter().any(|(p, b)| p == *pane && *b == slot.binding))
            .map(|(pane, _)| *pane)
            .collect();
        for pane in gone {
            if let Some(chat) = self.slots.remove(&pane).and_then(|s| s.chat) {
                self.unmount_chat(chat, cx);
            }
        }
        for (pane, slot) in &self.slots {
            if Some(*pane) != selected
                && let Some(chat) = &slot.chat
            {
                chat.update(cx, |chat, cx| chat.set_mode(chat::Mode::ReadOnly, cx));
            }
        }
        let loose_agent = self.loose.and(self.chat_in_view());
        if self
            .loose_chat
            .as_ref()
            .is_some_and(|c| Some(c.read(cx).session()) != loose_agent)
            && let Some(old) = self.loose_chat.take()
        {
            self.unmount_chat(old, cx);
        }
        let mode = chat::Mode::of(true, self.overlays_panes());
        let host = self.host.clone();
        let mut mount = |session, mode, cx: &mut Context<Self>| {
            let departure = self.departures.remove(&session);
            let unread = self.all.agent(session).is_some_and(|a| {
                (a.unseen && (a.completed || a.last_turn_failed)) || a.open_request.is_some()
            });
            let chat = Self::new_chat(host.clone(), session, mode, departure, unread, window, cx);
            if let Some(about) = self.about.get(&session) {
                chat.update(cx, |chat, _| chat.set_about(about.clone()));
            }
            chat
        };
        for (pane, binding) in &leaves {
            let slot = self.slots.entry(*pane).or_insert_with(|| Slot {
                binding: binding.clone(),
                focus: cx.focus_handle(),
                chat: None,
            });
            let Binding::Agent { session } = binding else {
                continue;
            };
            // A chat is opened once its leaf shows, and kept while zoom
            // hides it.
            let shown = visible.contains(pane);
            let selected = selected == Some(*pane);
            match &slot.chat {
                Some(chat) if selected => chat.update(cx, |chat, cx| chat.set_mode(mode, cx)),
                Some(_) => {}
                None if shown => {
                    let mode = if selected { mode } else { chat::Mode::ReadOnly };
                    let session = *session;
                    slot.chat = Some(mount(session, mode, cx));
                }
                None => {}
            }
        }
        match (&self.loose_chat, loose_agent) {
            (Some(chat), Some(_)) => chat.update(cx, |chat, cx| chat.set_mode(mode, cx)),
            (None, Some(session)) => {
                self.loose_chat = Some(mount(session, mode, cx));
                // A run's chat may come after its page took the keys.
                self.focus_selected = true;
            }
            _ => {}
        }
        if let Some(chat) = &self.loose_chat {
            let missing = self.former_checkout().is_some_and(|(_, f)| !f.available);
            chat.update(cx, |chat, cx| chat.set_checkout_missing(missing, cx));
        }
        for id in self.visible_terminals() {
            self.mount_terminal(id, window, cx);
        }
        self.sync_reply_keys(cx);
        self.open_wanted_menu(cx);
    }

    /// Opens the popover of the watch or wake-up chosen from the palette
    /// once its chat is the one selected.
    pub(super) fn open_wanted_menu(&mut self, cx: &mut Context<Self>) {
        let Some((session, _)) = self.menu_for else {
            return;
        };
        if let Some(chat) = (self.selected_chat())
            .filter(|c| c.read(cx).session() == session)
            .cloned()
            && let Some((_, wanted)) = self.menu_for.take()
        {
            chat.update(cx, |chat, cx| match wanted {
                MenuFor::Watch(watch) => chat.open_watch_menu(&watch, cx),
                MenuFor::Wakeup(id) => chat.open_wakeup_menu(&id, cx),
            });
        }
    }

    fn unmount_chat(&mut self, chat: Entity<ChatView>, cx: &mut Context<Self>) {
        chat.update(cx, |chat, cx| {
            chat.set_mode(chat::Mode::ReadOnly, cx);
            if let Some(at) = chat.take_departure() {
                self.departures.insert(chat.session(), at);
            }
        });
        chat.update(cx, |chat, cx| chat.leave_answers(cx));
    }

    /// A chat of `session`, whose requests for a terminal open one in a
    /// new tab.
    fn new_chat(
        host: crate::hosts::HostHandle,
        session: chasm_model::SessionId,
        mode: chat::Mode,
        departure: Option<chat::Departure>,
        unread: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ChatView> {
        let links = Self::web_links(super::web_links::LinkFrom::Chat(session), cx);
        let chat = cx.new(|cx| {
            let mut chat = ChatView::new_for_host(host, session, mode, window, cx);
            chat.set_web_links(links);
            chat.offer_to_run();
            chat.resume_transcript(departure, unread);
            chat
        });
        // Which keys answer an approval depends on every chat in view.
        cx.subscribe(&chat, |_, _, _: &chat::ApprovalChanged, cx| cx.notify())
            .detach();
        // Its pane's header names the model.
        cx.subscribe(&chat, |_, _, _: &chat::ModelChanged, cx| cx.notify())
            .detach();
        cx.subscribe(&chat, |this, _, sought: &chat::CommandSought, cx| {
            this.command_sought(sought, cx);
        })
        .detach();
        cx.subscribe(&chat, move |this, _, run: &chat::RunInTerminal, cx| {
            this.run_in_terminal(session, run, cx);
        })
        .detach();
        cx.subscribe(&chat, |this, _, missing: &chat::TurnMissing, cx| {
            this.turn_missing(missing.0, cx);
        })
        .detach();
        cx.subscribe(&chat, move |this, chat, fork: &chat::ForkRequested, cx| {
            this.fork(session, Some(fork.at.clone()), &chat, cx);
        })
        .detach();
        cx.subscribe_in(
            &chat,
            window,
            |this, _, shown: &chat::ShowOnDevice, window, cx| {
                this.show_device_moment(shown.0, window, cx);
            },
        )
        .detach();
        cx.subscribe(
            &chat,
            move |this, chat, asked: &chat::SideChatRequested, cx| {
                this.start_side_chat(session, asked, &chat, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &chat,
            window,
            |this, _, open: &chat::OpenFile, window, cx| {
                this.open_file(open, window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &chat,
            window,
            |this, _, open: &chat::OpenCommit, window, cx| {
                this.open_commit(open, window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &chat,
            window,
            |this, _, open: &chat::OpenTurnChanges, window, cx| {
                this.open_turn_changes(open, window, cx);
            },
        )
        .detach();
        cx.subscribe(&chat, |this, _, asked: &chat::CommitMenuRequested, cx| {
            let target = crate::sidebar::menu::MenuTarget::Commit(asked.menu.clone());
            this.sidebar_event(SidebarEvent::OpenMenu(target, asked.at), cx);
        })
        .detach();
        cx.subscribe_in(
            &chat,
            window,
            |this, _, view: &chat::ViewFile, window, cx| {
                this.view_file(view, window, cx);
            },
        )
        .detach();
        cx.subscribe(
            &chat,
            |this, chat, _: &chat::markup::MarkupDiscarded, cx| {
                let action = super::toasts::ToastAction::ReopenMarkup(chat.downgrade());
                this.toast("Markup discarded", Some(action), cx);
            },
        )
        .detach();
        cx.subscribe(&chat, |this, _, page: &chat::OpenServerPage, cx| {
            this.open_own_url(&page.0, cx);
        })
        .detach();
        cx.subscribe(&chat, |this, chat, removed: &chat::QueuedRemoved, cx| {
            let action = super::toasts::ToastAction::RestoreQueued {
                session: chat.read(cx).session(),
                prompt: removed.prompt,
            };
            let says = match removed.says.as_str() {
                "" => "Removed from the queue".to_owned(),
                says => format!("Off the queue: {says}"),
            };
            this.toast(says, Some(action), cx);
        })
        .detach();
        cx.subscribe(&chat, |this, _, edit: &chat::EditFile, cx| {
            this.edit_file(edit.path.clone(), edit.line, edit.worktree.as_ref(), cx);
        })
        .detach();
        cx.subscribe(
            &chat,
            |this, chat, asked: &crate::file_actions::FileMenuRequested, cx| {
                let before = this.menus_opened;
                this.open_file_menu(asked, cx);
                if before != this.menus_opened && !asked.file.changed {
                    this.find_link_diff(chat.read(cx).session(), &asked.file, cx);
                }
            },
        )
        .detach();
        cx.subscribe(
            &chat,
            |this, _, asked: &crate::file_actions::ImageMenuRequested, cx| {
                this.open_image_menu(asked, cx);
            },
        )
        .detach();
        cx.subscribe(
            &chat,
            move |this, _, form: &chat::launch::WorktreeFormChanged, _| {
                this.remember_worktree_form(session, form.0);
            },
        )
        .detach();
        cx.subscribe(&chat, |this, chat, pick: &chat::launch::PickBranch, cx| {
            this.pending_sheet = Some(super::PendingSheet::BranchForForm {
                chat: chat.downgrade(),
                project: pick.project.clone(),
                query: pick.query.clone(),
            });
            cx.notify();
        })
        .detach();
        cx.subscribe(
            &chat,
            |this, _, set_up: &chat::launch::SetUpWorktrees, cx| {
                this.set_up_worktrees(set_up.0.clone(), cx);
            },
        )
        .detach();
        // Navigation can precede the frame that drops the old chat.
        let still_selected = move |shell: &Self, chat: &Entity<ChatView>| {
            shell.chat_in_view() == Some(session) && shell.selected_chat() == Some(chat)
        };
        cx.subscribe(
            &chat,
            move |this, chat, chosen: &chat::WorktreeChosen, cx| {
                if still_selected(this, &chat) {
                    this.place_agent(chosen.0.clone(), cx);
                }
            },
        )
        .detach();
        cx.subscribe(
            &chat,
            move |this, chat, req: &chat::UseCurrentFilesRequested, cx| {
                if still_selected(this, &chat) {
                    this.queue_use_current_files(
                        req.server_id.clone(),
                        req.prompt.clone(),
                        req.agent.clone(),
                        session,
                        req.again.clone(),
                        cx,
                    );
                }
            },
        )
        .detach();
        cx.subscribe(
            &chat,
            move |this, chat, started: &chat::WorktreeStarted, cx| {
                if still_selected(this, &chat) {
                    this.pass_to(session, started.0, cx);
                } else {
                    this.actions.update(cx, |a, cx| a.let_go_used(session, cx));
                }
            },
        )
        .detach();
        cx.subscribe(&chat, |_, _, left: &chat::OpenLeftWorktree, cx| {
            cx.emit(super::WindowEvent::OpenRemoteWorktree(
                left.server_id.clone(),
                left.worktree.clone(),
            ));
        })
        .detach();
        cx.subscribe(
            &chat,
            move |_, _, switched: &chat::LocalDraftSwitched, cx| match switched {
                chat::LocalDraftSwitched::Session(session) => {
                    let session = crate::hosts::Hosted::new(HostId::Local, *session);
                    cx.emit(super::WindowEvent::OpenOn(session.map(Selection::Agent)));
                }
                chat::LocalDraftSwitched::Worktree(worktree) => {
                    cx.emit(super::WindowEvent::OpenLocalWorktree(worktree.clone()));
                }
            },
        )
        .detach();
        cx.subscribe(&chat, |this, chat, asks: &FromCard, cx| {
            this.card_asks(&chat, asks, cx);
        })
        .detach();
        // Its live state may be here already, from before it was listened to.
        let (this, new) = (cx.weak_entity(), chat.clone());
        cx.defer(move |cx| {
            let _ = this.update(cx, |this, cx| this.tell_automation_cards(&new, cx));
        });
        cx.subscribe(&chat, |this, _, show: &chat::ShowSession, cx| {
            this.show(Selection::Agent(show.0), cx);
        })
        .detach();
        cx.subscribe(&chat, |this, _, show: &chat::ShowSending, cx| {
            this.show_sending(show, cx);
        })
        .detach();
        cx.subscribe(
            &chat,
            move |this, chat, again: &chat::TryRunAgain, cx| match this.ended_run(session) {
                Some(automation) => this.run_automation(automation, cx),
                None => chat.update(cx, |chat, cx| chat.retry(&again.text, Vec::new(), cx)),
            },
        )
        .detach();
        cx.subscribe(&chat, |this, _, sign_in: &chat::SignIn, cx| {
            // Opened over the window once it is at hand, as an editor is.
            let name = match sign_in.harness {
                // Pi signs in to a provider from its own prompt.
                chasm_model::Harness::Pi => "Pi · type /login to sign in".to_owned(),
                h => format!("Sign in to {}", h.display_name()),
            };
            let (worktree, cwd) = (sign_in.worktree.clone(), sign_in.cwd.clone());
            this.agent_popup(
                worktree,
                cwd,
                name,
                sign_in.command.clone(),
                Then::RecheckHarnesses,
                cx,
            );
        })
        .detach();
        cx.subscribe(&chat, |this, _, install: &chat::InstallAgent, cx| {
            let name = format!("Install {}", install.harness.display_name());
            let command = crate::harness::typed_in(&install.command);
            let (worktree, cwd) = (install.worktree.clone(), install.cwd.clone());
            this.agent_popup(worktree, cwd, name, command, Then::RecheckHarnesses, cx);
        })
        .detach();
        cx.subscribe(&chat, |this, _, open: &chat::OpenCommand, cx| {
            this.layout(
                LayoutAction::Place {
                    target: workspace::target(&open.worktree),
                    resource: match &open.command {
                        Some(command) => PlaceResource::Command {
                            command: command.clone(),
                            cwd: Some(open.cwd.clone()),
                            remain_on_exit: false,
                            env: Vec::new(),
                        },
                        None => PlaceResource::Shell {
                            cwd: Some(open.cwd.clone()),
                        },
                    },
                    at: Placement::NewTab {
                        name: open.command.clone(),
                        activate: true,
                    },
                },
                cx,
            );
        })
        .detach();
        chat
    }

    /// The terminals on screen: in the selected tab's visible leaves, or
    /// shown by themselves.
    pub(super) fn visible_terminals(&self) -> Vec<TerminalId> {
        match (&self.loose, &self.tab) {
            (Some(loose), _) => loose.terminal().into_iter().collect(),
            (None, Some(tab)) => tab
                .visible()
                .into_iter()
                .filter_map(|(_, b)| Selection::from(&b).terminal())
                .collect(),
            (None, None) => Vec::new(),
        }
    }

    /// The chats on screen: in the selected tab's visible leaves, or shown
    /// by itself.
    pub(super) fn visible_chats(&self) -> Vec<EntityId> {
        if self.panes_covered() {
            return Vec::new();
        }
        match (&self.loose, &self.tab) {
            (Some(_), _) => self.loose_chat.iter().map(Entity::entity_id).collect(),
            (None, Some(tab)) => (tab.visible().into_iter())
                .filter_map(|(pane, _)| Some(self.slots.get(&pane)?.chat.as_ref()?.entity_id()))
                .collect(),
            (None, None) => Vec::new(),
        }
    }

    /// Opens terminal `id`'s view for its current run if it has none. A
    /// view outlives its run's exit, so its last screen stays, until the
    /// `Index` names a newer run.
    fn mount_terminal(&mut self, id: TerminalId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.model.shell(id) else {
            return;
        };
        let run = row.run;
        let selected = self.selected() == Some(Selection::Terminal(id));
        if let Some(old) = self.terminals.get(&id) {
            if old.run >= run {
                self.sync_remote_terminal(id, cx);
                return;
            }
            if selected && old.pane.focus_handle(cx).contains_focused(window, cx) {
                let parked = self.selected_slot().map_or(&self.focus, |s| &s.focus);
                window.focus(parked, cx);
            }
            self.terminals.remove(&id);
        }
        // It may be one asked for here, whose pane has what was typed.
        if row.lifecycle == (TerminalLifecycle::Running {}) && !self.may_be_opening(id) {
            let pane = self.typed_pane(id, window, cx);
            self.mount(id, run, false, pane, window, cx);
        }
    }

    /// Why terminal `id`'s current run is over, once chasmd knows it is.
    pub(super) fn ended(&self, id: TerminalId) -> Option<String> {
        let row = self.model.shell(id)?;
        let subject = match row.program.as_deref() {
            None => "The shell",
            Some("command") => "The command",
            Some(program) => program,
        };
        let is_remote = !self.host.id().is_local();
        Some(match &row.lifecycle {
            TerminalLifecycle::Waiting {}
            | TerminalLifecycle::Starting {}
            | TerminalLifecycle::Running {}
            | TerminalLifecycle::Blocked { .. } => return None,
            TerminalLifecycle::Exited { status, signal } => match (status, signal) {
                (_, Some(signal)) => format!("{subject} was killed by signal {signal}."),
                (Some(0), None) if is_remote => format!("{subject} exited with status 0."),
                (Some(0) | None, None) => format!("{subject} exited."),
                (Some(status), None) => format!("{subject} exited with status {status}."),
            },
            TerminalLifecycle::Failed { message } => format!("{subject} failed: {message}"),
        })
    }

    /// The selected tab, every leaf of it, or its selected one alone
    /// while zoomed.
    pub(super) fn render_tab(&self, tab: &Tab, cx: &Context<Self>) -> AnyElement {
        let multi = !tab.window.zoomed && matches!(tab.window.root, Node::Split { .. });
        let body = if tab.window.zoomed {
            match tab.window.root.binding(tab.window.selected) {
                Some(binding) => self.leaf(tab, tab.window.selected, binding, multi, cx),
                None => div().flex_1().into_any_element(),
            }
        } else {
            self.node(tab, &tab.window.root, multi, cx)
        };
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .child(body)
            .into_any_element()
    }

    fn node(&self, tab: &Tab, node: &Node, multi: bool, cx: &Context<Self>) -> AnyElement {
        let (divider, axis, ratio, first, second) = match node {
            Node::Leaf { pane, binding, .. } => return self.leaf(tab, *pane, binding, multi, cx),
            Node::Split {
                divider,
                axis,
                ratio,
                first,
                second,
            } => (*divider, *axis, *ratio, first, second),
        };
        let first = self.node(tab, first, multi, cx);
        let second = self.node(tab, second, multi, cx);
        let drag = SplitDrag {
            worktree: tab.worktree.clone(),
            window: tab.window.id,
            divider,
            axis,
            rev: tab.rev,
            from: ratio,
        };
        let ratio = match &self.preview {
            Some(p) if p.drag == drag => p.ratio,
            _ => ratio,
        };
        let fraction = f32::from(ratio.get()) / 1000.;
        let dragging = self
            .preview
            .as_ref()
            .is_some_and(|p| p.drag.divider == divider && !p.released);
        let first = div()
            .flex()
            .flex_none()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .map(|part| match axis {
                Axis::LeftRight => part.w(relative(fraction)),
                Axis::TopBottom => part.h(relative(fraction)),
            })
            .child(first);
        let line = div()
            .flex_none()
            .bg(if dragging {
                style::stripe()
            } else {
                style::border()
            })
            .map(|line| match axis {
                Axis::LeftRight => line.w(px(1.)),
                Axis::TopBottom => line.h(px(1.)),
            });
        let second = div()
            .flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(second);
        // Over the line, wider than it, and after both panes so neither
        // covers it.
        let reset = drag.clone();
        let group = SharedString::from(format!("divider-{divider}"));
        let grab = div()
            .id(group.clone())
            .group(group.clone())
            .absolute()
            .occlude()
            .flex()
            .justify_center()
            .items_center()
            .map(|grab| match axis {
                Axis::LeftRight => grab
                    .top_0()
                    .bottom_0()
                    .left(relative(fraction))
                    .ml(px((1. - GRAB) / 2.))
                    .w(px(GRAB))
                    .cursor(CursorStyle::ResizeLeftRight),
                Axis::TopBottom => grab
                    .left_0()
                    .right_0()
                    .top(relative(fraction))
                    .mt(px((1. - GRAB) / 2.))
                    .h(px(GRAB))
                    .cursor(CursorStyle::ResizeUpDown),
            })
            // Under the pointer, its line lightens.
            .child(
                div()
                    .map(|line| match axis {
                        Axis::LeftRight => line.w(px(1.)).h_full(),
                        Axis::TopBottom => line.h(px(1.)).w_full(),
                    })
                    .group_hover(group, |s| s.bg(style::stripe())),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.dividers.pressed = Some(reset.clone());
                    if event.click_count == 2 {
                        this.set_ratio(&reset, Ratio::HALF, cx);
                    }
                }),
            )
            .on_drag(drag.clone(), |_, _, _, cx| cx.new(|_| EmptyView));
        let laid_out = self.dividers.bounds.clone();
        div()
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .when(axis == Axis::TopBottom, |split| split.flex_col())
            // Its panes and line fill it.
            .on_children_prepainted(move |children, _, _| {
                if let (Some(first), Some(second)) = (children.first(), children.get(2)) {
                    laid_out.borrow_mut().insert(divider, first.union(second));
                }
            })
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<SplitDrag>, _, cx| {
                    if *event.drag(cx) != drag {
                        return;
                    }
                    let ratio = ratio_at(drag.axis, event.bounds, event.event.position);
                    this.drag_to(&drag, ratio, cx);
                }),
            )
            .child(first)
            .child(line)
            .child(second)
            .child(grab)
            .into_any_element()
    }

    /// Follows a drag of `drag`'s divider to `ratio`.
    fn drag_to(&mut self, drag: &SplitDrag, ratio: Ratio, cx: &mut Context<Self>) {
        let current = self.tab.as_ref().is_some_and(|t| {
            t.worktree == drag.worktree && t.window.id == drag.window && t.rev == drag.rev
        });
        // A drag that couldn't be kept doesn't move the panes, and one let
        // go stays where it was let go until its record shows.
        if !current
            || !self.hub.read(cx).state().can_act()
            || self
                .preview
                .as_ref()
                .is_some_and(|p| p.released && p.drag == *drag)
        {
            return;
        }
        match &mut self.preview {
            Some(p) if p.drag == *drag && !p.released => {
                if p.ratio == ratio {
                    return;
                }
                p.ratio = ratio;
            }
            _ => {
                self.preview = Some(Preview {
                    drag: drag.clone(),
                    ratio,
                    released: false,
                })
            }
        }
        cx.notify();
    }

    /// Lets go of the dragged divider at `at`: its ratio there goes to
    /// chasmd, against the revision the drag started at.
    pub(super) fn release_drag(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let pressed = self.dividers.pressed.take();
        let drag = match &self.preview {
            Some(p) if !p.released => p.drag.clone(),
            // Started in the move it was let go in.
            _ if cx.has_active_drag() => match pressed {
                Some(drag) => drag,
                None => return,
            },
            _ => return,
        };
        let bounds = self.dividers.bounds.borrow().get(&drag.divider).copied();
        if let Some(bounds) = bounds {
            self.drag_to(&drag, ratio_at(drag.axis, bounds, at), cx);
        }
        let Some(preview) = self.preview.as_mut().filter(|p| !p.released) else {
            return;
        };
        preview.released = true;
        let (drag, ratio) = (preview.drag.clone(), preview.ratio);
        self.set_ratio(&drag, ratio, cx);
    }

    /// Sets `drag`'s divider to `ratio`, if its record is still at the
    /// drag's revision when it goes.
    fn set_ratio(&mut self, drag: &SplitDrag, ratio: Ratio, cx: &mut Context<Self>) {
        if ratio == drag.from || !self.hub.read(cx).state().can_act() {
            self.preview = None;
            cx.notify();
            return;
        }
        self.preview = Some(Preview {
            drag: drag.clone(),
            ratio,
            released: true,
        });
        self.ops.push_pinned(
            LayoutAction::SetRatio {
                target: workspace::target(&drag.worktree),
                window: drag.window,
                divider: drag.divider,
                ratio,
            },
            drag.rev,
        );
        self.send_layout(cx);
        cx.notify();
    }

    /// Forgets a preview its tab no longer draws: the record moved on,
    /// the tab changed or zoomed, or a drag ended out of sight.
    pub(super) fn settle_preview(&mut self, dragging: bool) {
        let keep = self.preview.as_ref().is_some_and(|p| {
            (p.released || dragging)
                && self.tab.as_ref().is_some_and(|t| {
                    t.worktree == p.drag.worktree
                        && t.window.id == p.drag.window
                        && t.rev == p.drag.rev
                        && !t.window.zoomed
                })
        });
        if !keep {
            self.preview = None;
        }
    }

    fn leaf(
        &self,
        tab: &Tab,
        pane: PaneId,
        binding: &Binding,
        multi: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        match self.stage() {
            Some(Stage::In(of)) if of == pane => self.staged(),
            Some(Stage::Beside(of, axis, side)) if of == pane => {
                let old = div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .child(self.own_leaf(tab, pane, binding, true, cx));
                let new = (div().flex_1().min_w_0().min_h_0().flex())
                    .map(|new| match (axis, side) {
                        (Axis::LeftRight, Side::After) => new.border_l_1(),
                        (Axis::LeftRight, Side::Before) => new.border_r_1(),
                        (Axis::TopBottom, Side::After) => new.border_t_1(),
                        (Axis::TopBottom, Side::Before) => new.border_b_1(),
                    })
                    .border_color(style::border())
                    .child(self.staged());
                let both = match side {
                    Side::Before => [new, old],
                    Side::After => [old, new],
                };
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .when(axis == Axis::TopBottom, |d| d.flex_col())
                    .children(both)
                    .into_any_element()
            }
            _ => self.own_leaf(tab, pane, binding, multi, cx),
        }
    }

    fn own_leaf(
        &self,
        tab: &Tab,
        pane: PaneId,
        binding: &Binding,
        multi: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let selected = tab.window.selected == pane;
        let slot = self.slots.get(&pane);
        let shows = Selection::from(binding);
        let at = Some(At {
            tab,
            pane,
            selected,
            multi,
        });
        let content = match binding {
            Binding::Agent { session } => {
                self.agent_pane(*session, slot.and_then(|s| s.chat.clone()), at, cx)
            }
            Binding::Terminal { terminal } => self.terminal_pane(*terminal, at, cx),
        };
        let (worktree, window) = (tab.worktree.clone(), tab.window.id);
        let ended = shows
            .terminal()
            .filter(|id| self.ended(*id).is_some())
            .and_then(|id| Some((id, self.model.shell(id)?.run)));
        let types_ahead = shows.terminal().filter(|id| self.types_ahead(*id));
        div()
            .id(SharedString::from(format!("pane-{pane}")))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .when_some(slot, |el, slot| el.track_focus(&slot.focus))
            // A click in another pane selects it, and goes on to what it
            // clicked.
            .capture_any_mouse_down(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                if event.button == MouseButton::Left {
                    this.select_pane(&worktree, window, pane, cx)
                }
            }))
            .when_some(ended, |el, (id, run)| {
                el.capture_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    let k = &event.keystroke;
                    if k.key == "enter" && !k.modifiers.modified() {
                        cx.stop_propagation();
                        if !event.is_held {
                            this.reopen(id, run, cx);
                        }
                    }
                }))
            })
            .when_some(types_ahead, |el, id| {
                el.capture_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    if this.type_ahead(id, &event.keystroke, cx) {
                        cx.stop_propagation();
                    }
                }))
            })
            .child(content)
            .into_any_element()
    }

    /// Whether what is typed in terminal `id`'s pane waits for its shell:
    /// one that starts once its worktree has its files, until its screen
    /// is there.
    fn types_ahead(&self, id: TerminalId) -> bool {
        let Some(row) = self.model.shell(id).filter(|row| row.program.is_none()) else {
            return false;
        };
        match row.lifecycle {
            TerminalLifecycle::Waiting {} => true,
            TerminalLifecycle::Starting {} => self.typed.contains_key(&id),
            _ => false,
        }
    }

    /// Whether terminal `id` starts only once its worktree's setup is far
    /// enough.
    pub(super) fn waits(&self, id: TerminalId) -> bool {
        (self.model.shell(id)).is_some_and(|row| row.lifecycle == TerminalLifecycle::Waiting {})
    }

    /// Takes `key`, typed for the shell `id` before it runs. Returns false
    /// for one that isn't text or edits it.
    fn type_ahead(
        &mut self,
        id: TerminalId,
        key: &gpui::Keystroke,
        cx: &mut Context<Self>,
    ) -> bool {
        let mods = key.modifiers;
        let paste = gpui::Modifiers {
            shift: false,
            ..mods
        } == gpui::Modifiers::secondary_key(cx);
        let typed = self.typed.entry(id).or_default();
        if key.key == "v" && paste {
            let text = chasm_editor::take_clipboard(cx).and_then(|item| item.text());
            typed.push_str(&text.unwrap_or_default());
        } else if mods.platform || mods.control {
            return false;
        } else {
            match key.key.as_str() {
                "enter" => typed.push('\n'),
                "tab" => typed.push('\t'),
                "backspace" => {
                    typed.pop();
                }
                _ => match &key.key_char {
                    Some(text) => typed.push_str(text),
                    None => return false,
                },
            }
        }
        cx.notify();
        true
    }

    /// The main area showing one agent or shell outside every worktree.
    pub(super) fn loose_leaf(&self, shows: Selection, cx: &Context<Self>) -> AnyElement {
        match shows {
            Selection::Agent(id) => self.agent_pane(id, self.loose_chat.clone(), None, cx),
            Selection::Terminal(id) => self.terminal_pane(id, None, cx),
            Selection::Automation { id, run } => self.automation_page(id, run, cx),
        }
    }

    /// Selects `pane` of the tab on screen, unless it is selected and
    /// nothing on its way may move the selection.
    pub(super) fn select_pane(
        &mut self,
        worktree: &WorktreeRef,
        window: WindowId,
        pane: PaneId,
        cx: &mut Context<Self>,
    ) {
        self.traversal = None;
        let selected = self
            .tab
            .as_ref()
            .is_some_and(|t| t.window.id == window && t.window.selected == pane);
        // A click in the selected pane leaves its session's rename to its
        // editor, which a click in it places the caret in and losing focus
        // commits.
        if !(selected
            && self
                .renaming
                .as_ref()
                .is_some_and(|r| r.session().is_some()))
        {
            self.commit_rename(cx);
        }
        // Picked already, or on its way: it isn't asked for again.
        let picking = self.ops.selecting_pane(worktree) == Some((window, pane));
        if selected && (picking || !self.ops.busy(worktree)) {
            // An ended shell's pane takes the keys again.
            self.focus_selected = true;
            cx.notify();
            return;
        }
        // A click while chasmd can't take it isn't kept for later.
        if !self.lists_current(cx) {
            return;
        }
        self.layout(
            LayoutAction::SelectPane {
                target: workspace::target(worktree),
                window,
                pane,
            },
            cx,
        );
        if !selected {
            self.note_pick();
        }
    }

    /// Opens a new shell beside `pane`, after it along `axis`.
    fn split_pane(
        &mut self,
        worktree: &WorktreeRef,
        window: WindowId,
        pane: PaneId,
        axis: Axis,
        cx: &mut Context<Self>,
    ) {
        if !self.lists_current(cx) {
            return;
        }
        self.layout(
            LayoutAction::Place {
                target: workspace::target(worktree),
                resource: PlaceResource::Shell { cwd: None },
                at: Placement::Split {
                    window,
                    pane,
                    axis,
                    side: Side::After,
                },
            },
            cx,
        );
    }

    /// Follows the terminal `id`'s ended `run` with a new one, in the
    /// directory it was last in, or in its worktree once that is offered.
    fn reopen(&mut self, id: TerminalId, run: RunSeq, cx: &mut Context<Self>) {
        if self.model.shell(id).is_none_or(|row| row.run != run)
            || self.ended(id).is_none()
            || !self.lists_current(cx)
            || self.reopening.values().any(|(t, _)| *t == id)
        {
            return;
        }
        // chasmd looks for the directory again each time, so one restored
        // since is found.
        let fallback = self.cwd_gone.get(&id).is_some_and(|gone| gone.run == run);
        let action = Action::ReopenTerminal {
            terminal: id,
            expected_run: run,
            fallback_to_worktree: fallback,
        };
        let action = self.act_then(action, cx, Self::reopened);
        self.reopening.insert(action, (id, run));
        self.await_run(action, id, run, cx);
        self.notice = None;
        cx.notify();
    }

    /// chasmd answered the `ReopenTerminal` `action`.
    fn reopened(
        &mut self,
        action: ActionId,
        result: chasm_protocol::ActResult,
        cx: &mut Context<Self>,
    ) {
        let Some((id, run)) = self.reopening.remove(&action) else {
            return;
        };
        let reason = match &result {
            chasm_protocol::ActResult::Rejected { reason } => Some(reason),
            chasm_protocol::ActResult::Done { .. } => None,
        };
        match reason {
            None => {
                self.cwd_gone.remove(&id);
            }
            Some(Rejection::CwdGone { path, worktree }) => {
                self.cwd_gone.insert(
                    id,
                    CwdGone {
                        run,
                        path: path.clone(),
                        worktree: worktree.clone(),
                    },
                );
            }
            // Another reopen got there first, or the run is still going
            // as far as chasmd knows: the Index tells what it is.
            Some(
                Rejection::StaleRun { .. } | Rejection::RunNotEnded {} | Rejection::NotFound {},
            ) => {}
            Some(reason) => {
                self.notice = Some(Notice::Failed(format!(
                    "Couldn't open a shell: {}",
                    crate::actions::draft::describe(reason)
                )));
            }
        }
        cx.notify();
    }

    fn agent_pane(
        &self,
        id: chasm_model::SessionId,
        chat: Option<Entity<ChatView>>,
        at: Option<At>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let header = self.agent_header(id, chat.as_ref(), at.as_ref(), cx);
        // Files dropped on the header go into the chat's composer, as on
        // the chat itself.
        let header = match &chat {
            Some(chat) => {
                let (over, dropped) = (chat.downgrade(), chat.downgrade());
                div()
                    .flex_none()
                    .on_drag_move(
                        move |event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _, cx| {
                            let inside = event.bounds.contains(&event.event.position);
                            over.update(cx, |chat, cx| chat.drag_over_host(inside, cx))
                                .ok();
                        },
                    )
                    .on_drop(move |paths: &gpui::ExternalPaths, window, cx| {
                        dropped
                            .update(cx, |chat, cx| chat.drop_files(paths, window, cx))
                            .ok();
                    })
                    .child(header)
                    .into_any_element()
            }
            None => header.into_any_element(),
        };
        let body = match chat {
            // A cached view: typing in another chat, or output in another
            // pane, doesn't draw this one again.
            Some(chat) => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(self.pane_replay.child(chat))
                .into_any_element(),
            None => div().flex_1().into_any_element(),
        };
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// A terminal's pane: a header with what it runs and where, then its
    /// screen, or why it has none.
    fn terminal_pane(&self, id: TerminalId, at: Option<At>, cx: &Context<Self>) -> AnyElement {
        let row = self.model.shell(id);
        let mounted = self.terminals.get(&id);
        let process = row.map_or("shell", |r| r.name());
        let name = at.as_ref().and_then(At::name).unwrap_or(process);
        let label = if name == process || process == "shell" {
            name.to_owned()
        } else {
            format!("{name} · {process}")
        };
        let is_remote = !self.host.id().is_local();
        let path = row
            .and_then(|r| r.cwd.clone().or_else(|| Some(r.worktree.path.clone())))
            .map(|p| {
                if is_remote {
                    // Never rewrite remote paths against the local $HOME.
                    p
                } else {
                    crate::paths::tilde(&p)
                }
            })
            .unwrap_or_default();
        let host_badge = crate::hosts::HostRegistry::try_global(cx).and_then(|reg| {
            let reg = reg.read(cx);
            if !reg.is_multi_host() && !is_remote {
                return None;
            }
            let name = reg.host_display_name(self.host.id()).to_owned();
            let color = if is_remote {
                style::accent()
            } else {
                style::muted()
            };
            Some(
                div()
                    .id(SharedString::from(format!("terminal-host-{id}")))
                    .children(crate::dev_control::maybe_target(|| "terminal-header-host"))
                    // A narrow pane shortens the host before the shell's title.
                    .min_w(style::r(48.))
                    .max_w(style::r(180.))
                    .map(|mut d| {
                        d.style().flex_shrink = Some(4.);
                        d
                    })
                    .flex()
                    .items_center()
                    .gap(style::space::S4)
                    .ty(style::ty::LABEL)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(
                        icon(
                            if is_remote {
                                Icon::Server
                            } else {
                                Icon::Laptop
                            },
                            style::icon::I12,
                        )
                        .flex_none()
                        .text_color(color),
                    )
                    .child(div().min_w_0().truncate().child(SharedString::from(name))),
            )
        });
        // One that waits says so in its place.
        let waits = row.is_some_and(|r| r.lifecycle == TerminalLifecycle::Waiting {});
        let tag = (row.filter(|_| !waits)).and_then(|r| sidebar::shell_tag(&r.lifecycle));
        let setup = self.setup_head(Selection::Terminal(id), at.as_ref(), cx);
        let stopped =
            (row.and_then(|r| self.model.setup_in(&r.worktree))).filter(|op| op.stopped());
        let setup_stopped = stopped.is_some();
        let runs = row.is_some_and(|r| r.waits_to_run.is_some());
        let start = (stopped.filter(|op| waits && runs && !op.placed)).map(|_| {
            let can_act = self.hub.read(cx).state().can_act();
            let name = format!("start-{id}");
            crate::chat::ui::button(
                name.clone(),
                "Start anyway",
                crate::chat::ui::Tone::Secondary,
                can_act,
            )
            .h(style::r(22.))
            .debug_selector(move || name)
            .when(can_act, |b| {
                b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.act_then(
                        Action::StartTerminal { terminal: id },
                        cx,
                        |this, _, result, cx| this.pane_started(&result, cx),
                    );
                }))
            })
        });
        let lead = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            .overflow_hidden()
            .child(icon(Icon::Terminal, style::icon::I13).text_color(style::muted()))
            .when_some(host_badge, |d, badge| {
                d.child(badge).child(
                    div()
                        .flex_none()
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .child("·"),
                )
            })
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .ty(style::ty::CODE)
                    // The selected pane's is brightest.
                    .text_color(if at.as_ref().is_none_or(|a| a.selected) {
                        style::strong()
                    } else {
                        style::text2()
                    })
                    .child(SharedString::from(label)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_color(style::faint())
                    .child(SharedString::from(path))
                    .beside(style::ty::CAPTION.mono(), style::ty::CODE),
            )
            .children(tag.map(|(tag, color)| {
                div()
                    .flex_none()
                    .text_color(color)
                    .child(SharedString::from(tag))
                    .beside(style::ty::CAPTION, style::ty::CODE)
            }))
            .children(start);
        let header = self.header(at.as_ref(), lead.into_any_element(), setup, Some(id), cx);
        let dim = at.as_ref().is_some_and(|a| a.multi && !a.selected);
        // What it says once its run ended: the reason, and how to go on.
        let ended = self.ended(id).map(|reason| {
            let pending = self.reopening.values().any(|(t, _)| *t == id);
            let gone = self
                .cwd_gone
                .get(&id)
                .filter(|g| row.is_some_and(|r| r.run == g.run));
            let next = match gone {
                _ if pending => "Opening a shell…".to_owned(),
                _ if at.is_none() => String::new(),
                Some(g) if g.path == g.worktree => {
                    format!(
                        "{} is gone, and so is its worktree. ↵ tries again",
                        crate::paths::tilde(&g.path)
                    )
                }
                Some(g) => format!(
                    "{} is gone. ↵ opens a shell in {}",
                    crate::paths::tilde(&g.path),
                    crate::paths::tilde(&g.worktree)
                ),
                // Where chasmd starts it: the run's last reported directory.
                // Without one it starts where the run did, which the row
                // doesn't carry, so the hint names no directory.
                None => match row
                    .and_then(|r| r.cwd.as_deref())
                    .and_then(|p| std::path::Path::new(p).file_name())
                {
                    Some(dir) => format!("↵ opens a shell in {}", dir.to_string_lossy()),
                    None => "↵ opens a shell".to_owned(),
                },
            };
            (reason, next)
        });
        let new_shell_btn = |btn_id: SharedString, run: RunSeq| {
            div()
                .id(btn_id)
                .children(crate::dev_control::maybe_target(|| "terminal-new-shell"))
                .flex_none()
                .px(style::space::S8)
                .py(style::space::S2)
                .rounded(style::radius::R5)
                .border_1()
                .border_color(style::edge())
                .bg(style::panel2())
                .cursor_pointer()
                .ty(style::ty::LABEL)
                .text_color(style::text())
                .hover(|s| s.bg(style::hover()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.reopen(id, run, cx);
                }))
                .child("Start new shell")
        };
        let body = match (mounted, &ended) {
            (Some(mounted), _) => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(style::terminal_bg())
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        // The pane paints its own padding: see `terminal_padding`.
                        // A cached view: output in another pane doesn't repaint this one.
                        .child(self.pane_replay.child(mounted.pane.clone()))
                        .when(
                            ended.is_none() && at.as_ref().is_none_or(|a| a.selected),
                            |d| {
                                d.when_some(terminal_target(mounted, cx), |d, id| {
                                    d.children(crate::dev_control::maybe_target(|| id))
                                })
                            },
                        )
                        // Other panes' screens recede while there are some.
                        .with_spring(
                            SharedString::from(format!("screen-{id}")),
                            SpringAnimation::new(style::motion::fade_spring())
                                .to(style::InactivePaneOpacity::of(dim, cx)),
                            |screen, opacity| screen.opacity(opacity),
                        ),
                )
                .children(ended.as_ref().map(|(reason, next)| {
                    let action = row.filter(|_| self.lists_current(cx)).map(|r| {
                        new_shell_btn(
                            SharedString::from(format!("terminal-new-shell-{id}")),
                            r.run,
                        )
                    });
                    div()
                        .flex()
                        .items_center()
                        .gap(style::space::S8)
                        .px(style::r(12.))
                        .pb(style::r(10.))
                        .child(div().flex_1().min_w_0().child(ended_line(reason, next)))
                        .children(action)
                })),
            // The screen is gone: what it said is lost, as after a restart.
            (None, Some((reason, next))) => div()
                .flex_1()
                .bg(style::terminal_bg())
                .px(style::r(12.))
                .pt(style::r(8.))
                .flex()
                .flex_col()
                .gap(style::space::S8)
                .child(ended_line(reason, next))
                .children(row.filter(|_| self.lists_current(cx)).map(|r| {
                    new_shell_btn(
                        SharedString::from(format!("terminal-new-shell-empty-{id}")),
                        r.run,
                    )
                    .self_start()
                })),
            (None, None) if waits || self.types_ahead(id) => {
                self.waiting_terminal(id, setup_stopped)
            }
            (None, None) => {
                let disconnected_remote = is_remote && self.remote_terminals_suspended(cx);
                let host_name = crate::hosts::HostRegistry::try_global(cx)
                    .map(|reg| reg.read(cx).host_display_name(self.host.id()).to_owned())
                    .unwrap_or_else(|| "remote server".to_owned());
                let explicit = crate::hosts::HostRegistry::try_global(cx).is_some_and(|reg| {
                    reg.read(cx).entry(self.host.id()).is_some_and(|e| {
                        matches!(
                            e.status(cx),
                            crate::hosts::HostStatus::ExplicitlyDisconnected
                        )
                    })
                });
                let text = match row.map(|r| &r.lifecycle) {
                    _ if disconnected_remote && explicit => {
                        format!("{host_name} is disconnected. Reconnect to use this shell.")
                    }
                    _ if disconnected_remote => {
                        format!("{host_name} is offline. Input is blocked until you reconnect.")
                    }
                    None => "Waiting for this shell…".into(),
                    Some(TerminalLifecycle::Blocked { message }) => {
                        format!("chasmd can't reach this shell: {message}")
                    }
                    Some(_) => "Starting shell…".to_owned(),
                };
                let reconnect = match self.host.id() {
                    HostId::Remote(server_id) if disconnected_remote => {
                        let server_id = server_id.clone();
                        Some(
                            div()
                                .id(SharedString::from(format!("terminal-reconnect-host-{id}")))
                                .children(crate::dev_control::maybe_target(|| "terminal-reconnect"))
                                .px(style::space::S10)
                                .py(style::space::S4)
                                .rounded(style::radius::R5)
                                .border_1()
                                .border_color(style::edge())
                                .bg(style::panel2())
                                .cursor_pointer()
                                .ty(style::ty::LABEL)
                                .text_color(style::text())
                                .hover(|s| s.bg(style::hover()))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(reg) = HostRegistry::try_global(cx) {
                                        let _ = reg
                                            .update(cx, |r, cx| r.reconnect_remote(&server_id, cx));
                                    }
                                }))
                                .child("Reconnect"),
                        )
                    }
                    _ => None,
                };
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(style::space::S8)
                    .items_center()
                    .justify_center()
                    .bg(style::terminal_bg())
                    .child(placeholder(text))
                    .children(reconnect)
            }
        };
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// A terminal pane's header: `lead` says what it shows, and the
    /// pane's controls follow it.
    fn header(
        &self,
        at: Option<&At>,
        lead: AnyElement,
        setup: Option<super::setup::Head>,
        terminal: Option<TerminalId>,
        cx: &Context<Self>,
    ) -> Div {
        let terse = setup.as_ref().is_some_and(|head| head.terse);
        let (setup, over) = match setup {
            Some(head) => {
                let says = (head.status.is_some() || head.end.is_some()).then(|| {
                    div()
                        .flex_none()
                        .max_w(relative(0.75))
                        .flex()
                        .items_center()
                        .gap(style::space::S10)
                        .children(head.status)
                        .children(head.end)
                });
                (says, head.over)
            }
            None => (None, Vec::new()),
        };
        let lifted = at.is_some_and(|a| a.multi && a.selected);
        let bar = div()
            .h(style::height::H32)
            .pl(style::space::S12)
            .pr(style::space::S6)
            .flex()
            .items_center()
            .gap(style::space::S8)
            .overflow_hidden()
            .border_b_1()
            .border_color(style::border())
            .bg(if lifted {
                style::panel2()
            } else {
                style::panel()
            })
            .whitespace_nowrap()
            .child(lead)
            .children(setup)
            .child(self.controls(at, terminal, terse, cx));
        div().relative().flex_none().child(bar).children(over)
    }

    /// A pane whose terminal starts once its worktree's setup is far
    /// enough: a shell's, with what was typed for it, or a command's. It
    /// is no terminal yet, and doesn't look like one.
    fn waiting_terminal(&self, id: TerminalId, stopped: bool) -> Div {
        let command = (self.model.shell(id)).and_then(|row| row.waits_to_run.clone());
        let pane = div().flex_1().min_h_0().overflow_hidden().bg(style::bg());
        let Some(command) = command else {
            let typed = self.typed.get(&id).filter(|text| !text.is_empty());
            return pane
                .px(style::r(14.))
                .pt(style::r(12.))
                .flex()
                .flex_col()
                .gap(style::space::S12)
                .debug_selector(|| "shell-waits".into())
                .child(
                    div()
                        .ty(style::ty::UI)
                        .text_color(style::muted())
                        .child("The shell starts here once the files are checked out.")
                        .child(div().child("You can type already.")),
                )
                .children(typed.map(|text| {
                    div()
                        .ty(style::ty::CODE)
                        .text_color(style::text2())
                        .debug_selector(|| "shell-typed".into())
                        .child(SharedString::from(text.clone()))
                }));
        };
        pane.flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(style::space::S6)
            .px(style::r(20.))
            .debug_selector(|| "command-waits".into())
            .child(
                div()
                    .max_w_full()
                    .text_center()
                    .ty(style::ty::CODE)
                    .text_color(style::muted())
                    .child(SharedString::from(command)),
            )
            .child(
                div()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(if stopped {
                        "Waiting for setup"
                    } else {
                        "Starts when setup is done"
                    }),
            )
    }

    /// chasmd answered a `StartTerminal`.
    fn pane_started(&mut self, result: &chasm_protocol::ActResult, cx: &mut Context<Self>) {
        // One that waits no more has started by itself.
        if let chasm_protocol::ActResult::Rejected { reason } = result
            && !matches!(reason, Rejection::AlreadyResolved {})
        {
            let why = crate::actions::draft::describe(reason);
            self.notice = Some(Notice::Failed(format!("Couldn't start it: {why}")));
            cx.notify();
        }
    }

    pub(super) fn header_title(
        &self,
        id: chasm_model::SessionId,
        agent: Option<&AgentRow>,
    ) -> String {
        self.submitted_titles.get(&id).map_or_else(
            || sidebar::model::agent_name(agent),
            |(_, title)| title.clone(),
        )
    }

    /// An agent pane's header: its session's title, with the pane's
    /// controls, over what it is doing, which agent and model run it, and
    /// where, with the worktree branch's pull request.
    fn agent_header(
        &self,
        id: chasm_model::SessionId,
        chat: Option<&Entity<ChatView>>,
        at: Option<&At>,
        cx: &Context<Self>,
    ) -> Div {
        let can_act = self.hub.read(cx).state().can_act();
        // A tab may hold another profile's agent.
        let agent = self.model.agent(id).or_else(|| self.all.agent(id));
        if let Some(agent) = agent.filter(|a| a.role.is_side_chat()) {
            return self.side_chat_header(agent, at, cx);
        }
        let title = self.header_title(id, agent);
        let pane_label = at.and_then(|a| a.chat_label(&title, style::ty::TITLE));
        let live = chat.and_then(|c| c.read(cx).subagent_status(cx));
        let as_of = self.hub.read(cx).as_of();
        let status = sidebar::status_label(agent, self.loaded, live);
        let status = match agent {
            Some(_) if as_of.lost() => status.last_known(),
            _ => status,
        };
        let setup = self.setup_head(Selection::Agent(id), at, cx);
        let terse = setup.as_ref().is_some_and(|head| head.terse);
        let (setup, setup_end, setup_over) = match setup {
            Some(head) => (head.status, head.end, head.over),
            None => (None, None, Vec::new()),
        };
        // The setup its prompts wait on is what the agent is at; another
        // agent's is said beside it.
        let own = self.model.setup_of(id).is_some();
        let (setup, setup_aside) = if own { (setup, None) } else { (None, setup) };
        let sep = || {
            div()
                .flex_none()
                .w(style::border::HAIRLINE)
                .h(style::space::S10)
                .bg(style::edge())
        };
        // Whether its process runs isn't known of a machine that is away.
        let tip = agent.filter(|_| !as_of.lost()).and_then(|a| {
            let idle_stop = cx.try_global().copied().unwrap_or_default();
            let memory = crate::resources::Latest::get_for(self.host.id(), cx).and_then(|s| {
                crate::resources::runtime(&s, a.id).map(|j| crate::fmt::bytes(j.footprint))
            });
            sidebar::process_tip(a, sidebar::now_ms(), idle_stop, memory.as_deref())
        });
        // A label that names one subagent opens it.
        let opens = status.opens.clone().zip(chat.cloned());
        // In a narrow pane the status gives way last, its quieter second
        // part before its first: a part that does not shrink but is capped
        // at its row's width gives way only once the others are gone.
        let words = div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(style::space::S7)
            .child(
                div()
                    .flex_none()
                    .max_w_full()
                    .truncate()
                    .child(SharedString::from(status.text)),
            )
            .children(status.also.map(|also| {
                div()
                    .min_w_0()
                    .truncate()
                    .ml(style::space::S4)
                    .text_color(style::faint())
                    .child(SharedString::from(also))
            }));
        let status = div()
            .id(SharedString::from(format!("header-status-{id}")))
            .flex_none()
            .max_w_full()
            .flex()
            .items_center()
            .gap(style::space::S7)
            .text_color(status.color)
            .child(crate::icons::beside_text(
                status_icon(status.glyph, style::icon::I14, status.tone),
                style::ty::LABEL,
                cx,
            ))
            .child(words)
            .when_some(opens, |d, (task, chat)| {
                d.px(style::space::S4)
                    .mx(-style::space::S4)
                    .rounded(style::radius::R4)
                    .cursor_pointer()
                    .hover(|s| s.bg(style::hover()))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        chat.update(cx, |chat, cx| chat.open_subagent(task.clone(), cx));
                    })
            })
            .when_some(tip, |d, tip| {
                let tip = SharedString::from(tip);
                d.tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
            });
        let status = match setup {
            // Its hover pill reaches past its text.
            Some(setup) => div()
                .flex_none()
                .max_w_full()
                .mx(-style::space::S4)
                .child(setup),
            None => div().flex_none().max_w_full().flex().child(status),
        };
        // It opens the menu that hands the agent over to another harness.
        let harness = agent.map(|a| {
            let model = chat.and_then(|c| c.read(cx).model_name(cx));
            div()
                .id(SharedString::from(format!("header-harness-{id}")))
                .min_w_0()
                .flex_shrink(100.)
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(style::space::S6)
                .px(style::space::S4)
                .mx(-style::space::S4)
                .rounded(style::radius::R4)
                .cursor_pointer()
                .hover(|s| s.bg(style::hover()))
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    let target = MenuTarget::Harness(id);
                    this.sidebar_event(
                        SidebarEvent::OpenMenu(target, chasm_ui::menu::press_position(event)),
                        cx,
                    );
                }))
                .child(crate::icons::beside_text(
                    crate::harness::mark(a.harness, style::icon::I14, style::muted(), 1.),
                    style::ty::LABEL,
                    cx,
                ))
                .child(div().min_w_0().truncate().child(a.harness.display_name()))
                .children(model.map(|m| {
                    div()
                        .min_w_0()
                        .flex_shrink(100.)
                        .truncate()
                        .text_color(style::faint())
                        .child(m)
                }))
        });
        // An agent that bypasses permissions, or will, says so beside it.
        let bypass = chat.and_then(|c| {
            let label = c.read(cx).bypass_label(cx)?;
            Some(div().flex_none().child(label))
        });
        // When the next wake-up is, with the popover that lists them all.
        let wakeups = chat.and_then(|c| {
            let me = c.downgrade();
            let chat = c.read(cx);
            let mark = chat.wakeup_mark(me.clone(), cx)?;
            let popover = chat.wakeup_popover(me, cx);
            Some(
                div()
                    .relative()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(style::space::S10)
                    .child(sep())
                    .child(mark)
                    .children(
                        popover.map(|p| div().absolute().top(style::height::H18).left_0().child(p)),
                    ),
            )
        });
        // How many watches check for the chat, with the popover that shows
        // how each is doing.
        let watches = chat.and_then(|c| {
            let me = c.downgrade();
            let chat = c.read(cx);
            let mark = chat.watch_mark(me.clone(), cx)?;
            let popover = chat.watch_popover(me, cx);
            Some(
                div()
                    .relative()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(style::space::S10)
                    .child(sep())
                    .child(mark)
                    .children(
                        popover.map(|p| div().absolute().top(style::height::H18).left_0().child(p)),
                    ),
            )
        });
        // The place gives way first in a narrow pane, then the harness. In a
        // worktree, it opens the worktree's menu.
        let worktree = agent.and_then(|a| a.worktree.clone());
        // Where a move takes it, until it is there or has stopped short.
        let moving = (self.model.move_of(id)).filter(|op| !op.stopped());
        // The project is in the row's LABEL, the branch in mono: the
        // branch shares the project's baseline, the chevron centres on its
        // lowercase letters.
        let (row, branch) = (style::ty::LABEL, style::ty::CAPTION.mono());
        let branch_drop = branch.drop_beside(row, cx);
        let chevron_drop = row.x_middle(cx);
        let chevron = || {
            div()
                .flex_none()
                .mx(-style::space::S2)
                .relative()
                .top(chevron_drop)
                .child(icon(Icon::ChevronRight, style::icon::I10).text_color(style::faint()))
        };
        let name = |text: String| {
            div()
                .min_w_0()
                .truncate()
                .relative()
                .top(branch_drop)
                .ty(branch)
                .child(SharedString::from(text))
        };
        let host_badge = crate::hosts::HostRegistry::try_global(cx).and_then(|reg| {
            let reg = reg.read(cx);
            if !reg.is_multi_host() && self.host.id().is_local() {
                return None;
            }
            let name = reg.host_display_name(self.host.id()).to_owned();
            let color = if self.host.id().is_local() {
                style::muted()
            } else {
                style::accent()
            };
            Some(
                div()
                    .id(SharedString::from(format!("header-host-{id}")))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(style::space::S6)
                    .child(
                        icon(
                            if self.host.id().is_local() {
                                Icon::Laptop
                            } else {
                                Icon::Server
                            },
                            style::icon::I14,
                        )
                        .text_color(color),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(color)
                            .child(SharedString::from(name)),
                    ),
            )
        });
        let place = agent
            .and_then(|a| self.model.place(a))
            .map(|(project, base, at)| {
                // Where it is going is what matters beside where it is.
                let base = base.filter(|_| moving.is_none());
                div()
                    .id(SharedString::from(format!("header-place-{id}")))
                    .min_w_0()
                    .flex_shrink(10000.)
                    .flex()
                    .items_center()
                    .gap(style::space::S6)
                    .overflow_hidden()
                    // The project gives way last, once the branches are gone.
                    .child(
                        div()
                            .flex_none()
                            .max_w_full()
                            .truncate()
                            .child(SharedString::from(project.to_owned())),
                    )
                    .child(chevron())
                    .when_some(base, |place, base| {
                        let tip = SharedString::from(format!("{at} is based on {base}"));
                        // Collapse the base and its separator together before
                        // giving up space for the current branch.
                        let prefix = div()
                            .flex()
                            .items_center()
                            .gap(style::space::S6)
                            .min_w_0()
                            .flex_shrink(6.)
                            .overflow_hidden()
                            .child(
                                name(base.to_owned())
                                    .min_w(style::space::S12)
                                    .text_color(style::muted()),
                            )
                            .child(chevron());
                        place
                            .child(prefix)
                            .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
                    })
                    .child(name(at).when(moving.is_none(), |d| d.text_color(style::soft())))
                    .when_some(moving, |place, op| {
                        let waits = op.state == WorktreeOpState::Waiting {};
                        place
                            .child(crate::icons::beside_text(
                                icon(Icon::ArrowRight, style::icon::I12)
                                    .text_color(style::accent()),
                                row,
                                cx,
                            ))
                            .child(
                                name(crate::chat::launch::moves_to(op)).text_color(style::soft()),
                            )
                            .when(waits, |d| {
                                d.child(div().flex_none().child("when this turn ends"))
                            })
                    })
                    .when_some(worktree, |place, worktree| {
                        place
                            .px(style::space::S4)
                            .mx(-style::space::S4)
                            .rounded(style::radius::R4)
                            .cursor_pointer()
                            .hover(|s| s.bg(style::hover()))
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                let target = MenuTarget::Worktree(worktree.clone());
                                let at = chasm_ui::menu::press_position(event);
                                this.sidebar_event(SidebarEvent::OpenMenu(target, at), cx);
                            }))
                    })
            });
        // The worktree's diff, as its sidebar line counts it.
        let stats = agent
            .and_then(|a| a.worktree.as_ref())
            .and_then(|at| {
                let (_, group) = self.model.worktree(at)?;
                let shell = cx.entity().downgrade();
                let at = at.clone();
                sidebar::stats::header(group, move |scope, window, cx| {
                    shell
                        .update(cx, |shell, cx| {
                            shell.open_changes_at(at.clone(), scope, window, cx)
                        })
                        .ok();
                })
            })
            .map(|stats| div().flex_none().child(stats));
        let pr = agent
            .and_then(|a| self.model.pr(a).zip(a.worktree.clone()))
            .map(|(pr, worktree)| {
                let of = self.host.id().bind(worktree);
                sidebar::pr_badge(format!("header-pr-{id}"), pr, true, of)
            });
        // A part that gives way takes its separator with it, so no
        // separator is left beside nothing.
        let with_sep = |part: Stateful<Div>, shrink: f32| {
            div()
                .min_w_0()
                .flex_shrink(shrink)
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(style::space::S10)
                // Room for the part's hover pill past its right edge.
                .pr(style::space::S4)
                .mr(-style::space::S4)
                .child(sep())
                .child(part)
        };
        let meta = div()
            .h(style::height::H18)
            .min_w_0()
            .flex()
            .items_center()
            .gap(style::space::S10)
            .overflow_hidden()
            // Room for the hover pills that reach past the first part's
            // edge.
            .pl(style::space::S4)
            .ml(-style::space::S4)
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .child(status)
            .when_some(harness, |m, h| m.child(with_sep(h, 100.)))
            .when_some(bypass, |m, b| m.child(sep()).child(b))
            .children(wakeups)
            .children(watches)
            .when_some(host_badge, |m, h| m.child(with_sep(h, 0.)))
            .when_some(place, |m, p| m.child(with_sep(p, 10000.)))
            .children(stats)
            .children(pr);
        let title = match self.renaming.as_ref().filter(|r| r.session() == Some(id)) {
            Some(renaming) => self.rename_editor(renaming, cx),
            None => div()
                .id(SharedString::from(format!("session-title-{id}")))
                .debug_selector(move || format!("session-title-{id}"))
                .children(crate::dev_control::maybe_target(|| {
                    format!("session-title-{id}")
                }))
                .when(self.shown_changes().is_none(), |d| {
                    d.children(crate::dev_control::maybe_target(|| {
                        format!("session-without-changes-{id}")
                    }))
                })
                .self_start()
                .max_w_full()
                .overflow_hidden()
                .text_ellipsis()
                .child(SharedString::from(title))
                .when(can_act && self.model.agent(id).is_some(), |title| {
                    title
                        .cursor_pointer()
                        .tooltip(|_, cx| {
                            crate::tooltip::command(
                                "Double-click to rename session",
                                Cmd::RenameSession,
                                cx,
                            )
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                if event.click_count == 2 {
                                    window.prevent_default();
                                    this.start_session_rename(id, cx);
                                }
                            }),
                        )
                })
                .into_any_element(),
        };
        let top = div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(style::space::S8)
            .children(pane_label)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .ty(style::ty::TITLE)
                    // The header's height, so the title centres in it.
                    .line_height(style::height::H26)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(style::strong())
                    .child(title),
            )
            .children(self.side_chats_button(id, cx))
            .children(setup_aside)
            .children(setup_end);
        let top = top.when(chat.is_some() && !terse, |top| {
            let open = self.browser_open(id, cx);
            let label = match (open, self.server_ports(cx)) {
                (true, None) => "Hide the local page".to_owned(),
                (true, Some(_)) => "Hide the page".to_owned(),
                (false, None) => "Open a local page beside the chat".to_owned(),
                (false, Some(at)) => format!("Open a page from {} beside the chat", at.server),
            };
            let name = SharedString::from(format!("browser-{id}"));
            top.child(
                pane_button(name.clone(), Icon::Globe, label, Cmd::ToggleBrowser, true)
                    .children(crate::dev_control::maybe_target(|| name))
                    // Lit while its pane shows, as a pressed toggle.
                    .when(open, |button| button.bg(style::sel()))
                    .on_click(cx.listener(move |shell, _: &ClickEvent, window, cx| {
                        shell.open_browser(id, window, cx)
                    })),
            )
        });
        let top = top.children(
            (chat.is_some() && !terse)
                .then(|| self.device_button(id, cx))
                .flatten(),
        );
        let top = top
            .children(self.hub.read(cx).shows_offline().then(read_only))
            .child(self.controls(at, None, terse, cx));
        div()
            .relative()
            .flex_none()
            .pt(style::space::S9)
            .pb(style::space::S10)
            .pl(style::space::S20)
            .pr(style::space::S16)
            .flex()
            .flex_col()
            .gap(style::space::S4)
            .border_b_1()
            .border_color(style::border())
            .whitespace_nowrap()
            .child(top)
            .child(meta)
            .children(setup_over)
    }

    /// A side chat pane's header: what it is, a dot while it works or
    /// waits on the user, and the buttons that delete it and the pane's.
    fn side_chat_header(&self, agent: &AgentRow, at: Option<&At>, cx: &Context<Self>) -> Div {
        let can_act = self.hub.read(cx).state().can_act();
        let id = agent.id;
        // Waiting on the user, or running.
        use chasm_protocol::SessionStatus;
        let dot = match agent.status {
            _ if agent.open_request.is_some() => Some(style::wait()),
            SessionStatus::Blocked {} => Some(style::wait()),
            SessionStatus::Working {} | SessionStatus::Ended { starting: true, .. } => {
                match self.hub.read(cx).as_of().lost() {
                    true => Some(style::muted()),
                    false => Some(style::run()),
                }
            }
            _ => None,
        };
        let lead = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(style::space::S7)
            .ty(style::ty::LABEL)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(style::strong())
            .child(crate::icons::beside_text(
                icon(Icon::Messages, style::icon::I14).text_color(style::muted()),
                style::ty::LABEL,
                cx,
            ))
            .children(at.and_then(|a| a.chat_label(&agent.title, style::ty::LABEL)))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(SharedString::from(agent.title.clone())),
            )
            .children(dot.map(|color| {
                sidebar::status_dot(color, false)
                    .debug_selector(move || format!("side-chat-dot-{id}"))
            }));
        let delete = pane_button(
            format!("delete-side-chat-{id}").into(),
            Icon::Trash,
            "Delete side chat",
            None,
            can_act,
        )
        .debug_selector(move || format!("delete-side-chat-{id}"))
        .when(can_act, |b| {
            b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.delete_side_chat(id, cx);
            }))
        });
        div()
            .flex_none()
            .h(style::height::H32)
            .pl(style::space::S12)
            .pr(style::space::S6)
            .flex()
            .items_center()
            .gap(style::space::S8)
            .overflow_hidden()
            .border_b_1()
            .border_color(style::border())
            .bg(if at.is_some_and(|a| a.multi && a.selected) {
                style::panel2()
            } else {
                style::panel()
            })
            .whitespace_nowrap()
            .debug_selector(move || format!("side-chat-header-{id}"))
            .child(lead)
            .children(self.hub.read(cx).shows_offline().then(read_only))
            .child(delete)
            .child(self.controls(at, None, false, cx))
    }

    /// The button that lists `parent`'s side chats whose panes were
    /// closed, to show one again: "Side chats (n)", while there are any.
    fn side_chats_button(&self, parent: chasm_model::SessionId, cx: &Context<Self>) -> Option<Div> {
        let n = self.closed_side_chats(parent, cx).len();
        if n == 0 {
            return None;
        }
        let button = div()
            .id(SharedString::from(format!("side-chats-{parent}")))
            .debug_selector(move || format!("side-chats-{parent}"))
            .flex_none()
            .h(style::height::H20)
            .px(style::space::S8)
            .flex()
            .items_center()
            .gap(style::space::S6)
            .border_1()
            .border_color(style::edge())
            .rounded(style::radius::R10)
            .ty(style::ty::CAPTION)
            .text_color(style::soft())
            .cursor_pointer()
            .hover(|s| s.bg(style::hover()).text_color(style::text()))
            .tooltip_beside(|_, cx| {
                crate::tooltip::command("Show a closed side chat again", Cmd::ReopenSideChat, cx)
            })
            .child(icon(Icon::Messages, style::icon::I12).text_color(style::muted()))
            .child(format!("Side chats ({n})"))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let target = MenuTarget::SideChats(parent);
                this.sidebar_event(SidebarEvent::OpenMenu(target, event.position()), cx);
            }));
        Some(div().flex_none().child(button))
    }

    /// A pane's buttons: split, zoom and close it. A shell outside every
    /// worktree only closes.
    fn controls(
        &self,
        at: Option<&At>,
        terminal: Option<TerminalId>,
        terse: bool,
        cx: &Context<Self>,
    ) -> Div {
        let can_act = self.lists_current(cx);
        let controls = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S2);
        let Some(at) = at else {
            let Some(id) = terminal else {
                return controls;
            };
            let closing = self.closing.values().any(|t| *t == id);
            let enabled = can_act && !closing;
            return controls.child(
                pane_button(
                    "close-pane".into(),
                    Icon::X,
                    "Close this terminal",
                    Cmd::ClosePane,
                    enabled,
                )
                .when(enabled, |b| {
                    b.on_click(
                        cx.listener(move |this, _: &ClickEvent, _, cx| this.close_shell(id, cx)),
                    )
                }),
            );
        };
        let key = at.pane;
        let leaves = at.tab.window.root.leaves().len();
        let hidden = if at.tab.window.zoomed && at.selected {
            leaves - 1
        } else {
            0
        };
        let button = |what: &str, glyph: Icon, tip: &'static str, cmd: Cmd| {
            pane_button(format!("{what}-{key}").into(), glyph, tip, cmd, can_act)
        };
        let (worktree, window, pane, zoomed) = (
            at.tab.worktree.clone(),
            at.tab.window.id,
            at.pane,
            at.tab.window.zoomed,
        );
        let split_in = worktree.clone();
        let split = move |axis: Axis| {
            let worktree = split_in.clone();
            move |this: &mut Shell, _: &ClickEvent, _: &mut Window, cx: &mut Context<Shell>| {
                this.split_pane(&worktree, window, pane, axis, cx)
            }
        };
        let target = move || workspace::target(&worktree);
        let zoom_target = target.clone();
        let zoom =
            move |this: &mut Shell, _: &ClickEvent, _: &mut Window, cx: &mut Context<Shell>| {
                if this.hub.read(cx).state().can_act() {
                    this.layout(
                        LayoutAction::SetZoom {
                            target: zoom_target(),
                            window,
                            zoomed: !zoomed,
                        },
                        cx,
                    );
                }
            };
        // An agent's only pane closes with its tab; a side chat's closes
        // on its own, as its parent's pane may be gone.
        let side_chat = match at.tab.window.root.binding(at.pane) {
            Some(Binding::Agent { session }) => self.side_chat_row(*session).is_some(),
            _ => false,
        };
        let closes = terminal.is_some() || leaves > 1 || side_chat;
        controls
            .when(hidden > 0, |h| {
                h.child(
                    div()
                        .id(SharedString::from(format!("zoomed-{key}")))
                        .flex_none()
                        .h(style::height::H20)
                        .mr(style::space::S6)
                        .px(style::space::S8)
                        .flex()
                        .items_center()
                        .gap(style::space::S6)
                        .border_1()
                        .border_color(style::edge())
                        .rounded(style::radius::R10)
                        .ty(style::ty::CAPTION)
                        .text_color(style::soft())
                        .cursor_pointer()
                        .hover(|s| s.bg(style::hover()).text_color(style::text()))
                        .tooltip_beside(|_, cx| {
                            crate::tooltip::command("Show every pane again", Cmd::ToggleZoom, cx)
                        })
                        .child("Zoomed")
                        .child(
                            div()
                                .text_color(style::faint())
                                .child(format!("{hidden} hidden")),
                        )
                        .on_click(cx.listener(zoom.clone())),
                )
            })
            .when(!terse, |h| {
                h.child(
                    button(
                        "split-right",
                        Icon::SplitRight,
                        "Open a terminal to the right",
                        Cmd::Split {
                            agent: false,
                            axis: Axis::LeftRight,
                        },
                    )
                    .when(can_act, |b| b.on_click(cx.listener(split(Axis::LeftRight)))),
                )
                .child(
                    button(
                        "split-down",
                        Icon::SplitDown,
                        "Open a terminal below",
                        Cmd::Split {
                            agent: false,
                            axis: Axis::TopBottom,
                        },
                    )
                    .when(can_act, |b| b.on_click(cx.listener(split(Axis::TopBottom)))),
                )
            })
            .when(leaves > 1, |h| {
                let (glyph, tip) = if zoomed {
                    (Icon::Unzoom, "Show every pane again")
                } else {
                    (Icon::Zoom, "Zoom this pane")
                };
                h.child(
                    button("zoom", glyph, tip, Cmd::ToggleZoom)
                        .when(can_act, |b| b.on_click(cx.listener(zoom))),
                )
            })
            .when(closes, |h| {
                let tip = if terminal.is_some() {
                    "Close this terminal"
                } else {
                    "Close this pane"
                };
                let worktree = at.tab.worktree.clone();
                h.child(
                    button("close", Icon::X, tip, Cmd::ClosePane).when(can_act, |b| {
                        b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if this.hub.read(cx).state().can_act() {
                                this.closing_panes(&worktree, window, &[pane], cx);
                                this.layout(
                                    LayoutAction::ClosePane {
                                        target: target(),
                                        window,
                                        pane,
                                    },
                                    cx,
                                );
                            }
                        }))
                    }),
                )
            })
    }
}

/// What a terminal says once its run ended, as a line after its output:
/// the reason, and how to go on.
fn ended_line(reason: &str, next: &str) -> Div {
    let text = if next.is_empty() {
        format!("— {reason} —")
    } else {
        format!("— {reason} {next} —")
    };
    div()
        .flex_none()
        .ty(style::ty::CODE)
        .text_color(style::wait())
        .child(text)
}

/// A pane header's icon button, dimmed and inert while `enabled` is
/// false, naming what it does on hover with the key of `cmd`, the command
/// that does the same, if there is one.
pub(super) fn pane_button(
    id: SharedString,
    glyph: Icon,
    label: impl Into<SharedString>,
    cmd: impl Into<Option<Cmd>>,
    enabled: bool,
) -> Stateful<Div> {
    let cmd = cmd.into();
    let label: SharedString = label.into();
    // An icon is painted in its own colour, so it follows the button's
    // hover through the group.
    let glyph = icon(glyph, style::icon::I14).text_color(if enabled {
        style::muted()
    } else {
        style::faint()
    });
    div()
        .id(id.clone())
        .group(id.clone())
        .flex_none()
        .size(style::height::H24)
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R5)
        .when(enabled, |b| {
            b.cursor_pointer().hover(|s| s.bg(style::hover()))
        })
        .tooltip_beside(move |_, cx| match cmd {
            Some(cmd) => crate::tooltip::command(label.clone(), cmd, cx),
            None => crate::tooltip::text(label.clone(), cx),
        })
        .child(glyph.when(enabled, |g| {
            g.group_hover(id, |s| s.text_color(style::text()))
        }))
}

/// A leaf's place in the tab on screen.
pub(super) struct At<'a> {
    pub tab: &'a Tab,
    pub pane: PaneId,
    selected: bool,
    /// More than one leaf is on screen.
    pub(super) multi: bool,
}

impl At<'_> {
    fn name(&self) -> Option<&str> {
        self.tab.window.root.pane_name(self.pane)
    }

    fn chat_label(&self, title: &str, base: style::ty::Type) -> Option<impl IntoElement + use<>> {
        let name = self.name().filter(|n| *n != title)?;
        Some(
            div()
                .min_w_0()
                .max_w(relative(0.4))
                .overflow_hidden()
                .text_ellipsis()
                .text_color(style::muted())
                .child(name.to_owned())
                .beside(style::ty::CODE, base),
        )
    }
}

impl Preview {
    pub(super) fn released(&self) -> bool {
        self.released
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::{HostId, HostRegistry, ServerId, ServerRecord};
    use crate::shell::Shell;

    #[gpui::test]
    fn remote_terminal_mount_never_falls_back_to_local_socket(cx: &mut gpui::TestAppContext) {
        let reg = cx.update(HostRegistry::init_offline);
        let sid = ServerId::parse("srv-build").unwrap();
        let mut rec = ServerRecord::new(sid.clone(), "build", "build.local", "store-b", "stable");
        rec.explicitly_disconnected = true;
        reg.update(cx, |r, cx| {
            r.attach_remote_offline(rec, cx).unwrap();
        });
        let handle = reg.read_with(cx, |r, _| r.get(&HostId::Remote(sid.clone())).unwrap());
        let tmp = tempfile::tempdir().unwrap();
        let paths = chasm_core::channel::ChannelPaths::new(
            chasm_core::channel::Channel::parse("test-no-fallback").unwrap(),
            tmp.path(),
            u32::MAX,
        );
        let (shell, mut cx) =
            cx.add_window_view(|window, cx| Shell::new_for_host(handle, paths, true, window, cx));
        let cx = &mut cx;
        let tid: TerminalId = format!("{:026}", 7).parse().unwrap();
        shell.update_in(cx, |s, window, cx| {
            s.mount(tid, RunSeq(1), false, None, window, cx);
            assert!(
                !s.terminals.contains_key(&tid),
                "disconnected remote terminal must never mount locally"
            );
        });
    }
}
