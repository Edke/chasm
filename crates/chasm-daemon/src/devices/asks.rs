//! An agent's wait for control of its device, which the user has.
//!
//! The agent asks and ends its turn. The app shows the request beside the
//! device, and what the user does about it reaches the agent as a prompt
//! ([`ChasmSource::Device`]), so waiting costs no turns.

use std::sync::{Arc, Weak};
use std::thread;

use chasm_device_protocol::Actor;
use chasm_model::{ActionId, ChasmSource, PromptSource, SessionId};
use chasm_protocol::{DeviceOutcome, DeviceProblem, DeviceReport, SendMode, WorktreeRef};
use rusqlite::TransactionBehavior;

use super::core::{Core, internal, no_device, turned_off};
use super::drive::report;
use super::store;
use crate::{Shared, now_ms};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ask {
    pub device: String,
    pub session: String,
    pub why: String,
    pub asked_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reply {
    Given,
    /// The user went away without an answer.
    Left,
    Kept,
    Closed,
}

impl Reply {
    fn text(self) -> &'static str {
        match self {
            Reply::Given => {
                "The user handed you control of the device. Look before you act: they may have \
                 left it on another screen."
            }
            Reply::Left => {
                "The user is no longer at the device, so you can have it. Look before you act: \
                 they may have left it on another screen."
            }
            Reply::Kept => {
                "The user keeps control of the device for now. Go on without it, and don't ask \
                 again unless they bring it up."
            }
            Reply::Closed => {
                "The device closed while you waited for control of it. If you still need it, \
                 `chasm device open` starts it again."
            }
        }
    }
}

/// Tells agents what came of what they asked.
pub(super) type Teller = Box<dyn Fn(Ask, Reply) + Send + Sync>;

pub(super) fn teller(shared: Weak<Shared>) -> Teller {
    Box::new(move |ask, reply| {
        let shared = shared.clone();
        // The caller holds the devices' locks.
        thread::spawn(move || {
            if let Some(shared) = shared.upgrade()
                && let Err(e) = tell(&shared, &ask, reply)
            {
                eprintln!(
                    "chasmd: session {}: not told of its device: {e}",
                    ask.session
                );
            }
        });
    })
}

/// Prompts the agent, and forgets the request with that, so that it is
/// told once.
fn tell(shared: &Arc<Shared>, ask: &Ask, reply: Reply) -> Result<(), String> {
    let session: SessionId = (ask.session.parse()).map_err(|_| "not a session".to_owned())?;
    let config = shared.settings.config();
    let live = shared.engine().live(&ask.session).unwrap_or_default();
    let queued = {
        let mut db = shared.db();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        if !store::forget_ask(&tx, &ask.device, Some(&ask.session)).map_err(|e| e.to_string())? {
            return Ok(());
        }
        let queued = crate::command::queue_system_prompt(
            &tx,
            &config,
            &shared.paths,
            &live,
            now_ms(),
            crate::command::SystemPrompt {
                session,
                action_id: ActionId(ulid::Ulid::generate()),
                text: reply.text(),
                source: &PromptSource::Chasm {
                    reason: ChasmSource::Device {},
                },
                mode: SendMode::Steer,
            },
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        queued
    };
    shared.devices.changed();
    queued.map_err(|reason| format!("{reason:?}"))?;
    shared.poke(&ask.session);
    Ok(())
}

impl Core {
    /// Notes that the agent waits for control the user has.
    pub fn ask_control(
        &self,
        worktree: &WorktreeRef,
        actor: &Actor,
        why: &str,
    ) -> Result<DeviceReport, DeviceProblem> {
        let Actor::Agent { session, .. } = actor else {
            return Ok(report(
                DeviceOutcome::NotDone,
                "Only an agent asks for control. Yours needs no asking.",
                "",
            ));
        };
        if !self.enabled() {
            return Err(turned_off());
        }
        let Some((device, run)) = self.run_of(&worktree.path) else {
            return Err(self.why_not_ready(&worktree.path));
        };
        if run.state().is_some_and(|s| s.control != Some(Actor::User)) {
            return Ok(report(
                DeviceOutcome::Done,
                "The user doesn't have control of the device.",
                "Go ahead: look first",
            ));
        }
        let ask = Ask {
            device,
            session: session.clone(),
            why: why.to_owned(),
            asked_ms: now_ms(),
        };
        let other = store::ask(&self.db(), &ask).map_err(internal)?;
        if let Some(other) = other {
            return Ok(report(
                DeviceOutcome::NotInControl,
                format!(
                    "Agent {} of this worktree has asked already.",
                    other.session
                ),
                "Go on without the device",
            ));
        }
        self.changed();
        self.settle_asks();
        Ok(report(
            DeviceOutcome::Done,
            "Asked. The user sees it beside the device.",
            "End your turn now, or go on with work that needs no device. The answer comes as a \
             prompt: don't wait for it or poll",
        ))
    }

    /// The user keeps the control that was asked for.
    pub fn decline_ask(&self, worktree: &str) -> Result<String, DeviceProblem> {
        let device = store::of_worktree(&self.db(), worktree).map_err(internal)?;
        let id = device.ok_or_else(no_device)?.id;
        let asks = store::asks(&self.db()).map_err(internal)?;
        if let Some(ask) = asks.into_iter().find(|a| a.device == id) {
            self.answer(ask, Reply::Kept);
        }
        Ok(id)
    }

    /// Answers the agents whose wait for control is over: the user let go
    /// of it, or the device isn't there anymore.
    pub fn settle_asks(&self) {
        let over: Vec<(Ask, Reply)> = {
            let st = self.state();
            let db = self.db();
            let asks = store::asks(&db).unwrap_or_default();
            if asks.is_empty() {
                return;
            }
            let leases = store::leases(&db).unwrap_or_default();
            asks.into_iter()
                .filter_map(|ask| {
                    let Some(lease) = leases.iter().find(|l| l.device == ask.device) else {
                        return Some((ask, Reply::Closed));
                    };
                    if !st
                        .platforms
                        .get(&lease.platform)
                        .is_some_and(|p| p.recovered)
                    {
                        return None;
                    }
                    let run = st.live.get(&ask.device)?.run.as_ref()?;
                    let state = run.state()?;
                    let reply = match state.lapsed {
                        true => Reply::Left,
                        false => Reply::Given,
                    };
                    (state.control != Some(Actor::User)).then_some((ask, reply))
                })
                .collect()
        };
        for (ask, reply) in over {
            self.answer(ask, reply);
        }
    }

    fn answer(&self, ask: Ask, reply: Reply) {
        match self.teller.get() {
            Some(tell) => tell(ask, reply),
            None => {
                let _ = store::forget_ask(&self.db(), &ask.device, Some(&ask.session));
                self.changed();
            }
        }
    }
}
