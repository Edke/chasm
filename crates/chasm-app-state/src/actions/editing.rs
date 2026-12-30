//! Edits of queued prompts, which the composer shows in place of the
//! session's draft.
//!
//! chasmd holds an edit as it does a draft, beside it: the draft stays as
//! it was, and the prompt keeps its place and its text until the edit is
//! saved. So an edit is a [`DraftMachine`] of its own, made from what `Live`
//! says is being edited. A session's chats, wherever they show, share it.
//!
//! An edit ends as it is saved or cancelled here, or as its prompt leaves
//! the queue. What it changed is then with the stashed drafts: chasmd puts
//! there what it has, and what it didn't have yet follows.

use std::time::Instant;

use chasm_model::{ActionId, Attachment, SessionId};
use chasm_protocol::{ActResult, Action, QueuedEdit, QueuedPrompt, Rejection};
use gpui::Context;

use super::draft::{Body, DraftMachine, Goes};
use super::{Actions, Busy};
use crate::sync::Acked;

/// What the user is told once an edit ended with its prompt.
const GONE: &str =
    "The prompt you were editing is no longer queued. Your edit is with the stashed drafts.";

pub(super) struct Edit {
    pub(super) machine: DraftMachine,
    /// What the prompt itself holds, once `Live` told.
    was: Option<Body>,
    /// Its `CancelQueuedEdit` on the way.
    pub(super) cancelling: Option<ActionId>,
}

impl Edit {
    pub(super) fn new(machine: DraftMachine) -> Self {
        Self {
            machine,
            was: None,
            cancelling: None,
        }
    }

    /// Whether the composer shows it: not once it was cancelled, or saved
    /// and on its way into its prompt.
    fn shown(&self) -> bool {
        self.cancelling.is_none() && !self.machine.sending()
    }

    /// Whether the edit's body differs from the queued prompt it started from.
    pub(super) fn changed(&self) -> bool {
        self.was
            .as_ref()
            .is_none_or(|was| was != self.machine.body())
    }
}

impl Actions {
    /// The edit the session's composer shows.
    pub fn edit(&self, session: SessionId) -> Option<&DraftMachine> {
        (self.edits.values())
            .find(|e| e.machine.session() == session && e.shown())
            .map(|e| &e.machine)
    }

    /// The ID of the edit the session's composer shows.
    pub fn editing(&self, session: SessionId) -> Option<ActionId> {
        self.edit(session).and_then(DraftMachine::edit)
    }

    /// What the session's composer writes: the edit it shows, else the
    /// draft.
    pub fn composing(&self, session: SessionId) -> Option<&DraftMachine> {
        self.edit(session).or_else(|| self.draft(session))
    }

    /// Changes the edit the composer shows; whether it shows one.
    pub(super) fn change_edit(
        &mut self,
        session: SessionId,
        change: impl FnOnce(&mut DraftMachine, Instant),
        cx: &mut Context<Self>,
    ) -> bool {
        let shown = (self.edits.values_mut())
            .find(|e| e.machine.session() == session && e.shown())
            .map(|e| &mut e.machine);
        let Some(machine) = shown else {
            return false;
        };
        change(machine, Instant::now());
        self.close_held = None;
        self.poll(cx);
        cx.notify();
        true
    }

    /// The user changed the composer's text.
    pub fn composed(&mut self, session: SessionId, text: &str, cx: &mut Context<Self>) {
        if !self.change_edit(session, |m, now| m.edited(text, now), cx) {
            self.edited(session, text, cx);
        }
    }

    /// The user changed what the composer has attached.
    pub fn set_composed_attachments(
        &mut self,
        session: SessionId,
        attachments: Vec<Attachment>,
        cx: &mut Context<Self>,
    ) {
        let list = attachments.clone();
        if !self.change_edit(session, |m, now| m.set_attachments(list, now), cx) {
            self.set_attachments(session, attachments, cx);
        }
    }

    /// Whether pastes or drops into the composer are still being read.
    pub fn composing_import(&self, session: SessionId) -> bool {
        (self.imports).contains_key(&(session, self.editing(session)))
    }

