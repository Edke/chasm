//! What the user asks of chasmd, and what is on its way.
//!
//! [`Actions`] is an app global. It outlives the views that start actions,
//! so a draft save, a send or an approval still settles after its session
//! is switched away from. It holds each session's [`DraftMachine`], the
//! [`Prompts`] sent but not yet in the transcript, and the actions in
//! flight with what they are about, so views can disable what is already
//! being done. Results come from the hub's [`Acked`] events. It also
//! holds the sidebar's [`FocusActions`]: snoozes and archives, which wait
//! for a session's draft to be saved, and their undo.

pub mod commit;
pub mod draft;
mod editing;
pub mod focus;
pub mod prompts;
pub mod worktree;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chasm_model::{
    ActionId, Attachment, Harness, MAX_ATTACHMENTS, OpenRequest, RequestId, SessionId, TaskId,
    TurnId,
};
use chasm_protocol::{
    ActResult, Action, Draft, PullRef, Rejection, SendMode, ThreadSeen, WorktreeRef,
};
use gpui::{App, AppContext as _, Context, Entity, Task, Window};

use crate::attachments;
use crate::attachments::importing::{self, Files, Imports, Waiting};
use crate::hosts::{HostId, HostRegistry};
use crate::remote_files::{self, Upload};
use crate::sync::{Acked, SyncHub};
use draft::{DraftMachine, Effect, Goes, Readiness, describe};
use editing::Edit;
use focus::{FocusActions, FocusOp, Undo};
use prompts::Prompts;

/// How long closing the window waits for drafts to be saved.
const CLOSE_WAIT: Duration = Duration::from_secs(3);

/// What an action in flight is about.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Busy {
    Request(SessionId, RequestId),
    Interrupt(SessionId),
    Stop(SessionId, TaskId),
    /// A Resend or Discard of an outbox row.
    Outbox(SessionId, String),
    /// A Resend, whose prompt shows until it is queued.
    Resend(SessionId, String),
    Seen(SessionId),
    /// An Edit, Send now, Remove or its undo of a queued prompt, by its
    /// `Send`.
    Queued(SessionId, ActionId),
    /// An undo of a rewind.
    Rewind(SessionId),
    /// Review comments sent as a prompt ([`Actions::send_text`]).
    Comments(SessionId),
    /// A note on a browser's page or a device's screen, sent as a prompt.
    Note(SessionId),
    /// Text selected in a terminal, sent as a prompt. Who sends it says why
    /// it was refused.
    Output(SessionId),
    /// An answer sent as a prompt, independent of the composer's draft.
    AsyncAnswer(SessionId, String),
    /// A Restore or Delete of a stashed draft, by the action that stashed
    /// it.
    Stashed(SessionId, ActionId),
    /// A change to the session's goal.
    Goal(SessionId),
    /// A side chat of the session asked for, on its way.
    SideChat(SessionId),
    /// A change to one of the session's watches.
    Watch(SessionId, chasm_protocol::WatchId),
}

impl Busy {
    fn session(&self) -> SessionId {
        match self {
            Self::Request(s, _)
            | Self::Note(s)
            | Self::Output(s)
            | Self::Interrupt(s)
            | Self::Stop(s, _)
            | Self::Outbox(s, _)
            | Self::Resend(s, _)
            | Self::Seen(s)
            | Self::Queued(s, _)
            | Self::Rewind(s)
            | Self::Comments(s)
            | Self::AsyncAnswer(s, _)
            | Self::Stashed(s, _)
            | Self::Goal(s)
            | Self::SideChat(s)
            | Self::Watch(s, _) => *s,
        }
    }
}

/// What a chat shows of one session's actions: a change to [`Actions`]
/// that leaves this as it was doesn't change the chat.
#[derive(Debug, PartialEq)]
pub struct ChatShown {
    draft: Written,
    /// The edit of a queued prompt the composer shows instead.
    edit: Option<(ActionId, Written)>,
    notice: Option<String>,
    /// In order, without marking the session seen, which no chat shows.
    pub busy: Vec<Busy>,
    pub prompts: Vec<prompts::Pending>,
}

impl ChatShown {
    /// Whether any derived UI state outside the raw draft/edit text changed
    /// (empty↔non-empty, slash command, queued edit dirty state, attachments,
    /// conflict, error, sending, notice, busy, prompts).
    pub fn ui_differs(&self, other: &Self) -> bool {
        self.draft.ui_differs(&other.draft)
            || self.edit.as_ref().map(|(id, _)| *id) != other.edit.as_ref().map(|(id, _)| *id)
            || match (&self.edit, &other.edit) {
                (Some((_, a)), Some((_, b))) => a.ui_differs(b),
                _ => false,
            }
            || self.notice != other.notice
            || self.busy != other.busy
            || self.prompts != other.prompts
    }
}

/// What a composer shows of a draft or an edit.
#[derive(Debug, Default, PartialEq)]
struct Written {
    /// Fingerprint of the raw text `(len, hash)`, so a draft change elsewhere
    /// (e.g. another pane or chasmd) is detected without cloning the string.
    text_sig: Option<(usize, u64)>,
    has_text: bool,
    /// Trimmed text starts with `/`, which can change send/command hints.
    starts_slash: bool,
    /// For a queued-prompt edit, whether its body differs from the original.
    edit_changed: bool,
    attachments: Vec<Attachment>,
    importing: bool,
    waiting: Vec<Waiting>,
    sending: bool,
    conflict: Option<Draft>,
    error: Option<String>,
}

impl Written {
    fn of(machine: Option<&DraftMachine>, imports: Option<&Imports>, edit_changed: bool) -> Self {
        use std::hash::{Hash as _, Hasher as _};
        let text_sig = machine.map(|d| {
            let text = d.text();
            let mut h = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut h);
            (text.len(), h.finish())
        });
        Self {
            text_sig,
            has_text: machine.is_some_and(|d| !d.text().trim().is_empty()),
            starts_slash: machine.is_some_and(|d| d.text().trim_start().starts_with('/')),
            edit_changed,
            attachments: machine
                .map(|d| d.attachments().to_vec())
                .unwrap_or_default(),
            importing: imports.is_some(),
            waiting: imports.map(Imports::waiting).unwrap_or_default(),
            sending: machine.is_some_and(DraftMachine::sending),
            conflict: machine.and_then(|d| d.conflict().cloned()),
            error: machine.and_then(|d| d.error().map(str::to_owned)),
        }
    }

    fn ui_differs(&self, other: &Self) -> bool {
        self.has_text != other.has_text
            || self.starts_slash != other.starts_slash
            || self.edit_changed != other.edit_changed
            || self.attachments != other.attachments
            || self.importing != other.importing
            || self.waiting != other.waiting
            || self.sending != other.sending
            || self.conflict != other.conflict
            || self.error != other.error
    }
}

