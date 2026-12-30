//! The agents at work on a prompt before the `Index` tells of it: a prompt's
//! chat says "Working" from when it goes out, and the header, the tab and
//! the sidebar row say so with it.

use std::collections::{BTreeSet, HashMap};

use chasm_client::View;
use chasm_model::SessionId;
use chasm_protocol::{SessionStatus, Topic};
use gpui::{Context, Entity, Subscription};

use super::Shell;
use crate::actions::prompts::{self, Gate, Pending};
use crate::sidebar::SidebarModel;
use crate::sync::{Lease, TopicCell};

#[derive(Default)]
pub(super) struct Underway {
    prompts: prompts::Underway,
    /// The agents at work.
    pub sessions: BTreeSet<SessionId>,
    lives: HashMap<SessionId, Followed>,
}

/// The `Live` of a session with prompts.
struct Followed {
    cell: Entity<TopicCell>,
    _observe: Subscription,
    /// Held while a prompt has the agent at work, which `Live` ends even
    /// once its chat is closed.
    lease: Option<Lease>,
}

impl Shell {
    /// Looks again at the prompts on their way, and draws the agents anew if
    /// others are at work.
    pub(super) fn prompts_changed(&mut self, cx: &mut Context<Self>) {
        if !self.loaded {
            return;
        }
        let before = self.underway.sessions.clone();
        self.follow_prompts(&self.all.clone(), cx);
        if self.underway.sessions != before {
            self.index_model_dirty = true;
            self.index_changed(cx);
        }
    }

    /// Brings [`Underway::sessions`] up to date with the prompts, their
    /// sessions' `Live`s and the `Index` as `model` has it.
    pub(super) fn follow_prompts(&mut self, model: &SidebarModel, cx: &mut Context<Self>) {
        let actions = self.actions.clone();
        let prompts = &actions.read(cx).prompts;
        let sessions: Vec<SessionId> = prompts.sessions().collect();
        self.underway.prompts.retain(prompts);
        self.underway.sessions.clear();
        self.underway.lives.retain(|s, _| sessions.contains(s));
        for session in sessions {
            let agent = model.agent(session);
            let gate = Gate {
                held: model.setups.iter().any(|op| op.session == Some(session)),
                asking_holds: agent.is_some_and(|a| !a.harness.prompts_while_asking()),
                starting: agent.is_some_and(|a| prompts::starting(&a.status)),
            };
            let working = agent.is_some_and(|a| a.status == SessionStatus::Working {});
            let topic = Topic::Live { session };
            actions.update(cx, |actions, cx| {
                if let Some(View::Live(Some(live))) = self.hub.read(cx).followed_view(&topic) {
                    actions.prompts.note(session, live, gate);
                }
            });
            let live = match self.hub.read(cx).followed_view(&topic) {
                Some(View::Live(live)) => live.as_deref(),
                _ => None,
            };
            // Its chat knows when a command that starts no turn is over;
            // out of view, nobody asks.
            let shown = (self.slots.values().filter_map(|slot| slot.chat.as_ref()))
                .chain(self.loose_chat.as_ref())
                .any(|chat| chat.read(cx).session() == session);
            let ends = |p: &Pending| {
                !shown && agent.is_some_and(|a| a.harness.context_command(&p.text).is_some())
            };
            let prompts = &actions.read(cx).prompts;
            let at_work =
                (self.underway.prompts).follow(prompts, session, live, gate, working, ends);
            if at_work {
                self.underway.sessions.insert(session);
            }
            self.follow_live(session, topic, at_work, cx);
        }
    }

    fn follow_live(
        &mut self,
        session: SessionId,
        topic: Topic,
        hold: bool,
        cx: &mut Context<Self>,
    ) {
        let held = (self.underway.lives.get_mut(&session)).and_then(|f| f.lease.take());
        let lease = hold.then(|| {
            held.unwrap_or_else(|| {
                self.hub
                    .update(cx, |hub, cx| hub.acquire(topic.clone(), cx))
            })
        });
        let Some(cell) = self.hub.read(cx).followed(&topic) else {
            self.underway.lives.remove(&session);
            return;
        };
        match self.underway.lives.get_mut(&session) {
            Some(followed) if followed.cell == cell => followed.lease = lease,
            _ => {
                let observe = cx.observe(&cell, |this, _, cx| this.prompts_changed(cx));
                let followed = Followed {
                    cell,
                    _observe: observe,
                    lease,
                };
                self.underway.lives.insert(session, followed);
            }
        }
    }
}