    /// Follows the edit `Live` has open for the session, whose prompt is
    /// among those `queued`.
    pub fn live_edit(
        &mut self,
        session: SessionId,
        edit: Option<&QueuedEdit>,
        queued: &[QueuedPrompt],
        cx: &mut Context<Self>,
    ) {
        let open = edit.map(|e| e.id);
        // One being saved ends with its result.
        let gone: Vec<ActionId> = (self.edits.iter())
            .filter(|(id, e)| {
                e.machine.session() == session && Some(**id) != open && !e.machine.sending()
            })
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            self.end_edit(id, cx);
        }
        if let Some(edit) = edit {
            let mut opened = false;
            let kept = self.edits.entry(edit.id).or_insert_with(|| {
                opened = true;
                Edit::new(DraftMachine::editing(session, edit))
            });
            let before = kept.machine.body().clone();
            kept.machine.live(&edit.draft);
            kept.was = (queued.iter())
                .find(|q| q.action == edit.prompt)
                .map(|q| Body {
                    text: q.text.clone(),
                    attachments: q.attachments.clone(),
                });
            if opened || before != *kept.machine.body() || kept.machine.conflict().is_some() {
                cx.notify();
            }
        }
        self.poll(cx);
    }

    /// Drops the edit `id`, whose prompt left the queue, once chasmd has
    /// all it changed, and says where that is.
    pub(super) fn end_edit(&mut self, id: ActionId, cx: &mut Context<Self>) {
        let Some(edit) = self.edits.remove(&id) else {
            return;
        };
        cx.notify();
        let machine = edit.machine;
        let session = machine.session();
        let changed = !machine.is_blank() && edit.was.is_none_or(|was| was != *machine.body());
        if edit.cancelling.is_some() || !changed {
            return;
        }
        // Both versions of a conflict are kept.
        let rest = match machine.conflict() {
            Some(_) => Some(Action::StashDraft {
                session,
                text: machine.text().to_owned(),
                attachments: machine.attachments().to_vec(),
                consumes_draft_rev: None,
            }),
            None => machine.save_rest(),
        };
        if let Some(rest) = rest {
            self.hub.update(cx, |hub, _| hub.act(rest));
        }
        self.notices.insert(session, GONE.to_owned());
    }

    /// Opens the queued prompt `prompt` in the composer, once chasmd took
    /// it for editing. Whether it was asked.
    pub fn edit_queued(
        &mut self,
        session: SessionId,
        prompt: ActionId,
        cx: &mut Context<Self>,
    ) -> bool {
        let action = Action::EditQueued { session, prompt };
        self.act(Busy::Queued(session, prompt), action, cx)
            .is_some()
    }

    /// Gives the prompt being edited the composer's text and attachments,
    /// and the composer back to the draft. Whether it went.
    pub fn save_edit(&mut self, session: SessionId, cx: &mut Context<Self>) -> bool {
        if !self.can_act(cx) || self.composing_import(session) {
            return false;
        }
        let mut effect = None;
        let mut went = false;
        self.change_edit(
            session,
            |m, _| {
                if let Some((_, first)) = m.send(Goes::QueuedEdit, &mut chasm_client::new_action_id)
                {
                    (went, effect) = (true, first);
                }
            },
            cx,
        );
        if went {
            self.notices.remove(&session);
        }
        if let Some(effect) = effect {
            self.apply(session, effect, cx);
        }
        went
    }

    /// Ends the edit the composer shows, leaving its prompt as it was.
    /// Whether it did.
    pub fn cancel_edit(&mut self, session: SessionId, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.editing(session).filter(|_| self.can_act(cx)) else {
            return false;
        };
        self.drop_imports(session, id);
        self.notices.remove(&session);
        let action = Action::CancelQueuedEdit { session, edit: id };
        let sent = self.hub.update(cx, |hub, _| hub.act(action));
        if let Some(edit) = self.edits.get_mut(&id) {
            edit.cancelling = Some(sent);
        }
        cx.notify();
        true
    }

    /// Settles the cancelled edit whose cancel `acked` answers. One chasmd
    /// didn't take shows again.
    pub(super) fn cancel_acked(&mut self, acked: &Acked, cx: &mut Context<Self>) {
        let cancelled = (self.edits.iter_mut()).find(|(_, e)| e.cancelling == Some(acked.id));
        let Some((id, edit)) = cancelled else {
            return;
        };
        let id = *id;
        match &acked.result {
            ActResult::Done { .. }
            | ActResult::Rejected {
                reason: Rejection::NotFound {},
            } => drop(self.edits.remove(&id)),
            ActResult::Rejected { reason } => {
                edit.cancelling = None;
                let why = super::draft::describe(reason);
                let session = edit.machine.session();
                (self.notices).insert(session, format!("The edit is still open: {why}."));
            }
        }
        cx.notify();
    }
}