pub struct Actions {
    host: HostId,
    hub: Entity<SyncHub>,
    drafts: HashMap<SessionId, DraftMachine>,
    /// The edits of queued prompts, by the `EditQueued` that began each.
    edits: HashMap<ActionId, Edit>,
    pub prompts: Prompts,
    busy: HashMap<ActionId, Busy>,
    /// Requests chasmd took an answer to, by session, until their
    /// sessions' `Live` closes them: answered, they are not answered
    /// again.
    answered: HashSet<(SessionId, RequestId)>,
    /// Requests whose latest reply chasmd refused.
    refused: HashSet<(SessionId, RequestId)>,
    /// Requests rejected as expired, mapping `(session, request)` to the
    /// explanation shown in place of interactive approval buttons.
    expired: HashMap<(SessionId, RequestId), String>,
    /// Why the session's last action failed, until its next one.
    notices: HashMap<SessionId, String>,
    /// The latest turn marked seen, being marked or refused.
    seen: HashMap<SessionId, TurnId>,
    /// Saves the next draft that is due.
    timer: Option<Task<()>>,
    /// The window is closing once drafts are saved.
    closing: bool,
    /// While the window closes, the `DiscardUntouched` sent, until its
    /// result is in (`Some(None)`).
    discarding: Option<Option<ActionId>>,
    /// Why closing was held for drafts chasmd may not have; closing again
    /// discards them.
    close_held: Option<String>,
    focus: FocusActions,
    /// Ends the undo offer when its time is up.
    undo_timer: Option<Task<()>>,
    /// By session, and the edit they are for if not the draft: the pastes
    /// and drops being read into the attachment store. None is empty.
    imports: HashMap<(SessionId, Option<ActionId>), Imports>,
    /// The files and folders dropped into a session's composer that became
    /// mentions, whether or not its draft still has them.
    dropped: HashMap<SessionId, Vec<PathBuf>>,
    /// By session, the request its user has had time to read, which a
    /// draft begun now answers.
    answerable: HashMap<SessionId, RequestId>,
    /// The sessions with a draft, or one on its way in, and the request
    /// each was begun to answer.
    begun: HashMap<SessionId, Option<RequestId>>,
    launches: HashMap<ActionId, worktree::Launch>,
    /// The blank sessions others were started from, until each is archived.
    retiring: HashMap<SessionId, worktree::Retiring>,
    /// By the `StopPrompt` sent, the session and the prompt it stops.
    stopping_prompts: HashMap<ActionId, (SessionId, ActionId)>,
    /// Prompts on their way whose turn chasmd interrupts as soon as it
    /// starts, by session.
    stopped_prompts: HashSet<(SessionId, ActionId)>,
    commits: commit::Commits,
}

/// The send of `text`, comments on changes, some of which are the review
/// `threads` of a pull request.
pub fn comments_action(
    session: SessionId,
    text: String,
    threads: Option<(PullRef, Vec<ThreadSeen>)>,
) -> Action {
    let mode = SendMode::Queue;
    match threads {
        Some(threads) => Action::SendReview {
            session,
            text,
            mode,
            threads,
        },
        None => Action::Send {
            session,
            text,
            attachments: Vec::new(),
            mode,
            consumes_draft_rev: None,
            from: None,
            no_report: false,
        },
    }
}

