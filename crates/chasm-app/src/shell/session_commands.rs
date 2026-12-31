//! The commands that act on the shown session, its chat or the selected
//! project as their menus and buttons do: why each can't run now, and
//! running it. A command that opens a menu opens it where the palette
//! was, so the keys go on from there.

use chasm_model::SessionId;
use gpui::{App, Context, Point, Window, px};

use super::chosen::ActsOn;
use super::{OpenMenu, PendingSheet, Shell};
use crate::actions::focus::FocusOp;
use crate::chat::{ApprovalReply, ChatView, ComposerMenu, ReplyKeys};
use crate::prefix::Cmd;
use crate::sidebar::menu::{self, MenuCtx, MenuTarget, OpenIn};
use crate::sidebar::model::AgentRow;
use crate::workspace::Selection;
use chasm_protocol::ProjectKind;

impl Shell {
    /// The shown session's row, or why there is none to act on.
    pub(super) fn shown_agent(&self) -> Result<&AgentRow, &'static str> {
        (self.chat_in_view())
            .and_then(|id| self.model.agent(id))
            .ok_or("No session is shown.")
    }

    /// The shown session's row, while it isn't archived.
    fn live_agent(&self) -> Result<&AgentRow, &'static str> {
        self.shown_agent().and_then(|r| {
            (!r.archived())
                .then_some(r)
                .ok_or("The session is archived.")
        })
    }

    pub(super) fn menu_ctx(&self, session: SessionId, cx: &App) -> MenuCtx {
        let can_act = self.hub.read(cx).state().can_act();
        self.actions_shown.sidebar.menu_ctx(session, can_act)
    }

    /// The shown session's chat, or why there is none.
    fn shown_chat(&self, cx: &App) -> Result<&gpui::Entity<ChatView>, &'static str> {
        let row = self.shown_agent()?;
        (self.selected_chat())
            .filter(|c| c.read(cx).session() == row.id)
            .ok_or("The session's chat isn't shown.")
    }

    /// The chat whose approval the keys answer, or why there is none: the
    /// selected agent's, or while a terminal is selected that of the only
    /// agent in view that waits for one. Never one out of view.
    fn approval_chat(&self, cx: &App) -> Result<&gpui::Entity<ChatView>, &'static str> {
        if self.panes_covered() {
            return Err("The agent isn't in view.");
        }
        if !matches!(self.selected(), Some(Selection::Terminal(_))) {
            return self.shown_chat(cx);
        }
        let visible = self.visible_chats();
        let mut waiting = (self.mounted_chats())
            .filter(|c| visible.contains(&c.entity_id()) && c.read(cx).approval_waits(cx));
        match (waiting.next(), waiting.next()) {
            (Some(chat), None) => Ok(chat),
            (None, _) => Err("No agent in view is waiting for approval."),
            (Some(_), Some(_)) => {
                Err("Several agents in view are waiting for approval. Select one first.")
            }
        }
    }

    /// The chat whose last command is copied, or why there is none: the
    /// selected agent's, or while a terminal is selected that of the only
    /// agent in view.
    pub(super) fn command_chat(&self, cx: &App) -> Result<&gpui::Entity<ChatView>, &'static str> {
        if !matches!(self.selected(), Some(Selection::Terminal(_))) {
            return self.shown_chat(cx);
        }
        let visible = self.visible_chats();
        let mut chats = (self.mounted_chats()).filter(|c| visible.contains(&c.entity_id()));
        match (chats.next(), chats.next()) {
            (Some(chat), None) => Ok(chat),
            (None, _) => Err("No agent is in view."),
            (Some(_), Some(_)) => Err("Several agents are in view. Select one first."),
        }
    }

    /// Tells each chat whether it is on screen, and the one whose approval
    /// the keys answer which keys those are.
    pub(super) fn sync_reply_keys(&self, cx: &mut Context<Self>) {
        let visible = self.visible_chats();
        let target = (self.approval_chat(cx).ok())
            .filter(|c| c.read(cx).approval_waits(cx))
            .map(gpui::Entity::entity_id);
        let keys = target.map(|_| {
            let terminal = matches!(self.selected(), Some(Selection::Terminal(_)));
            let keymap = self.keymap.for_hints(terminal);
            let key = |cmd| keymap.shortcut(cmd).map(Into::into);
            ReplyKeys {
                allow: key(Cmd::ApproveRequest),
                deny: key(Cmd::DenyRequest),
            }
        });
        let chats: Vec<_> = self.mounted_chats().cloned().collect();
        for chat in chats {
            let id = chat.entity_id();
            let keys = keys.clone().filter(|_| target == Some(id));
            chat.update(cx, |chat, cx| {
                chat.set_reply_keys(visible.contains(&id), keys, cx)
            });
        }
    }

    /// Why a session or project command can't run now; `None` for the
    /// other commands too.
    pub(super) fn session_blocked(&self, cmd: Cmd, cx: &App) -> Option<String> {
        let why = |r: Result<(), &str>| r.err().map(str::to_owned);
        match cmd {
            Cmd::ArchiveSession => {
                let rows = match self.acted_agents(cx) {
                    Ok(rows) => rows,
                    Err(e) => return why(Err(e)),
                };
                let archival = menu::Archival::of(&rows, |id| self.menu_ctx(id, cx));
                match (&rows[..], archival.why) {
                    ([row], _) if row.archived() => why(Err("The session is archived already.")),
                    (_, Some(w)) if archival.sessions.is_empty() => Some(match rows.len() {
                        1 => format!("The session can't be archived: {w}."),
                        _ => format!("None of the sessions chosen can be archived: {w}."),
                    }),
                    _ => None,
                }
            }
            Cmd::RestoreSession => (self.model.archived.is_empty()
                && self.archives_elsewhere(cx).is_empty())
            .then(|| "No session is archived.".to_owned()),
            Cmd::SnoozeSession => match self.acted_agents(cx) {
                Ok(rows) if rows.iter().any(|r| r.archived()) => {
                    why(Err("The session is archived."))
                }
                rows => why(rows.map(drop)),
            },
            Cmd::WakeSession => match self.live_agent() {
                Ok(row) if !row.snoozed() => why(Err("The session isn't snoozed.")),
                Ok(row) => self.unavailable(row, cx),
                Err(e) => why(Err(e)),
            },
            Cmd::ToggleRead => match self.acted_agents(cx).as_deref() {
                Ok([row]) if row.archived() => why(Err("The session is archived.")),
                Ok([row]) if menu::read_op(row).is_none() => {
                    why(Err("The session has no finished turn to mark."))
                }
                Ok([row]) => self.unavailable(row, cx),
                Ok(rows) => (menu::unread_of(rows, |id| self.menu_ctx(id, cx)).is_empty())
                    .then(|| "None of the sessions chosen is unread.".to_owned()),
                Err(e) => why(Err(e)),
            },
            Cmd::StopAgent => match self.live_agent() {
                Ok(row) if !crate::sidebar::has_process(row) => {
                    why(Err("The session's agent isn't running."))
                }
                Ok(row) => {
                    let process = self.agent_process(row, cx);
                    menu::stop_why(row, self.menu_ctx(row.id, cx), &process)
                        .map(|w| format!("The agent can't be stopped now: {w}."))
                }
                Err(e) => why(Err(e)),
            },
            Cmd::HandOver => match self.live_agent() {
                Ok(_) if self.handing_over.is_some() => why(Err("A hand-over is on its way.")),
                Ok(row) => self.unavailable(row, cx),
                Err(e) => why(Err(e)),
            },
            Cmd::MoveToWorktree => match self.live_agent() {
                Ok(row) if row.role.is_side_chat() => why(Err("A side chat moves with its chat.")),
                Ok(row) => self.unavailable(row, cx).or_else(|| {
                    let blocked = self.move_blocked(row)?;
                    Some(format!("The session can't move now: {blocked}."))
                }),
                Err(e) => why(Err(e)),
            },
            Cmd::StopTurn => match self.shown_chat(cx) {
                Ok(chat) => chat.read(cx).stop_blocked(cx).map(str::to_owned),
                Err(e) => why(Err(e)),
            },
            Cmd::ApproveRequest | Cmd::DenyRequest => match self.approval_chat(cx) {
                Ok(chat) => (chat.read(cx).reply_blocked(reply_of(cmd), cx)).map(str::to_owned),
                Err(e) => why(Err(e)),
            },
            Cmd::CopyLastCommand | Cmd::StepMessage { .. } | Cmd::ToggleSteps => {
                why(self.command_chat(cx).map(drop))
            }
            Cmd::ForkSession => match self.shown_chat(cx) {
                Ok(_) if self.forking.is_some() => why(Err("A fork is on its way.")),
                Ok(chat) => why(chat.read(cx).fork_point(cx).map(drop)),
                Err(e) => why(Err(e)),
            },
            Cmd::EditLastPrompt => match self.shown_chat(cx) {
                Ok(chat) => chat.read(cx).rewind_blocked(cx).map(str::to_owned),
                Err(e) => why(Err(e)),
            },
            Cmd::EditQueuedPrompt => match self.shown_chat(cx) {
                Ok(chat) => chat.read(cx).edit_queued_blocked(cx).map(str::to_owned),
                Err(e) => why(Err(e)),
            },
            Cmd::ChooseModel | Cmd::ChooseMode | Cmd::ChooseEffort | Cmd::ChooseAgent => match self
                .shown_chat(cx)
            {
                Ok(chat) => (chat.read(cx).menu_blocked(composer_menu(cmd), cx)).map(str::to_owned),
                Err(e) => why(Err(e)),
            },
            Cmd::FocusComposer => why(self.shown_chat(cx).map(drop)),
            Cmd::AttachFiles => match self.shown_chat(cx) {
                Ok(chat) => chat.read(cx).attach_blocked(cx).map(str::to_owned),
                Err(e) => why(Err(e)),
            },
            Cmd::RevealInFileManager => (self.selected_worktree().is_none())
                .then(|| "No worktree is selected to reveal.".to_owned()),
            Cmd::RecentlyRemoved => match self.selected_project().map(|p| p.kind) {
                None => why(Err("No project is selected.")),
                Some(ProjectKind::Git) => None,
                Some(_) => why(Err("A folder project has no worktrees.")),
            },
            Cmd::CloseProject => match self.selected_project() {
                None => why(Err("No project is selected.")),
                Some(_) => None,
            },
            _ => None,
        }
    }

    /// Why nothing can be done to `row` now, as its menu says, in a
    /// sentence.
    fn unavailable(&self, row: &AgentRow, cx: &App) -> Option<String> {
        (self.menu_ctx(row.id, cx).unavailable())
            .map(|w| format!("The session can't change now: {w}."))
    }

    /// Runs a session or project command, once [`Self::blocked`] let it.
    pub(super) fn run_session_cmd(
        &mut self,
        cmd: Cmd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.shown_agent().map(|r| r.id);
        let chat = self.shown_chat(cx).ok().cloned();
        // The palette that ran it is gone: the chat takes input again now
        // rather than at the next frame, so it can act.
        if let Some(chat) = &chat {
            let mode = crate::chat::Mode::of(true, self.overlays_panes());
            chat.update(cx, |chat, cx| chat.set_mode(mode, cx));
        }
        let act = |this: &mut Self, op: FocusOp, cx: &mut Context<Self>| {
            if let Ok(session) = session {
                this.focus_act(session, op, cx);
            }
        };
        match cmd {
            Cmd::ArchiveSession | Cmd::ToggleRead
                if let Some((sessions, op)) = self.on_chosen(cmd, cx) =>
            {
                self.focus_act_all(sessions, op, cx)
            }
            Cmd::ArchiveSession => act(self, FocusOp::Archive, cx),
            Cmd::WakeSession => act(self, FocusOp::Wake, cx),
            Cmd::ToggleRead => {
                if let Some(op) = self.shown_agent().ok().and_then(menu::read_op) {
                    act(self, op, cx);
                }
            }
            Cmd::StopAgent => {
                if let Ok(row) = self.shown_agent() {
                    let run = self.agent_process(row, cx).run;
                    act(self, FocusOp::StopAgent(run), cx);
                }
            }
            Cmd::RestoreSession => self.open_menu_here(MenuTarget::Archived, window, cx),
            Cmd::SnoozeSession => {
                let rows = self.acted_agents(cx).unwrap_or_default();
                let target = match rows[..] {
                    [] => return,
                    [row] => MenuTarget::Session(row.id),
                    _ => MenuTarget::Sessions(rows.iter().map(|r| r.id).collect()),
                };
                self.open_menu_here(target, window, cx);
            }
            Cmd::HandOver => {
                if let Ok(session) = session {
                    self.open_menu_here(MenuTarget::Harness(session), window, cx);
                }
            }
            Cmd::MoveToWorktree => match session {
                Ok(session) if self.move_waits(session) => self.cancel_move(session, cx),
                Ok(session) => self.open_move(session, window, cx),
                Err(_) => {}
            },
            Cmd::StopTurn => {
                if let Some(chat) = chat {
                    chat.update(cx, |chat, cx| chat.stop_turn(cx));
                }
            }
            Cmd::ApproveRequest | Cmd::DenyRequest => {
                if let Ok(chat) = self.approval_chat(cx).cloned()
                    && let Err(why) = chat.update(cx, |chat, cx| chat.reply(reply_of(cmd), cx))
                {
                    self.hint(why, cx);
                }
            }
            Cmd::CopyLastCommand => {
                if let Ok(chat) = self.command_chat(cx).cloned() {
                    chat.update(cx, |chat, cx| chat.copy_last_command(cx));
                }
            }
            Cmd::StepMessage { forward } => {
                if let Ok(chat) = self.command_chat(cx).cloned() {
                    chat.update(cx, |chat, cx| chat.step_message(forward, cx));
                }
            }
            Cmd::ToggleSteps => {
                if let Ok(chat) = self.command_chat(cx).cloned() {
                    chat.update(cx, |chat, cx| chat.toggle_steps(cx));
                }
            }
            Cmd::ForkSession => {
                if let (Ok(session), Some(chat)) = (session, chat)
                    && let Ok(at) = chat.read(cx).fork_point(cx)
                {
                    self.fork(session, at, &chat, cx);
                }
            }
            Cmd::EditLastPrompt => {
                if let Some(chat) = chat {
                    chat.update(cx, |chat, cx| chat.open_rewind(None, window, cx));
                }
            }
            Cmd::EditQueuedPrompt => {
                if let Some(chat) = chat {
                    chat.update(cx, |chat, cx| chat.edit_latest_queued(window, cx));
                }
            }
            Cmd::ChooseModel | Cmd::ChooseMode | Cmd::ChooseEffort | Cmd::ChooseAgent => {
                if let Some(chat) = chat {
                    chat.update(cx, |chat, cx| {
                        chat.open_menu(composer_menu(cmd), window, cx)
                    });
                }
            }
            Cmd::FocusComposer => {
                if let Some(chat) = chat {
                    chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
                }
            }
            Cmd::AttachFiles => {
                if let Some(chat) = chat {
                    chat.update(cx, |chat, cx| chat.attach_files(window, cx));
                }
            }
            Cmd::ShowHistory => self.open_history(window, cx),
            Cmd::RevealInFileManager => {
                if let Some(worktree) = self.selected_worktree() {
                    self.open_worktree(&worktree, OpenIn::FileManager, cx);
                }
            }
            Cmd::RecentlyRemoved => {
                if let Some(project) = self.selected_project().map(|p| p.id.clone()) {
                    self.pending_sheet = Some(PendingSheet::RecentlyRemoved(project));
                    cx.notify();
                }
            }
            Cmd::CloseProject => {
                if let Some(project) = self.selected_project().map(|p| p.id.clone()) {
                    self.close_or_remove(project, cx);
                }
            }
            _ => {}
        }
    }

    /// What `cmd`, archive or mark read, does to which of the sessions
    /// chosen; `None` with none chosen.
    fn on_chosen(&self, cmd: Cmd, cx: &App) -> Option<(Vec<SessionId>, FocusOp)> {
        let ActsOn::Sessions(ids) = self.acts_on(cx) else {
            return None;
        };
        let rows = self.live_agents(&ids);
        let ctx = |id| self.menu_ctx(id, cx);
        Some(match (cmd, &rows[..]) {
            (Cmd::ArchiveSession, _) => (menu::Archival::of(&rows, ctx).sessions, FocusOp::Archive),
            // One by itself is marked unread again too, as its menu does.
            (_, [row]) => (vec![row.id], menu::read_op(row)?),
            _ => (menu::unread_of(&rows, ctx), FocusOp::MarkRead),
        })
    }

    /// Opens the menu of `target` where the palette shows, near the top
    /// of the window's middle, or closes it if it is open.
    fn open_menu_here(&mut self, target: MenuTarget, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.as_ref().is_some_and(|m| m.target == target) {
            self.menu = None;
            cx.notify();
            return;
        }
        if let MenuTarget::Session(id) = target {
            self.ask_move_options(id, cx);
        }
        let size = window.viewport_size();
        let half = match target {
            MenuTarget::Archived => chasm_ui::menu::SEARCH_WIDTH / 2.,
            _ => 130.,
        };
        self.menus_opened += 1;
        self.menu = Some(OpenMenu {
            target,
            at: Point::new(size.width / 2. - px(half), size.height * 0.13),
            opened: crate::sidebar::local_now(),
            key: self.menus_opened,
            picks: None,
            start: None,
            search: Default::default(),
            time: Default::default(),
        });
        cx.notify();
    }

    /// An Esc that reached the window's root untaken while the keys are
    /// the shell's own, as after launch or a click on the sidebar, or the
    /// shown chat's pane holds them: the chat shown counts it toward its
    /// Esc Esc as one inside it. Focus in a pane, a chat's, a terminal's
    /// or an editor's, keeps its Esc there, and an overlay, the prefix or
    /// a menu keeps it too.
    pub(super) fn unclaimed_esc(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "escape" || self.holds_focus() {
            return;
        }
        if self.unchoose(cx) {
            return;
        }
        let Some(chat) = self.selected_chat().cloned() else {
            return;
        };
        if !self.visible_chats().contains(&chat.entity_id()) {
            return;
        }
        let parked = self.selected_slot().map(|slot| &slot.focus);
        let shells = match window.focused(cx) {
            None => true,
            Some(focused) => focused == self.focus || parked == Some(&focused),
        };
        if shells {
            chat.update(cx, |chat, cx| chat.rewind_key(event, window, cx));
        }
    }
}