impl Actions {
    /// Creates an [`Actions`] queue bound to `host` and its owning `hub`.
    pub fn start(host: HostId, hub: Entity<SyncHub>, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            cx.subscribe(&hub, |this: &mut Self, _, acked: &Acked, cx| {
                this.acked(acked, cx)
            })
            .detach();
            // Reconnected: save what was typed meanwhile.
            cx.observe(&hub, |this, _, cx| this.poll(cx)).detach();
            Self {
                host,
                hub: hub.clone(),
                drafts: HashMap::new(),
                edits: HashMap::new(),
                prompts: Prompts::default(),
                busy: HashMap::new(),
                answered: HashSet::new(),
                refused: HashSet::new(),
                expired: HashMap::new(),
                notices: HashMap::new(),
                seen: HashMap::new(),
                timer: None,
                closing: false,
                discarding: None,
                close_held: None,
                focus: FocusActions::default(),
                undo_timer: None,
                imports: HashMap::new(),
                dropped: HashMap::new(),
                answerable: HashMap::new(),
                begun: HashMap::new(),
                launches: HashMap::new(),
                retiring: HashMap::new(),
                stopping_prompts: HashMap::new(),
                stopped_prompts: HashSet::new(),
                commits: Default::default(),
            }
        })
    }

    /// Compatibility initializer for tests that call `SyncHub::init_offline`
    /// followed by `Actions::init`. When [`HostRegistry`] is already present,
    /// its local entry already owns an [`Actions`] entity.
    #[cfg(any(test, feature = "test-support"))]
    pub fn init(cx: &mut App) {
        if HostRegistry::try_global(cx).is_none() {
            let _ = HostRegistry::init_offline(cx);
        }
    }

    /// The local daemon's actions. Host-bound views and callbacks must retain
    /// their captured [`crate::hosts::HostHandle`] instead of calling this.
    pub fn global(cx: &App) -> Entity<Self> {
        HostRegistry::global(cx).read(cx).local().actions().clone()
    }

    /// The local daemon's actions, where a registry is initialized.
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        let registry = HostRegistry::try_global(cx)?;
        Some(registry.read(cx).local().actions().clone())
    }

    pub fn host(&self) -> &HostId {
        &self.host
    }

    fn can_act(&self, cx: &App) -> bool {
        self.hub.read(cx).state().can_act()
    }

    fn connected(&self, cx: &App) -> bool {
        self.hub.read(cx).state().connected()
    }

    pub fn draft(&self, session: SessionId) -> Option<&DraftMachine> {
        self.drafts.get(&session)
    }

    /// The sessions whose draft is being sent.
    pub fn sending(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.drafts
            .iter()
            .filter(|(_, d)| d.sending())
            .map(|(s, _)| *s)
    }

    /// Every draft, and every edit of a queued prompt.
    fn machines(&self) -> impl Iterator<Item = &DraftMachine> {
        (self.drafts.values()).chain(self.edits.values().map(|e| &e.machine))
    }

    fn machines_mut(&mut self) -> impl Iterator<Item = &mut DraftMachine> {
        (self.drafts.values_mut()).chain(self.edits.values_mut().map(|e| &mut e.machine))
    }

    fn machine(&mut self, session: SessionId) -> &mut DraftMachine {
        self.drafts
            .entry(session)
            .or_insert_with(|| DraftMachine::new(session))
    }

    /// What a chat of `session` shows of the actions.
    pub fn chat_shown(&self, session: SessionId) -> ChatShown {
        let mut busy: Vec<Busy> = (self.busy.values())
            .filter(|b| b.session() == session && !matches!(b, Busy::Seen(_)))
            .cloned()
            .collect();
        busy.sort_unstable();
        ChatShown {
            draft: Written::of(
                self.drafts.get(&session),
                self.imports.get(&(session, None)),
                false,
            ),
            edit: self.editing(session).map(|id| {
                let imports = self.imports.get(&(session, Some(id)));
                let edit = self.edits.get(&id);
                let changed = edit.is_some_and(Edit::changed);
                (id, Written::of(edit.map(|e| &e.machine), imports, changed))
            }),
            notice: self.notice(session).map(str::to_owned),
            busy,
            prompts: self.prompts.all(session).cloned().collect(),
        }
    }

    pub fn notice(&self, session: SessionId) -> Option<&str> {
        self.notices.get(&session).map(String::as_str)
    }

    /// Shows `text` as the session's notice, in place of any other.
    pub fn set_notice(&mut self, session: SessionId, text: String, cx: &mut Context<Self>) {
        self.notices.insert(session, text);
        cx.notify();
    }

    /// Dismisses the session's notice, or retries its failed draft save.
    pub fn dismiss_notice(&mut self, session: SessionId, cx: &mut Context<Self>) {
        if self.notices.remove(&session).is_none()
            && !self.change_edit(session, DraftMachine::retry, cx)
            && let Some(m) = self.drafts.get_mut(&session)
        {
            m.retry(Instant::now());
            self.poll(cx);
        }
        cx.notify();
    }

    /// Whether an action about `what` is in flight.
    pub fn is_busy(&self, what: &Busy) -> bool {
        self.busy.values().any(|b| b == what)
    }

    /// Whether an action answering a request of the session is in flight,
    /// chasmd took one and the request is still open, or it expired.
    pub fn request_busy(&self, session: SessionId, request: &RequestId) -> bool {
        self.is_busy(&Busy::Request(session, request.clone()))
            || self.answered.contains(&(session, request.clone()))
            || self.expired.contains_key(&(session, request.clone()))
    }

    /// Whether chasmd refused the latest reply to `request`.
    pub fn reply_refused(&self, session: SessionId, request: &RequestId) -> bool {
        self.refused.contains(&(session, request.clone()))
    }

    /// Keeps `text` and `attachments` that were typed for something other
    /// than a prompt and not sent: as the session's draft if `compose` and
    /// it has none, else as a stashed draft.
    pub fn give_back(
        &mut self,
        session: SessionId,
        text: String,
        attachments: Vec<Attachment>,
        compose: bool,
        cx: &mut Context<Self>,
    ) {
        if text.trim().is_empty() && attachments.is_empty() {
            return;
        }
        let blank = self.draft(session).is_none_or(DraftMachine::is_blank);
        if compose && blank && !self.importing(session) {
            self.begin_draft(session, None);
            self.edited(session, &text, cx);
            self.set_attachments(session, attachments, cx);
            self.flush(session, cx);
            return;
        }
        let action = Action::StashDraft {
            session,
            text,
            attachments,
            consumes_draft_rev: None,
        };
        self.hub.update(cx, |hub, _| hub.act(action));
        cx.notify();
    }

    /// Forgets the answers taken to requests of `session` not in `open`.
    pub fn closed_requests(&mut self, session: SessionId, open: &[OpenRequest]) {
        self.answered
            .retain(|(s, id)| *s != session || open.iter().any(|r| r.id == *id));
        self.expired
            .retain(|(s, id), _| *s != session || open.iter().any(|r| r.id == *id));
    }

    /// Returns the expiry explanation if answering `request` was rejected as
    /// expired.
    pub fn expired_request(&self, session: SessionId, request: &RequestId) -> Option<&str> {
        self.expired
            .get(&(session, request.clone()))
            .map(String::as_str)
    }

    /// Has a draft of `session` begun from now on answer `request`.
    pub fn set_answerable(&mut self, session: SessionId, request: Option<RequestId>) {
        match request {
            Some(request) => self.answerable.insert(session, request),
            None => self.answerable.remove(&session),
        };
    }

    /// The request the session's draft was begun to answer; without a
    /// draft, the one a draft begun now would answer. One that comes while
    /// a draft is being written isn't that draft's to answer, nor is any
    /// for a draft the user didn't begin here.
    pub fn draft_answers(&self, session: SessionId) -> Option<&RequestId> {
        match self.begun.get(&session) {
            Some(request) => request.as_ref(),
            None => self.answerable.get(&session),
        }
    }

    /// Has the draft about to be put in the empty composer answer
    /// `request`, whatever is answerable now. A draft there keeps its own.
    pub fn begin_draft(&mut self, session: SessionId, request: Option<RequestId>) {
        self.begun.entry(session).or_insert(request);
    }

    fn has_draft(&self, session: SessionId) -> bool {
        self.importing(session) || self.draft(session).is_some_and(|d| !d.is_blank())
    }

    /// Notes that the user changed the session's draft.
    fn draft_typed(&mut self, session: SessionId) {
        if self.has_draft(session) {
            let request = self.answerable.get(&session).cloned();
            self.begin_draft(session, request);
        }
    }

    /// Forgets the drafts that are gone. One that came from elsewhere, such
    /// as chasmd or a refused send, answers nothing.
    fn sweep_begun(&mut self) {
        let mut begun = std::mem::take(&mut self.begun);
        begun.retain(|session, _| self.has_draft(*session));
        let drafts = (self.drafts.iter()).filter(|(_, d)| !d.is_blank());
        let imports = (self.imports.keys()).filter(|(_, edit)| edit.is_none());
        for session in drafts.map(|(s, _)| s).chain(imports.map(|(s, _)| s)) {
            begun.entry(*session).or_insert(None);
        }
        self.begun = begun;
    }

    pub fn edited(&mut self, session: SessionId, text: &str, cx: &mut Context<Self>) {
        self.machine(session).edited(text, Instant::now());
        self.draft_typed(session);
        // A changed draft wasn't the one closing was confirmed for.
        self.close_held = None;
        self.poll(cx);
        cx.notify();
    }

    /// The user changed the attachments of the session's draft.
    pub fn set_attachments(
        &mut self,
        session: SessionId,
        attachments: Vec<Attachment>,
        cx: &mut Context<Self>,
    ) {
        self.machine(session)
            .set_attachments(attachments, Instant::now());
        self.draft_typed(session);
        self.close_held = None;
        self.poll(cx);
        cx.notify();
    }

    /// Moves those of `moving` still in the draft of `from` to the end of
    /// `to`'s, or leaves them all where they are, saying so, when they are
    /// more than it takes.
    pub fn move_attachments(
        &mut self,
        from: SessionId,
        to: SessionId,
        moving: &[Attachment],
        cx: &mut Context<Self>,
    ) {
        let list = |a: &Self, session| {
            (a.draft(session))
                .map(|d| d.attachments().to_vec())
                .unwrap_or_default()
        };
        let (moved, left): (Vec<_>, Vec<_>) =
            (list(self, from).into_iter()).partition(|a| moving.contains(a));
        if moved.is_empty() {
            return;
        }
        let mut joined = list(self, to);
        joined.extend(moved);
        if joined.len() > MAX_ATTACHMENTS {
            let text = format!("a prompt takes at most {MAX_ATTACHMENTS} attachments");
            self.set_notice(from, format!("Couldn't move the attachments: {text}"), cx);
            return;
        }
        self.set_attachments(to, joined, cx);
        self.set_attachments(from, left, cx);
    }

    /// Notes that `paths` were dropped into the session's composer, which
    /// tells them from paths the user typed.
    pub fn note_dropped(&mut self, session: SessionId, paths: Vec<PathBuf>) {
        let dropped = self.dropped.entry(session).or_default();
        for path in paths {
            if !dropped.contains(&path) {
                dropped.push(path);
            }
        }
    }

    /// What was dropped into the session's composer as mentions.
    pub fn dropped(&self, session: SessionId) -> &[PathBuf] {
        self.dropped.get(&session).map_or(&[], Vec::as_slice)
    }

    /// Reads `files` into the attachment store off the main thread, then
    /// adds them to what the session's composer writes after what earlier
    /// intakes add.
    pub fn import(
        &mut self,
        session: SessionId,
        files: Vec<attachments::Pending>,
        cx: &mut Context<Self>,
    ) {
        let Some(paths) = attachments::paths(cx) else {
            return;
        };
        let count = files.len();
        let files = importing::read(paths, files, cx);
        self.queue_files(session, self.editing(session), count, files, cx);
    }

    /// Reserve the place of the one attachment `task` makes, such as a
    /// markup render, in the session's draft, or in the edit `edit` of a
    /// queued prompt.
    pub fn queue_import(
        &mut self,
        session: SessionId,
        edit: Option<ActionId>,
        task: Task<Vec<Result<Attachment, String>>>,
        cx: &mut Context<Self>,
    ) {
        self.queue_files(session, edit, 1, importing::made_by(task), cx);
    }

    /// Reserves the places of `count` `files` in the session's draft, or in
    /// the edit `edit` of a queued prompt.
    fn queue_files(
        &mut self,
        session: SessionId,
        edit: Option<ActionId>,
        count: usize,
        files: Files,
        cx: &mut Context<Self>,
    ) {
        let batch = (self.imports.entry((session, edit)).or_default()).begin(count);
        if edit.is_none() {
            self.draft_typed(session);
        }
        importing::follow(files, self.host.clone(), cx, move |this, step, cx| {
            let Some(imports) = this.imports.get_mut(&(session, edit)) else {
                // The edit they were for was cancelled, or they were removed.
                return step.cancel();
            };
            imports.step(batch, step);
            this.imported(session, edit, cx);
        });
        cx.notify();
    }

    /// Adds the attachments whose turn it is to what they are for.
    fn imported(&mut self, session: SessionId, edit: Option<ActionId>, cx: &mut Context<Self>) {
        let Some(imports) = self.imports.get_mut(&(session, edit)) else {
            return;
        };
        // An edit that ended meanwhile has none: they go to the stash,
        // those of one paste or drop together.
        let into = match edit {
            Some(id) => self.edits.get(&id).map(|e| &e.machine),
            None => self.drafts.get(&session),
        };
        let ended = edit.is_some() && into.is_none();
        let mut list = into.map(|d| d.attachments().to_vec()).unwrap_or_default();
        let taken = imports.take(MAX_ATTACHMENTS.saturating_sub(list.len()), ended);
        if imports.is_empty() {
            self.imports.remove(&(session, edit));
        }
        if taken.made.is_empty() {
            self.sweep_begun();
        } else {
            list.extend(taken.made);
            if ended {
                self.give_back(session, String::new(), list, false, cx);
            } else if let Some(edit) = edit.and_then(|id| self.edits.get_mut(&id)) {
                edit.machine.set_attachments(list, Instant::now());
                self.close_held = None;
                self.poll(cx);
            } else {
                self.set_attachments(session, list, cx);
            }
        }
        if !taken.failed.is_empty() {
            self.notices.insert(
                session,
                format!("Couldn't attach that: {}", taken.failed.join("; ")),
            );
        }
        cx.notify();
    }

    /// Drops the files on their way into the edit `edit`, ending their
    /// uploads.
    fn drop_imports(&mut self, session: SessionId, edit: ActionId) {
        if let Some(imports) = self.imports.remove(&(session, Some(edit))) {
            imports.cancel();
        }
    }

    /// Puts the files of `uploads` where this host's agents get them, off
    /// the main thread, if it is a server and they aren't there yet. Gives
    /// each as it is attached, or the reason it didn't get there.
    pub fn upload(&self, uploads: Vec<Upload>, cx: &App) -> Task<Vec<Result<Attachment, String>>> {
        remote_files::upload_to(&self.host, uploads, cx)
    }

    /// The files on their way into what the session's composer writes,
    /// whose tiles show.
    pub fn composing_waiting(&self, session: SessionId) -> Vec<Waiting> {
        (self.imports.get(&(session, self.editing(session))))
            .map(Imports::waiting)
            .unwrap_or_default()
    }

    /// Drops the file `key` on its way into what the session's composer
    /// writes.
    pub fn remove_waiting(
        &mut self,
        session: SessionId,
        key: importing::Key,
        cx: &mut Context<Self>,
    ) {
        let edit = self.editing(session);
        if let Some(imports) = self.imports.get_mut(&(session, edit)) {
            imports.remove(key);
            self.imported(session, edit, cx);
        }
    }

    /// Whether pastes or drops into the session's draft are still being
    /// read.
    pub fn importing(&self, session: SessionId) -> bool {
        self.imports.contains_key(&(session, None))
    }

    /// Makes the session's draft wait on an import that never ends.
    #[cfg(any(test, feature = "test-support"))]
    pub fn hold_import(&mut self, session: SessionId) {
        let imports = (self.imports.entry((session, self.editing(session)))).or_default();
        let batch = imports.begin(1);
        imports.step(batch, importing::Step::Due);
    }

    /// The files on their way into what the session's composer writes, their
    /// tiles showing.
    #[cfg(any(test, feature = "test-support"))]
    pub fn show_waiting(&mut self, session: SessionId) -> Vec<Waiting> {
        let edit = self.editing(session);
        if let Some(imports) = self.imports.get_mut(&(session, edit)) {
            imports.show();
        }
        self.composing_waiting(session)
    }

    /// Whether chasmd has the session's draft as the composer shows it,
    /// and an edit of a queued prompt, with what pastes or drops into them
    /// are still reading.
    pub fn readiness(&self, session: SessionId) -> Readiness {
        if self.imports.keys().any(|(s, _)| *s == session) {
            return Readiness::Waiting;
        }
        let edits = (self.edits.values().map(|e| &e.machine)).filter(|m| m.session() == session);
        (self.drafts.get(&session).into_iter().chain(edits))
            .map(DraftMachine::readiness)
            .find(|r| *r != Readiness::Ready)
            .unwrap_or(Readiness::Ready)
    }

    /// The draft `Live` published for the session.
    pub fn live_draft(&mut self, session: SessionId, draft: &Draft, cx: &mut Context<Self>) {
        let shown = |a: &Self| {
            (a.drafts.get(&session)).map(|m| {
                (
                    m.text().to_owned(),
                    m.attachments().to_vec(),
                    m.conflict().cloned(),
                )
            })
        };
        let before = shown(self);
        self.machine(session).live(draft);
        if before != shown(self) {
            cx.notify();
        }
        self.poll(cx);
    }

    /// Saves the session's edits now rather than after the delay.
    pub fn flush(&mut self, session: SessionId, cx: &mut Context<Self>) {
        self.flush_session(session, Instant::now());
        self.poll(cx);
    }

    fn flush_session(&mut self, session: SessionId, now: Instant) {
        for m in self.machines_mut().filter(|m| m.session() == session) {
            m.flush(now);
        }
    }

    fn flush_all(&mut self, cx: &mut Context<Self>) {
        self.let_go_all_used(cx);
        let now = Instant::now();
        for m in self.machines_mut() {
            m.flush(now);
        }
        self.poll(cx);
    }

    pub fn keep_mine(&mut self, session: SessionId, cx: &mut Context<Self>) {
        if self.change_edit(session, DraftMachine::keep_mine, cx) {
            return;
        }
        self.machine(session).keep_mine(Instant::now());
        // A changed draft wasn't the one closing was confirmed for.
        self.close_held = None;
        self.poll(cx);
        cx.notify();
    }

    pub fn take_theirs(&mut self, session: SessionId, cx: &mut Context<Self>) {
        if self.change_edit(session, |m, _| m.take_theirs(), cx) {
            return;
        }
        self.machine(session).take_theirs();
        // A changed draft wasn't the one closing was confirmed for.
        self.close_held = None;
        cx.notify();
    }

    /// Sends the session's composer text. Returns whether it went.
    pub fn send(&mut self, session: SessionId, mode: SendMode, cx: &mut Context<Self>) -> bool {
        self.give_up_draft(session, Goes::Prompt(mode), cx)
    }

    pub fn compact(&mut self, session: SessionId, cx: &mut Context<Self>) -> bool {
        self.give_up_draft(session, Goes::Compact, cx)
    }

    /// Stashes the session's composer text and clears the composer.
    /// Returns whether it went.
    pub fn stash(&mut self, session: SessionId, cx: &mut Context<Self>) -> bool {
        if self.draft(session).is_none_or(DraftMachine::is_blank) {
            let notice = match crate::keymap::composer_shortcut("stash-draft", cx) {
                Some(key) => format!("Nothing to stash: {key} sets aside what you are typing."),
                None => "Nothing to stash.".to_owned(),
            };
            self.notices.insert(session, notice);
            cx.notify();
            return false;
        }
        self.give_up_draft(session, Goes::Stash, cx)
    }

    /// Takes the stashed draft `stash` back into the composer, stashing
    /// what it holds in its place. Waits for the composer's edits to be
    /// saved, as the swap names the draft's revision; whether it can go
    /// now.
    pub fn restore_stashed(
        &mut self,
        session: SessionId,
        stash: ActionId,
        cx: &mut Context<Self>,
    ) -> bool {
        let base_rev = match self.readiness(session) {
            Readiness::Ready => self.draft(session).and_then(DraftMachine::base),
            Readiness::Waiting => {
                self.machine(session).flush(Instant::now());
                self.poll(cx);
                None
            }
            Readiness::Blocked(why) => {
                self.notices
                    .insert(session, format!("Can't restore a stashed draft: {why}."));
                cx.notify();
                return false;
            }
        };
        let Some(base_rev) = base_rev else {
            self.notices.insert(
                session,
                "The draft is still being saved; restore again in a moment.".into(),
            );
            cx.notify();
            return false;
        };
        let action = Action::RestoreStashed {
            session,
            stash,
            base_rev,
        };
        self.act(Busy::Stashed(session, stash), action, cx)
            .is_some()
    }

    /// Hands the session's composer text to `goes`, clearing the composer.
    fn give_up_draft(&mut self, session: SessionId, goes: Goes, cx: &mut Context<Self>) -> bool {
        if !self.can_act(cx) {
            return false;
        }
        // Not without what is still being attached.
        if self.importing(session) {
            return false;
        }
        let Some((captured, effect)) = self
            .machine(session)
            .send(goes, &mut chasm_client::new_action_id)
        else {
            return false;
        };
        self.sweep_begun();
        self.notices.remove(&session);
        if let Goes::Prompt(mode) = captured.goes {
            self.prompts.add(
                session,
                captured.id,
                captured.text,
                captured.attachments,
                mode,
            );
        }
        if let Some(effect) = effect {
            self.apply(session, effect, cx);
        }
        cx.notify();
        true
    }

    pub fn focus(&self) -> &FocusActions {
        &self.focus
    }

    /// Snoozes, wakes, archives or restores the session, `title` naming it
    /// in a notice. A snooze or archive saves its draft first. It waits
    /// until the app can act, as while a chat loads.
    pub fn focus_act(
        &mut self,
        session: SessionId,
        title: String,
        op: FocusOp,
        cx: &mut Context<Self>,
    ) {
        if self.connected(cx) && self.focus.start(session, title, op) {
            self.poll(cx);
        }
        cx.notify();
    }

    /// Asks for `op` on each session as one batch, which one undo undoes;
    /// see [`FocusActions::group`].
    pub fn focus_group(
        &mut self,
        sessions: Vec<(SessionId, String)>,
        op: FocusOp,
        cx: &mut Context<Self>,
    ) {
        if self.connected(cx) {
            self.focus.group(sessions, op);
            self.poll(cx);
            cx.notify();
        }
    }

    /// Undoes the snooze or archive the toast offers, while it offers
    /// `undo`.
    pub fn undo(&mut self, undo: Undo, cx: &mut Context<Self>) {
        if self.can_act(cx) && self.focus.undo(undo, Instant::now()) {
            self.poll(cx);
        }
        cx.notify();
    }

    pub fn dismiss_undo(&mut self, undo: Undo, cx: &mut Context<Self>) {
        self.focus.dismiss_undo(undo);
        cx.notify();
    }

    pub fn dismiss_focus_notice(&mut self, cx: &mut Context<Self>) {
        self.focus.dismiss_notice();
        cx.notify();
    }

    /// Sends the focus actions that are ready, cancelling those that can't
    /// go.
    fn advance_focus(&mut self, cx: &mut Context<Self>) {
        let (connected, can_act) = (self.connected(cx), self.can_act(cx));
        let hub = self.hub.clone();
        let readiness: Vec<_> = (self.focus.waiting())
            .map(|s| (s, self.readiness(s)))
            .collect();
        let before = self.focus.undo_offer().map(|o| o.expires);
        let changed = self.focus.advance(
            connected,
            can_act,
            |s| (readiness.iter().find(|(r, _)| *r == s)).map_or(Readiness::Ready, |(_, r)| *r),
            &mut |action| hub.update(cx, |hub, _| hub.act(action)),
        );
        if before != self.focus.undo_offer().map(|o| o.expires) {
            self.arm_undo(cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// Ends the undo offer once its time is up.
    fn arm_undo(&mut self, cx: &mut Context<Self>) {
        let Some(at) = self.focus.undo_offer().map(|o| o.expires) else {
            self.undo_timer = None;
            return;
        };
        self.undo_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(at.saturating_duration_since(Instant::now()))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.focus.expire(Instant::now());
                cx.notify();
            });
        }));
    }

    /// Submits an action about `what`, unless one about it is in flight or
    /// chasmd can't take actions now.
    pub fn act(&mut self, what: Busy, action: Action, cx: &mut Context<Self>) -> Option<ActionId> {
        if !self.can_act(cx) || self.is_busy(&what) {
            return None;
        }
        if let Busy::Request(session, request) = &what
            && self.expired.contains_key(&(*session, request.clone()))
        {
            return None;
        }
        self.notices.remove(&what.session());
        // Taken out of the queue, it isn't on its way any more.
        let mut removed = None;
        if let Action::RemoveQueued { session, prompt } = &action {
            self.prompts.remove(*session, *prompt);
            removed = Some(*prompt);
        }
        if let Busy::Request(session, request) = &what {
            self.refused.remove(&(*session, request.clone()));
        }
        let id = self.hub.update(cx, |hub, _| hub.act(action));
        if let Some(prompt) = removed {
            self.commit_removing(id, prompt);
        }
        self.busy.insert(id, what);
        cx.notify();
        Some(id)
    }

    /// Stops the turn the prompt `prompt` is on its way to start, before it
    /// starts. A prompt chasmd hadn't written goes back into the draft, and
    /// is no longer on its way.
    pub fn stop_prompt(&mut self, session: SessionId, prompt: ActionId, cx: &mut Context<Self>) {
        let action = Action::StopPrompt { session, prompt };
        if let Some(id) = self.act(Busy::Interrupt(session), action, cx) {
            self.stopping_prompts.insert(id, (session, prompt));
        }
    }

    /// Whether chasmd stops the turn the prompt `prompt` is on its way to
    /// start as soon as that turn starts.
    pub fn prompt_stopped(&self, session: SessionId, prompt: ActionId) -> bool {
        self.stopped_prompts.contains(&(session, prompt))
    }

    /// Sends `text` to `session` as a prompt of its own, queued while a
    /// turn runs, leaving the composer's draft as it is. `None` if it
    /// can't be sent now, or one is on its way.
    pub fn send_text(
        &mut self,
        session: SessionId,
        text: String,
        cx: &mut Context<Self>,
    ) -> Option<ActionId> {
        self.send_prompt(
            Busy::Comments(session),
            text,
            Vec::new(),
            SendMode::Queue,
            cx,
        )
    }

    /// Sends `text` as the prompt `id`, as [`Self::send_text`] does, and has
    /// chasmd record that the review `threads` in it went. Whether it can be
    /// sent now.
    pub fn send_comments(
        &mut self,
        id: ActionId,
        session: SessionId,
        text: String,
        threads: Option<(PullRef, Vec<ThreadSeen>)>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_act(cx) || self.is_busy(&Busy::Comments(session)) {
            return false;
        }
        self.notices.remove(&session);
        self.send_first(id, session, text, threads, cx);
        true
    }

    /// Starts a chat of `harness` in `worktree`, as the user's own new chat
    /// starts: with the model and effort they last picked. `None` if chasmd
    /// can't take actions now.
    pub fn start_chat(
        &mut self,
        worktree: &WorktreeRef,
        harness: Harness,
        cx: &mut Context<Self>,
    ) -> Option<ActionId> {
        if !self.can_act(cx) {
            return None;
        }
        let action = Action::NewSession {
            cwd: worktree.path.clone(),
            harness,
            resume: None,
            fork: false,
            ask_approvals: false,
            parent: None,
            model: None,
            effort: None,
            mode: None,
            last_picked: true,
        };
        Some(self.hub.update(cx, |hub, _| hub.act(action)))
    }

    /// [`Self::send_comments`] for the first prompt of `session`, which
    /// [`Self::start_chat`] started. It goes even while views are read, as
    /// the new chat's own are by then; the hub keeps it until chasmd
    /// answers.
    pub fn send_first(
        &mut self,
        id: ActionId,
        session: SessionId,
        text: String,
        threads: Option<(PullRef, Vec<ThreadSeen>)>,
        cx: &mut Context<Self>,
    ) {
        let action = comments_action(session, text.clone(), threads);
        self.hub.update(cx, |hub, _| hub.act_with_id(id, action));
        self.busy.insert(id, Busy::Comments(session));
        (self.prompts).add(session, id, text, Vec::new(), SendMode::Queue);
        cx.notify();
    }

    pub fn send_prompt(
        &mut self,
        what: Busy,
        text: String,
        attachments: Vec<Attachment>,
        mode: SendMode,
        cx: &mut Context<Self>,
    ) -> Option<ActionId> {
        let session = what.session();
        let action = Action::Send {
            session,
            text: text.clone(),
            attachments: attachments.clone(),
            mode,
            consumes_draft_rev: None,
            from: None,
            no_report: false,
        };
        let id = self.act(what, action, cx)?;
        self.prompts.add(session, id, text, attachments, mode);
        Some(id)
    }

    /// Sends the uncertain prompt `intent_id`, of `text` and
    /// `attachments`, again as a new prompt.
    pub fn resend(
        &mut self,
        session: SessionId,
        intent_id: String,
        text: String,
        attachments: Vec<Attachment>,
        cx: &mut Context<Self>,
    ) {
        if self.is_busy(&Busy::Outbox(session, intent_id.clone())) {
            return;
        }
        let what = Busy::Resend(session, intent_id.clone());
        if let Some(id) = self.act(what, Action::Resend { session, intent_id }, cx) {
            // Queued under the Resend's ID.
            self.prompts
                .add(session, id, text, attachments, SendMode::Queue);
        }
    }

    /// Lets [`Self::mark_seen`] mark a turn it marked before again: the
    /// session is selected anew, after it may have been marked unread.
    /// While it stays selected, a turn marked unread isn't marked seen
    /// again.
    pub fn rearm_seen(&mut self, session: SessionId) {
        self.seen.remove(&session);
    }

    /// Marks the session seen up to `turn`, once per selection and turn.
    pub fn mark_seen(&mut self, session: SessionId, turn: TurnId, cx: &mut Context<Self>) {
        if self.seen.get(&session).is_some_and(|t| *t >= turn) || !self.can_act(cx) {
            return;
        }
        self.seen.insert(session, turn);
        let id = self.hub.update(cx, |hub, _| {
            hub.act(Action::MarkSeen {
                session,
                turn: Some(turn),
            })
        });
        self.busy.insert(id, Busy::Seen(session));
    }

    fn apply(&mut self, session: SessionId, effect: Effect, cx: &mut Context<Self>) {
        match effect {
            Effect::Act(id, action) => self.hub.update(cx, |hub, _| hub.act_with_id(id, action)),
            // The prompt being edited went first: the edit ends with it.
            Effect::SendRejected {
                reason: Rejection::NotFound {} | Rejection::AlreadyResolved {},
                goes: Goes::QueuedEdit,
                edit: Some(edit),
                ..
            } => self.end_edit(edit, cx),
            Effect::SendRejected {
                id, reason, goes, ..
            } => {
                self.prompts.remove(session, id);
                let not = match goes {
                    Goes::Prompt(_) => "Not sent",
                    Goes::Compact => "Couldn't compact",
                    Goes::Stash => "Not stashed",
                    Goes::QueuedEdit => "Not saved",
                };
                self.notices.insert(
                    session,
                    format!(
                        "{not}: {}. The text is back in the composer.",
                        describe(&reason)
                    ),
                );
            }
        }
    }

    fn acked(&mut self, acked: &Acked, cx: &mut Context<Self>) {
        self.finish_launch(acked.id, Some(&acked.result), cx);
        self.retiring
            .retain(|_, r| !matches!(r, worktree::Retiring::Archiving(id) if *id == acked.id));
        self.commit_acked(acked, cx);
        if let Some(sent) = self.discarding.as_mut().filter(|d| **d == Some(acked.id)) {
            *sent = None;
            return;
        }
        let now = Instant::now();
        let offer = self.focus.undo_offer().map(|o| (o.token(), o.expires));
        if self.focus.acked(acked.id, &acked.result, now) {
            if self.focus.undo_offer().map(|o| (o.token(), o.expires)) != offer {
                self.arm_undo(cx);
            }
            self.poll(cx);
            cx.notify();
            return;
        }
        let done = matches!(acked.result, ActResult::Done { .. });
        // Saved, the edit is the prompt.
        self.edits
            .retain(|_, e| !(done && e.machine.sends(acked.id)));
        self.cancel_acked(acked, cx);
        let owner = self
            .machines_mut()
            .map(|m| (m.session(), m.acked(acked.id, &acked.result, now)))
            .find(|(_, effects)| !effects.is_empty());
        if let Some((session, effects)) = owner {
            for effect in effects {
                self.apply(session, effect, cx);
            }
        }
        if matches!(acked.result, ActResult::Done { .. }) {
            self.prompts.taken(acked.id);
        }
        if let Some((session, prompt)) = self.stopping_prompts.remove(&acked.id)
            && let ActResult::Done { draft_rev, .. } = acked.result
        {
            if draft_rev.is_some() {
                self.prompts.remove(session, prompt);
                self.commit_dropped(prompt, cx);
            } else {
                self.stopped_prompts.insert((session, prompt));
            }
            let prompts = &self.prompts;
            self.stopped_prompts
                .retain(|(s, p)| prompts.all(*s).any(|pending| pending.id == *p));
        }
        let what = self.busy.remove(&acked.id);
        if let Some(Busy::Request(session, request)) = &what
            && let ActResult::Done { .. } = acked.result
        {
            self.answered.insert((*session, request.clone()));
        }
        if let Some(what) = what
            && let ActResult::Rejected { reason } = &acked.result
        {
            match what {
                // Not tried again for this turn: the view asks on every
                // render, so trying again would repeat the rejection at
                // once. The session's next turn is marked as usual.
                Busy::Seen(_) => {}
                Busy::Output(session) => self.prompts.remove(session, acked.id),
                Busy::Request(session, request) if matches!(reason, Rejection::Expired {}) => {
                    let msg = describe(reason);
                    self.expired.insert((session, request), msg.clone());
                    self.prompts.remove(session, acked.id);
                    self.notices.insert(session, capitalized(&msg));
                }
                what => {
                    self.prompts.remove(what.session(), acked.id);
                    if let Busy::Request(session, request) = &what {
                        self.refused.insert((*session, request.clone()));
                    }
                    let why = match (&what, reason) {
                        (Busy::Queued(..), Rejection::AlreadyResolved {}) => {
                            "The prompt has already gone to the agent.".to_owned()
                        }
                        (Busy::Queued(..), Rejection::NotFound {}) => {
                            "The prompt is no longer queued.".to_owned()
                        }
                        (Busy::Comments(_), Rejection::AlreadyResolved {}) => {
                            "Some of the comments were sent already.".to_owned()
                        }
                        _ => capitalized(&describe(reason)),
                    };
                    self.notices.insert(what.session(), why);
                }
            }
        }
        if self.unsaved() == 0 {
            self.close_held = None;
        }
        self.poll(cx);
        cx.notify();
    }

    /// Saves the drafts that are due, and arms the timer for the next.
    fn poll(&mut self, cx: &mut Context<Self>) {
        self.sweep_begun();
        let ready = self.connected(cx);
        let now = Instant::now();
        // A snooze or archive doesn't wait out the save delay.
        for session in self.focus.waiting().collect::<Vec<_>>() {
            self.flush_session(session, now);
        }
        let mut effects = Vec::new();
        for m in self.machines_mut() {
            if let Some(effect) = m.poll(now, ready, &mut chasm_client::new_action_id) {
                effects.push((m.session(), effect));
            }
        }
        for (session, effect) in effects {
            self.apply(session, effect, cx);
        }
        self.advance_focus(cx);
        self.archive_saved(cx);
        let next = self.machines().filter_map(DraftMachine::due).min();
        self.timer = next.filter(|_| ready).map(|at| {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(at.saturating_duration_since(Instant::now()))
                    .await;
                let _ = this.update(cx, |this, cx| this.poll(cx));
            })
        });
    }

    fn settled(&self) -> bool {
        self.machines().all(DraftMachine::settled)
    }

    /// How many sessions have drafts chasmd may not have, or files for one
    /// on their way to it.
    fn unsaved(&self) -> usize {
        let unsaved = (self.machines())
            .filter(|m| m.unsaved())
            .map(DraftMachine::session);
        let arriving = (self.imports.iter())
            .filter(|(_, i)| i.is_arriving())
            .map(|((session, _), _)| *session);
        unsaved.chain(arriving).collect::<HashSet<_>>().len()
    }

    /// Why closing the window was held, until the drafts are saved.
    pub fn close_held(&self) -> Option<&str> {
        self.close_held.as_deref()
    }

    /// Whether the window may close now. Drafts chasmd may not have hold it
    /// once, with a notice; closing again discards them.
    fn may_close(&mut self, cx: &mut Context<Self>) -> bool {
        let unsaved = self.unsaved();
        if unsaved == 0 || self.close_held.is_some() {
            return true;
        }
        let drafts = match unsaved {
            1 => "A draft isn't".to_owned(),
            n => format!("{n} drafts aren't"),
        };
        let why = if self.connected(cx) {
            "saved yet"
        } else {
            "saved: chasmd is unreachable"
        };
        self.close_held = Some(format!(
            "{drafts} {why}. Close again to discard, or wait for chasmd."
        ));
        crate::closing::held(cx);
        cx.notify();
        false
    }

    /// What chasmd may not have, for the next process to take up with
    /// [`Self::restore`]: the drafts, and edits of queued prompts, with
    /// changes, and the actions it hasn't
    /// acknowledged. Blank tabs being discarded belong to a window closing.
    pub fn to_keep(&self, cx: &App) -> (Vec<DraftMachine>, Vec<(ActionId, serde_json::Value)>) {
        let cancelled: Vec<_> = (self.edits.iter())
            .filter(|(_, e)| e.cancelling.is_some())
            .map(|(id, _)| Some(*id))
            .collect();
        let drafts = (self.machines())
            .filter(|m| m.unsaved() && !cancelled.contains(&m.edit()))
            .cloned();
        let acts = (self.hub.read(cx).pending().into_iter())
            .filter(|(_, action)| !matches!(action, Action::DiscardUntouched {}))
            .filter_map(|(id, action)| {
                let bytes = chasm_protocol::wire::to_json_vec(&action).ok()?;
                Some((id, serde_json::from_slice(&bytes).ok()?))
            });
        (drafts.collect(), acts.collect())
    }

    /// Takes up what [`Self::to_keep`] gave in an earlier process. The
    /// actions go again under their IDs, so chasmd does each once.
    pub fn restore(
        &mut self,
        drafts: Vec<DraftMachine>,
        acts: Vec<(ActionId, Action)>,
        cx: &mut Context<Self>,
    ) {
        let now = Instant::now();
        let of_drafts: HashSet<ActionId> =
            (drafts.iter().filter_map(DraftMachine::in_flight)).collect();
        for mut draft in drafts {
            draft.resume(|id| acts.iter().any(|(act, _)| *act == id), now);
            let session = draft.session();
            if let Some((sent, mode)) = draft.prompt_on_its_way() {
                let (text, attachments) = (sent.text.clone(), sent.attachments.clone());
                self.prompts.add(session, sent.id, text, attachments, mode);
            }
            match draft.edit() {
                Some(edit) => drop(self.edits.insert(edit, Edit::new(draft))),
                None => drop(self.drafts.insert(session, draft)),
            }
        }
        for (id, action) in acts {
            let sent = match &action {
                Action::Send {
                    session,
                    text,
                    attachments,
                    mode,
                    ..
                } if !of_drafts.contains(&id) => Some((*session, text, attachments.clone(), *mode)),
                Action::SendReview {
                    session,
                    text,
                    mode,
                    ..
                } => Some((*session, text, Vec::new(), *mode)),
                _ => None,
            };
            if let Some((session, text, attachments, mode)) = sent {
                self.prompts
                    .add(session, id, text.clone(), attachments, mode);
                self.busy.insert(id, Busy::Comments(session));
            }
            self.hub.update(cx, |hub, _| hub.act_with_id(id, action));
        }
        self.poll(cx);
        cx.notify();
    }

    /// Whether chasmd may not have what `kept`, of an earlier process,
    /// holds.
    pub fn still_unsaved(&self, kept: &DraftMachine) -> bool {
        self.machines()
            .any(|m| m.session() == kept.session() && m.edit() == kept.edit() && m.unsaved())
    }

    /// Drops the draft of a session that is gone.
    pub fn forget(&mut self, session: SessionId) {
        self.drafts.remove(&session);
        self.edits.retain(|_, e| e.machine.session() != session);
        self.begun.remove(&session);
        self.answerable.remove(&session);
    }

    /// Whether pastes or drops into any composer are still being read.
    pub fn any_importing(&self) -> bool {
        !self.imports.is_empty()
    }

    /// Saves every draft on this host now, as closing the window does, and
    /// resolves to how many sessions still have edits chasmd may not have
    /// once they are saved or [`CLOSE_WAIT`] passes: at once if chasmd
    /// isn't connected.
    pub(crate) fn save_own_drafts(&mut self, cx: &mut Context<Self>) -> Task<usize> {
        self.flush_all(cx);
        if !self.connected(cx) {
            return Task::ready(self.unsaved());
        }
        cx.spawn(async move |this, cx| {
            let deadline = Instant::now() + CLOSE_WAIT;
            loop {
                // Settled with edits left: a conflict or a failed save
                // waits on the user.
                let settled = this
                    .update(cx, |this, _| {
                        (this.settled() && this.imports.is_empty()).then(|| this.unsaved())
                    })
                    .unwrap_or(Some(0));
                if let Some(unsaved) = settled {
                    return unsaved;
                }
                if Instant::now() >= deadline {
                    return this.read_with(cx, |this, _| this.unsaved()).unwrap_or(0);
                }
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
            }
        })
    }

    /// Saves every draft across all registered hosts (preserving the single
    /// entry point used by the updater).
    pub fn save_drafts(&mut self, cx: &mut Context<Self>) -> Task<usize> {
        let mut tasks = vec![self.save_own_drafts(cx)];
        if let Some(registry) = HostRegistry::try_global(cx) {
            let self_host = self.host.clone();
            let others: Vec<_> = registry
                .read(cx)
                .handles()
                .into_iter()
                .filter(|h| h.id() != &self_host)
                .collect();
            for other in others {
                tasks.push(other.actions().update(cx, |a, cx| a.save_own_drafts(cx)));
            }
        }
        cx.spawn(async move |_, _| {
            let mut total = 0;
            for task in tasks {
                total += task.await;
            }
            total
        })
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing
    }

    pub(crate) fn set_closing(&mut self, closing: bool) {
        self.closing = closing;
    }

    pub(crate) fn finish_closing(&mut self) {
        self.closing = false;
        self.discarding = None;
    }

    pub(crate) fn flush_all_drafts(&mut self, cx: &mut Context<Self>) {
        self.flush_all(cx);
    }

    pub(crate) fn is_connected(&self, cx: &App) -> bool {
        self.connected(cx)
    }

    pub(crate) fn unsaved_count(&self) -> usize {
        self.unsaved()
    }

    pub(crate) fn is_settled(&self) -> bool {
        self.settled() && self.imports.is_empty()
    }

    pub(crate) fn has_close_hold(&self) -> bool {
        self.close_held.is_some()
    }

    pub(crate) fn set_close_hold(&mut self, msg: Option<String>, cx: &mut Context<Self>) {
        if self.close_held != msg {
            self.close_held = msg;
            cx.notify();
        }
    }

    pub(crate) fn send_discard_untouched(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.connected(cx) {
            return true;
        }
        match self.discarding {
            Some(Some(_)) => false,
            Some(None) => true,
            None => {
                let id = self
                    .hub
                    .update(cx, |hub, _| hub.act(Action::DiscardUntouched {}));
                self.discarding = Some(Some(id));
                false
            }
        }
    }

    /// Where closing the window stands; whether it is done waiting. Once
    /// the drafts are saved, chasmd discards the blank tabs they don't keep
    /// (`DiscardUntouched`), as closing each would; the window goes once
    /// that is done.
    fn close_step(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.connected(cx) {
            return true;
        }
        let settled = self.settled() && self.imports.is_empty();
        match self.discarding {
            Some(Some(_)) => false,
            Some(None) => true,
            // A draft chasmd may not have holds the window; nothing goes.
            None if settled && self.unsaved() > 0 && self.close_held.is_none() => true,
            // Closing again discards what isn't saved.
            None if settled || self.close_held.is_some() => {
                let id = (self.hub).update(cx, |hub, _| hub.act(Action::DiscardUntouched {}));
                self.discarding = Some(Some(id));
                false
            }
            None => false,
        }
    }

    pub fn close_window(window: &mut Window, cx: &mut App) {
        if Self::window_should_close(window, cx) {
            window.remove_window();
        }
    }

    /// Asked before the window closes: saves the drafts on all hosts first,
    /// closing the window once they are saved or [`CLOSE_WAIT`] passes. A
    /// draft chasmd may not have then keeps the window open the first time,
    /// with a notice.
    pub fn window_should_close(window: &mut Window, cx: &mut App) -> bool {
        HostRegistry::window_should_close(window, cx)
    }

    pub(crate) fn window_should_close_for(
        actions: &Entity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        // Only another process can save them: it takes them up from disk.
        if actions.read(cx).host.is_local() && actions.read(cx).hub.read(cx).state().superseded() {
            match crate::closing::save_closing(window, cx) {
                Ok(()) => return true,
                Err(err) => eprintln!("chasm-app: keep unsaved drafts: {err}"),
            }
        }
        let handle = window.window_handle();
        let close = actions.update(cx, |this, cx| {
            if this.closing {
                return false;
            }
            this.flush_all(cx);
            if !this.connected(cx) {
                return this.may_close(cx);
            }
            this.closing = true;
            cx.spawn(async move |this, cx| {
                let deadline = Instant::now() + CLOSE_WAIT;
                while Instant::now() < deadline {
                    let done = this
                        .update(cx, |this, cx| this.close_step(cx))
                        .unwrap_or(true);
                    if done {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }
                let close = this
                    .update(cx, |this, cx| {
                        this.closing = false;
                        this.discarding = None;
                        cx.notify();
                        this.may_close(cx)
                    })
                    .unwrap_or(true);
                if close {
                    let _ = handle.update(cx, |_, window, cx| {
                        crate::closing::leave_typed(window, cx);
                        window.remove_window();
                    });
                }
            })
            .detach();
            false
        });
        if close {
            crate::closing::leave_typed(window, cx);
        }
        close
    }
}

pub fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect::<String>() + ".",
        None => String::new(),
    }
}