fn reply_of(cmd: Cmd) -> ApprovalReply {
    match cmd {
        Cmd::ApproveRequest => ApprovalReply::Allow,
        _ => ApprovalReply::Deny,
    }
}

fn composer_menu(cmd: Cmd) -> ComposerMenu {
    match cmd {
        Cmd::ChooseMode => ComposerMenu::Mode,
        Cmd::ChooseEffort => ComposerMenu::Effort,
        Cmd::ChooseAgent => ComposerMenu::Agent,
        _ => ComposerMenu::Model,
    }
}

#[cfg(test)]
mod tests {
    use chasm_model::{Item, ItemBody, ItemStatus, ScopeId};
    use chasm_protocol::{ItemRev, ServerMsg, SessionStatus, SubId, TimelinePos, TimelineRow};
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::super::side_chat::tests::{PARENT, shown};
    use super::super::tests::id;
    use super::*;
    use crate::sync::SyncHub;

    fn row(pos: u64, body: ItemBody) -> TimelineRow {
        TimelineRow {
            pos: TimelinePos(pos),
            rev: ItemRev { epoch: 1, n: 1 },
            item: Item {
                id: chasm_model::ItemId::user(&format!("i{pos}")),
                scope: ScopeId::Main {},
                parent: None,
                turn: None,
                status: ItemStatus::Complete,
                at_ms: 0,
                body,
            },
            text_total: None,
        }
    }

    /// The shown chat, its session's transcript a prompt Chasm sent and
    /// its reply.
    fn shown_chat(cx: &mut TestAppContext) -> (Entity<Shell>, Entity<ChatView>, VisualTestContext) {
        let (shell, mut window_cx) = shown(cx, SessionStatus::Idle {}, false, 1);
        let cx = &mut window_cx;
        let chat = shell.read_with(cx, |shell, _| shell.slots[&id(1)].chat.clone().unwrap());
        let rows = vec![
            row(
                0,
                ItemBody::UserMessage {
                    text: "first".into(),
                    action: Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()),
                    attachments: Vec::new(),
                    source: None,
                    steers: None,
                },
            ),
            row(
                1,
                ItemBody::AssistantText {
                    text: "One.".into(),
                    resume_at: None,
                },
            ),
        ];
        let hub = cx.update(|_, cx| SyncHub::global(cx));
        let topic = crate::chat::timeline(id(PARENT), ScopeId::Main {});
        let handle = hub.read_with(cx, |hub, _| hub.handle(&topic).unwrap());
        let sub = SubId(400);
        let events = vec![
            chasm_client::Event::Resubscribed { handle, sub },
            chasm_client::Event::Topic {
                handle,
                msg: ServerMsg::Snapshot {
                    sub,
                    seq: 0,
                    body: chasm_protocol::TopicSnapshot::Timeline {
                        rows,
                        len: 2,
                        older: None,
                    },
                },
            },
        ];
        hub.update(cx, |hub, cx| hub.apply_events(events, cx));
        cx.run_until_parked_with_frame();
        (shell, chat, window_cx)
    }

    fn rewinding(chat: &Entity<ChatView>, cx: &mut VisualTestContext) -> bool {
        chat.read_with(cx, |chat, _| chat.rewinding())
    }

    /// The armed prefix keeps its Esc, which disarms it and begins no
    /// pair.
    #[gpui::test]
    fn the_armed_prefix_keeps_its_esc(cx: &mut TestAppContext) {
        let (shell, chat, mut cx) = shown_chat(cx);
        let cx = &mut cx;
        let own = shell.read_with(cx, |shell, _| shell.focus.clone());
        cx.update(|window, cx| window.focus(&own, cx));
        shell.update_in(cx, |shell, window, cx| shell.arm_prefix(window, cx));
        cx.run_until_parked_with_frame();
        cx.simulate_keystrokes("escape");
        assert!(!shell.read_with(cx, |shell, _| shell.prefix.is_armed()));
        // Until it is let go, a key the prefix took is its own.
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("escape").unwrap(),
        });
        cx.simulate_keystrokes("escape");
        assert!(!rewinding(&chat, cx), "the prefix's Esc began no pair");
        cx.simulate_keystrokes("escape");
        assert!(rewinding(&chat, cx));
    }
}
