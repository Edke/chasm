//! Prompts the user sent that the transcript doesn't show yet, without
//! GPUI.
//!
//! A prompt is known by its `Send`'s action ID from the moment it is sent:
//! chasmd queues it under that ID, its outbox row carries it, and the user
//! message it becomes has [`ItemId::for_action`] of it. A prompt that goes
//! out now, rather than waiting behind a turn, shows in the transcript as
//! the user message it will become, from the moment it is sent until that
//! message arrives: through chasmd's queue, its write and the wait for the
//! agent to echo it, which Claude does only with its first output. A
//! prompt that waits shows in `Live`'s queue instead, until it goes out. A
//! write whose delivery is uncertain shows from `Live`'s outbox, with
//! Resend and Discard.
//!
//! chasmd publishes an action's effect before its `Ack`, so once the `Send`
//! is acknowledged the prompt's absence from `Live` means it was written or
//! discarded, even if this client never saw it queued. A written prompt no
//! echo comes for is dropped once the turn it went into ends, or its run.
//! An echoed one is kept only until `Live` has the turn its echo names: the
//! one it started, or the running one it steered.
//! A prompt the user takes out of the queue, or whose uncertain write is
//! discarded or resent, is dropped then. So is one that waited for a
//! worktree and went back into the draft, as a move called off leaves it,
//! and one that a run left in the queue as it died ([`stranded`]).
//!
//! [`ItemId::for_action`]: chasm_model::ItemId::for_action

use std::collections::HashMap;

use chasm_model::{
    ActionId, Attachment, PromptSource, Request, RunOutcome, RunState, SessionId, TurnId,
    TurnState, WorkClock,
};
use chasm_protocol::{
    LiveSnapshot, OutboxRow, OutboxStatus, QueuedPrompt, SendMode, SessionStatus,
};

use crate::times::now_ms;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub id: ActionId,
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub mode: SendMode,
    /// Who sent it, when not the user.
    pub source: Option<PromptSource>,
    /// When this client sent it, or took it up from the queue, in
    /// milliseconds since the Unix epoch.
    pub sent_ms: i64,
    /// `Live` showed it, or chasmd acknowledged taking it.
    seen: bool,
    /// `Live` last showed its write as one to resend or discard: once
    /// that row goes, it was discarded or sent again as a new prompt.
    recovering: bool,
    /// It was in the queue while the session's worktree was being set up,
    /// and hasn't been written since. The setup leaves `Index` on its own,
    /// which can be before `Live` tells what became of the prompt.
    held: bool,
    /// `Live` had it in the queue.
    listed: bool,
    /// Written: `Live` showed it and no longer does. Holds the latest turn
    /// to start then, and whether it ran: once a turn started since, or
    /// the one running then, has ended, no echo is coming.
    out: Option<(Option<TurnId>, bool)>,
    /// Its session was made with it, and `Live` hasn't been read since.
    opens: bool,
}

/// What the transcript has of a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Echo {
    /// Not the user message it becomes.
    Missing,
    /// Not that message, and what was loaded starts after the prompt was
    /// sent: an echo may be on an older page.
    Unloaded,
    /// That message, of this turn.
    Shown(Option<TurnId>),
}

/// What decides, besides `Live`, whether a prompt goes out now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gate {
    /// The session's worktree is still being set up: prompts wait for it.
    pub held: bool,
    /// The agent takes no prompt while one of its requests is open
    /// ([`chasm_model::Harness::prompts_while_asking`]).
    pub asking_holds: bool,
    /// The `Index` says that a new run is starting for the session.
    pub starting: bool,
}

#[derive(Debug, Default)]
pub struct Prompts {
    sessions: HashMap<SessionId, Vec<Pending>>,
}

/// A write of a prompt that may not have reached the agent: offer Resend
/// and Discard.
pub fn needs_recovery(row: &OutboxRow) -> bool {
    row.kind == "user"
        && matches!(
            row.status,
            OutboxStatus::Uncertain | OutboxStatus::Failed | OutboxStatus::Unsent
        )
}

/// Whether the `Index` says that a run is starting where the last one ended.
pub fn starting(status: &SessionStatus) -> bool {
    matches!(status, SessionStatus::Ended { starting: true, .. })
}

/// Whether the session's run ended under the prompts in its queue: chasmd
/// starts a run for one sent after that, but leaves these to the user, who
/// can send them now. Chasm's own stops go on by themselves.
pub fn stranded(live: &LiveSnapshot, gate: Gate) -> bool {
    let RunState::Ended { at_ms, outcome, .. } = &live.state.run else {
        return false;
    };
    let goes_on = matches!(
        outcome,
        RunOutcome::Restarted {} | RunOutcome::IdleStopped {} | RunOutcome::Rewound { .. }
    );
    !gate.starting
        && !goes_on
        && !live.queued.is_empty()
        && live.queued.iter().all(|q| q.queued_ms < *at_ms)
}

/// Whether the queue stands still until the user acts on it.
pub fn waits_for_user(live: &LiveSnapshot, gate: Gate) -> bool {
    live.resume_blocked.is_some() || stranded(live, gate)
}

/// Whether a prompt sent as `mode` that nothing is ahead of goes out now,
/// rather than waiting in the queue. `in_flight`: another prompt is on its
/// way to start a turn.
fn goes_now(live: &LiveSnapshot, gate: Gate, mode: SendMode, in_flight: bool) -> bool {
    let blocked = gate.held
        || waits_for_user(live, gate)
        || (gate.asking_holds && !live.state.open_requests.is_empty())
        || live
            .state
            .open_requests
            .iter()
            .any(|r| matches!(r.req, Request::Unsupported { .. }));
    !blocked
        && match live.state.turn {
            TurnState::Running { .. } => mode == SendMode::Steer,
            TurnState::Idle {} => !in_flight,
        }
}

/// The queued prompt chasmd writes next once nothing holds the session, as
/// its scheduler picks it. None while that one waits for an edit of it.
fn next(live: &LiveSnapshot) -> Option<&QueuedPrompt> {
    let held = (live.edit.as_ref()).filter(|e| e.holds).map(|e| e.prompt);
    head(live).filter(|q| Some(q.action) != held)
}

/// The queued prompt whose turn it is: into a running turn only a steer,
/// the first one, and between turns the head of the queue.
fn head(live: &LiveSnapshot) -> Option<&QueuedPrompt> {
    match live.state.turn {
        TurnState::Running { .. } => live.queued.iter().find(|q| q.mode == SendMode::Steer),
        TurnState::Idle {} => live.queued.first(),
    }
}

impl Pending {
    /// How it is sent: as `Live` queues it, since Send now makes a queued
    /// prompt a steer.
    fn mode(&self, live: &LiveSnapshot) -> SendMode {
        self.queued(live).map_or(self.mode, |q| q.mode)
    }

    fn queued<'a>(&self, live: &'a LiveSnapshot) -> Option<&'a QueuedPrompt> {
        live.queued.iter().find(|q| q.action == self.id)
    }

    fn row<'a>(&self, live: &'a LiveSnapshot) -> Option<&'a OutboxRow> {
        live.outbox.iter().find(|r| r.action == Some(self.id))
    }

    /// Whether it waited for a worktree and is in the draft again instead, but
    /// for the review threads in it, which are in the changes panel.
    fn back_in_draft(&self, live: &LiveSnapshot) -> bool {
        self.held
            && self.queued(live).is_none()
            && (live.draft.text).contains(&chasm_model::review_prompt::own_message(&self.text))
            && (self.attachments.iter()).all(|a| live.draft.attachments.contains(a))
    }

    /// Whether the run ended since it was sent. One that ended before is
    /// resumed to take it.
    fn run_ended(&self, live: &LiveSnapshot) -> bool {
        matches!(live.state.run, RunState::Ended { at_ms, .. } if at_ms >= self.sent_ms)
    }

    /// Whether it was taken out of the queue without a run to write it to, as
    /// archiving the session does. The `Index` says that one is starting
    /// from before the prompt goes to it.
    fn taken_back(&self, live: &LiveSnapshot, gate: Gate) -> bool {
        self.listed
            && !gate.starting
            && self.queued(live).is_none()
            && self.row(live).is_none()
            && matches!(live.state.run, RunState::Ended { .. })
    }

    /// Notes how `live` has it, in the queue or being written. False if it
    /// hasn't.
    fn note(&mut self, live: &LiveSnapshot, gate: Gate) -> bool {
        let (queued, row) = (self.queued(live).is_some(), self.row(live));
        if !queued && row.is_none() {
            return false;
        }
        (self.recovering, self.held) = (
            row.is_some_and(needs_recovery),
            (self.held || gate.held) && row.is_none(),
        );
        self.seen = true;
        self.listed |= queued;
        self.out = None;
        true
    }

    /// On its way to the agent, or with it: being written, or written.
    fn going(&self, live: &LiveSnapshot) -> bool {
        match self.row(live) {
            Some(row) => !needs_recovery(row),
            None => {
                self.out.is_some() || (self.seen && !self.recovering && self.queued(live).is_none())
            }
        }
    }
}

impl Prompts {
    pub fn add(
        &mut self,
        session: SessionId,
        id: ActionId,
        text: String,
        attachments: Vec<Attachment>,
        mode: SendMode,
    ) {
        self.sessions.entry(session).or_default().push(Pending {
            id,
            text,
            attachments,
            mode,
            source: None,
            sent_ms: now_ms(),
            seen: false,
            recovering: false,
            held: false,
            listed: false,
            out: None,
            opens: false,
        });
    }

    /// Adds the prompt `session` was made with. chasmd queued it, under the
    /// ID of the action that made the session, before telling of either.
    pub fn opened(
        &mut self,
        session: SessionId,
        id: ActionId,
        text: String,
        attachments: Vec<Attachment>,
    ) {
        self.add(session, id, text, attachments, SendMode::Queue);
        for p in self.sessions.values_mut().flatten() {
            if p.id == id {
                (p.seen, p.opens) = (true, true);
            }
        }
    }

    /// The prompt `session` was made with, until its first `Live` tells
    /// what became of it.
    pub fn opening(&self, session: SessionId) -> Option<&Pending> {
        self.all(session).find(|p| p.opens)
    }

    /// Notes that chasmd took the prompt `id`: from now on `Live` shows it
    /// until it is written.
    pub fn taken(&mut self, id: ActionId) {
        for p in self.sessions.values_mut().flatten() {
            if p.id == id {
                p.seen = true;
            }
        }
    }

    /// Forgets a prompt chasmd didn't take.
    pub fn remove(&mut self, session: SessionId, id: ActionId) {
        if let Some(list) = self.sessions.get_mut(&session) {
            list.retain(|p| p.id != id);
        }
    }

    /// Brings the session's prompts up to date with its `Live` and
    /// transcript: takes up the prompt chasmd writes next once it goes out,
    /// wherever it was sent from, and drops those the transcript shows
    /// (`echo`) once `Live` has the turn they went into, those `Live`
    /// showed and no longer does once no echo is coming, and those
    /// discarded. It may run long after what it tells of, as for a chat
    /// that was out of view, so it goes by what `Live` and the transcript
    /// say now and not by having seen a turn run.
    pub fn reconcile(
        &mut self,
        session: SessionId,
        live: &LiveSnapshot,
        gate: Gate,
        echo: impl Fn(ActionId, i64) -> Echo,
    ) {
        let list = self.sessions.entry(session).or_default();
        if let Some(head) = next(live)
            && !list.iter().any(|p| p.id == head.action)
            && !matches!(echo(head.action, head.queued_ms), Echo::Shown(_))
            && goes_now(live, gate, head.mode, list.iter().any(|p| p.going(live)))
        {
            list.push(Pending {
                id: head.action,
                text: head.text.clone(),
                attachments: head.attachments.clone(),
                mode: head.mode,
                source: head.source.clone(),
                sent_ms: now_ms(),
                seen: true,
                recovering: false,
                held: gate.held,
                listed: false,
                out: None,
                opens: false,
            });
        }
        let idle = matches!(live.state.turn, TurnState::Idle {});
        list.retain_mut(|p| {
            p.opens = false;
            let echo = echo(p.id, p.sent_ms);
            if let Echo::Shown(turn) = echo {
                // The echo can arrive before `Live` reports the turn it
                // starts.
                return idle && turn > live.state.last_turn && !p.run_ended(live);
            }
            if p.note(live, gate) || !p.seen {
                return true;
            }
            if p.recovering || p.back_in_draft(live) || p.taken_back(live, gate) {
                return false;
            }
            let (last, ran) = *p.out.get_or_insert((live.state.last_turn, !idle));
            // An idle agent that wrote a page since has had its turn.
            let over = ran || echo == Echo::Unloaded || live.state.last_turn != last;
            // One the user sends now goes to the run that starts for it.
            !(idle && (over || p.run_ended(live) && !gate.starting))
        });
        if list.is_empty() {
            self.sessions.remove(&session);
        }
    }

    /// Notes how the session's `Live` has its prompts while its chat is out
    /// of view, which reconciles none: what `Live` lacks once the chat is
    /// opened may have failed and been retired rather than written.
    pub fn note(&mut self, session: SessionId, live: &LiveSnapshot, gate: Gate) {
        for p in self.sessions.get_mut(&session).into_iter().flatten() {
            p.note(live, gate);
        }
    }

    /// The sessions with prompts still followed.
    pub fn sessions(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.sessions.keys().copied()
    }

    /// Every prompt of the session still followed, in the order sent.
    pub fn all(&self, session: SessionId) -> impl Iterator<Item = &Pending> {
        self.sessions.get(&session).into_iter().flatten()
    }

    /// The session's prompts to show in the transcript, in the order sent:
    /// those on their way to the agent and those that go out as soon as
    /// chasmd gets to them, but not those that wait in the queue or need
    /// recovering.
    pub fn transcript(&self, session: SessionId, live: &LiveSnapshot, gate: Gate) -> Vec<&Pending> {
        let mut out = Vec::new();
        let mut in_flight = false;
        for p in self.all(session) {
            let shown = if p.going(live) {
                true
            } else if p.row(live).is_some() {
                false
            } else {
                // Queued, or about to be: it goes now only if chasmd picks
                // it next.
                let first = match p.queued(live) {
                    Some(_) => next(live).map(|q| q.action) == Some(p.id),
                    None => head(live).is_none(),
                };
                first && goes_now(live, gate, p.mode(live), in_flight)
            };
            if shown {
                in_flight = true;
                out.push(p);
            }
        }
        out
    }
}

/// The prompts that have their agent at work before the `Index` says so,
/// as the chat they are in shows it: from when each goes out until the
/// `Index` tells of the turn it started. A chat out of view reconciles no
/// prompts, so each is followed here only that far.
#[derive(Debug, Default)]
pub struct Underway {
    sessions: HashMap<SessionId, HashMap<ActionId, Way>>,
}

/// How far a prompt has come.
#[derive(Debug, Default)]
struct Way {
    /// The latest turn to start before it was written.
    before: Option<TurnId>,
    /// Whether that one ran when `Live` last had the prompt unwritten.
    ran: bool,
    /// Written, and whether that turn still ran then.
    written: Option<bool>,
    /// `Live` showed its write as one to resend or discard, or it in a
    /// queue that stood still.
    failed: bool,
    /// The `Index` tells the rest.
    told: bool,
}

impl Underway {
    /// Whether a prompt has `session` at work in the chat's word. `working`:
    /// the `Index` says that it works. `ends`: a prompt has done its part
    /// once written, as one that starts no turn.
    pub fn follow(
        &mut self,
        prompts: &Prompts,
        session: SessionId,
        live: Option<&LiveSnapshot>,
        gate: Gate,
        working: bool,
        ends: impl Fn(&Pending) -> bool,
    ) -> bool {
        let ways = self.sessions.entry(session).or_default();
        ways.retain(|id, _| prompts.all(session).any(|p| p.id == *id));
        let shown = live.map(|live| prompts.transcript(session, live, gate));
        let mut any = false;
        for p in prompts.all(session) {
            let new = !ways.contains_key(&p.id);
            let way = ways.entry(p.id).or_default();
            if way.told {
                continue;
            }
            let (Some(live), Some(shown)) = (live, &shown) else {
                any |= p.opens && !gate.held;
                continue;
            };
            let queued = p.queued(live).is_some();
            if queued || p.row(live).is_some() {
                way.failed = match queued {
                    true => waits_for_user(live, gate),
                    false => p.row(live).is_some_and(needs_recovery),
                };
            } else if way.failed && !gate.starting {
                // Discarded, taken back, or sent again as another prompt.
                way.told = true;
                continue;
            }
            let (turn, runs) = match live.state.turn {
                TurnState::Running { turn, .. } => (Some(turn), true),
                TurnState::Idle {} => (live.state.last_turn, false),
            };
            let written = p.going(live) && p.row(live).is_none();
            // The session a prompt opens had no turn before it.
            if !written || (new && !p.opens) {
                (way.before, way.ran) = (turn, runs);
            }
            let started = turn > way.before;
            if written {
                let into = *way.written.get_or_insert(runs && !started);
                way.told = match runs {
                    true => started && working,
                    false => {
                        let steered = into || (way.ran && p.mode == SendMode::Steer);
                        started || steered || p.run_ended(live) && !gate.starting || ends(p)
                    }
                };
            }
            if way.told {
                continue;
            }
            let at_work = match live.state.turn {
                TurnState::Running { work, .. } => matches!(work, WorkClock::Running { .. }),
                TurnState::Idle {} => true,
            };
            any |= at_work && (started || shown.iter().any(|s| s.id == p.id));
        }
        if ways.is_empty() {
            self.sessions.remove(&session);
        }
        any
    }

    /// Forgets the sessions without prompts.
    pub fn retain(&mut self, prompts: &Prompts) {
        self.sessions
            .retain(|s, _| prompts.all(*s).next().is_some());
    }
}

#[cfg(test)]
mod tests {
    use chasm_model::{LiveState, RunSeq, TurnCause};
    use chasm_protocol::{Draft, DraftRev, QueuedPrompt};

    use super::*;

    fn session() -> SessionId {
        "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap()
    }

    fn live() -> LiveSnapshot {
        LiveSnapshot {
            usage: None,
            pace: None,
            state: LiveState::default(),
            draft: Draft {
                attachments: Vec::new(),
                rev: DraftRev(0),
                text: String::new(),
            },
            queued: Vec::new(),
            edit: None,
            stash: Vec::new(),
            outbox: Vec::new(),
            resume_blocked: None,
            wakeups: Vec::new(),
            ci_notices: Vec::new(),
            watches: Vec::new(),
            findings: Vec::new(),
            automations: Vec::new(),
            findings_older: false,
            speed: Default::default(),
            secret: None,
            mcp: Vec::new(),
            catalog: None,
        }
    }

    fn turn(n: u32) -> TurnId {
        TurnId { run: RunSeq(1), n }
    }

    fn running(l: &mut LiveSnapshot, n: u32) {
        l.state.turn = TurnState::Running {
            turn: turn(n),
            cause: TurnCause::Prompt {
                action: None,
                message: None,
            },
            since_ms: 0,
            work: chasm_model::WorkClock::start(0),
        };
    }

    fn ended(l: &mut LiveSnapshot, n: u32) {
        l.state.turn = TurnState::Idle {};
        l.state.last_turn = Some(turn(n));
    }

    fn queued(id: ActionId) -> QueuedPrompt {
        QueuedPrompt {
            source: None,
            editable: true,
            attachments: Vec::new(),
            action: id,
            text: "t".into(),
            mode: SendMode::Queue,
            queued_ms: 0,
        }
    }

    fn row(id: ActionId, status: OutboxStatus) -> OutboxRow {
        OutboxRow {
            attachments: Vec::new(),
            intent_id: format!("dispatch:{id}"),
            kind: "user".into(),
            status,
            created_ms: 0,
            text: Some("t".into()),
            action: Some(id),
        }
    }

    const GATE: Gate = Gate {
        held: false,
        asking_holds: false,
        starting: false,
    };

    fn add(p: &mut Prompts, mode: SendMode) -> ActionId {
        let id = chasm_client::new_action_id();
        p.add(session(), id, "t".into(), Vec::new(), mode);
        id
    }

    /// Reconciles with the transcript showing `id` as of turn `n`.
    fn echoed(p: &mut Prompts, l: &LiveSnapshot, id: ActionId, n: u32) {
        p.reconcile(session(), l, GATE, |a, _| match a == id {
            true => Echo::Shown(Some(turn(n))),
            false => Echo::Missing,
        });
    }

    /// Reconciles, then gives the prompts the transcript shows.
    fn step(p: &mut Prompts, l: &LiveSnapshot) -> Vec<ActionId> {
        p.reconcile(session(), l, GATE, |_, _| Echo::Missing);
        p.transcript(session(), l, GATE)
            .iter()
            .map(|p| p.id)
            .collect()
    }

    /// The queue waits for an edit of its first prompt, unless it was
    /// abandoned; a prompt before the edited one goes as usual.
    #[test]
    fn a_prompt_being_edited_does_not_go() {
        for (edited, holds, goes) in [(0, true, None), (0, false, Some(0)), (1, true, Some(0))] {
            let mut p = Prompts::default();
            let mut l = live();
            let ids = [(); 2].map(|_| add(&mut p, SendMode::Queue));
            l.queued = ids.map(queued).to_vec();
            l.edit = Some(chasm_protocol::QueuedEdit {
                id: chasm_client::new_action_id(),
                prompt: ids[edited],
                draft: l.draft.clone(),
                holds,
            });
            let shown = step(&mut p, &l);
            assert_eq!(
                shown,
                goes.map(|n: usize| ids[n]).into_iter().collect::<Vec<_>>()
            );
        }
    }

    /// A prompt held for a worktree that is in the draft again was never
    /// sent; one that goes out once the worktree is ready was.
    #[test]
    fn a_held_prompt_put_back_in_the_draft_is_not_on_its_way() {
        let held = Gate { held: true, ..GATE };
        // The setup can be seen to end before the queue changes.
        for (back, ends_first) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut p = Prompts::default();
            let id = add(&mut p, SendMode::Queue);
            let mut l = live();
            l.queued.push(queued(id));
            p.reconcile(session(), &l, held, |_, _| Echo::Missing);
            assert!(p.transcript(session(), &l, held).is_empty());
            if ends_first {
                p.reconcile(session(), &l, GATE, |_, _| Echo::Missing);
            }
            l.queued.clear();
            if back {
                l.draft.text = "t\n\nwritten since".into();
            }
            let shown: &[ActionId] = if back { &[] } else { &[id] };
            assert_eq!(step(&mut p, &l), shown);
        }
    }

    /// A prompt sent to an idle session shows in the transcript at every
    /// step from the moment it is sent until its echo replaces it, never
    /// in the queue.
    #[test]
    fn a_prompt_to_an_idle_session_shows_until_it_is_echoed() {
        let mut p = Prompts::default();
        let id = add(&mut p, SendMode::Queue);
        let mut l = live();
        assert_eq!(step(&mut p, &l), [id], "sent, not yet in Live");

        l.queued.push(queued(id));
        assert_eq!(step(&mut p, &l), [id], "queued, about to go out");

        l.queued.clear();
        l.outbox.push(row(id, OutboxStatus::Pending));
        assert_eq!(step(&mut p, &l), [id], "being written");

        l.outbox.clear();
        assert_eq!(step(&mut p, &l), [id], "written, no turn yet");

        running(&mut l, 1);
        assert_eq!(step(&mut p, &l), [id], "its turn runs, no echo yet");

        echoed(&mut p, &l, id, 1);
        assert!(p.sessions.is_empty(), "echoed");

        // Echoed before `Live` reports the turn it starts: it stays until
        // then, so the session doesn't look idle in between.
        let mut l = live();
        let id = add(&mut p, SendMode::Queue);
        p.taken(id);
        assert_eq!(step(&mut p, &l), [id]);
        echoed(&mut p, &l, id, 1);
        assert_eq!(p.transcript(session(), &l, GATE).len(), 1, "still idle");
        running(&mut l, 1);
        echoed(&mut p, &l, id, 1);
        assert!(p.sessions.is_empty(), "its turn runs");
    }

    /// A steer first reconciled after its turn ended, as in a chat that was
    /// out of view meanwhile, is over with that turn, and the next prompt
    /// goes out now.
    #[test]
    fn a_steer_echoed_out_of_view_is_over_with_its_turn() {
        let mut p = Prompts::default();
        let mut l = live();
        running(&mut l, 1);
        l.state.last_turn = Some(turn(1));
        let steer = add(&mut p, SendMode::Steer);
        p.taken(steer);
        assert_eq!(step(&mut p, &l), [steer], "written into the turn");

        // The echo can also arrive together with the turn's end, as when the
        // turn waited on the user.
        ended(&mut l, 1);
        echoed(&mut p, &l, steer, 1);
        assert!(p.sessions.is_empty(), "its turn is over");
        let next = add(&mut p, SendMode::Queue);
        assert_eq!(step(&mut p, &l), [next]);

        // The same with the steer never reconciled before.
        let mut p = Prompts::default();
        let steer = add(&mut p, SendMode::Steer);
        p.taken(steer);
        echoed(&mut p, &l, steer, 1);
        assert!(p.sessions.is_empty());

        // Its echo is on an older page than those loaded.
        let mut p = Prompts::default();
        let steer = add(&mut p, SendMode::Steer);
        p.taken(steer);
        p.reconcile(session(), &l, GATE, |_, _| Echo::Unloaded);
        assert!(p.sessions.is_empty());
    }

    /// A steer that arrives as the turn ends starts one of its own: it
    /// stays, echoed or not, until `Live` has that turn.
    #[test]
    fn a_steer_that_misses_its_turn_waits_for_its_own() {
        let mut p = Prompts::default();
        let mut l = live();
        running(&mut l, 1);
        l.state.last_turn = Some(turn(1));
        let steer = add(&mut p, SendMode::Steer);
        l.queued.push(QueuedPrompt {
            source: None,
            editable: true,
            mode: SendMode::Steer,
            ..queued(steer)
        });
        assert_eq!(step(&mut p, &l), [steer]);
        ended(&mut l, 1);
        assert_eq!(step(&mut p, &l), [steer], "the turn ended first");
        l.queued.clear();
        assert_eq!(step(&mut p, &l), [steer], "written");
        echoed(&mut p, &l, steer, 2);
        assert_eq!(p.transcript(session(), &l, GATE).len(), 1, "still idle");
        running(&mut l, 2);
        l.state.last_turn = Some(turn(2));
        echoed(&mut p, &l, steer, 2);
        assert!(p.sessions.is_empty(), "its turn runs");
    }

    /// The turn it went into ended, or its run did, without the agent
    /// echoing it, as when the echo is outside the loaded transcript.
    #[test]
    fn a_written_prompt_is_dropped_once_its_turn_ends_without_an_echo() {
        let mut p = Prompts::default();
        let id = add(&mut p, SendMode::Queue);
        p.taken(id);
        let mut l = live();
        assert_eq!(step(&mut p, &l), [id], "taken and written");
        running(&mut l, 1);
        assert_eq!(step(&mut p, &l), [id]);
        ended(&mut l, 1);
        assert!(step(&mut p, &l).is_empty());
        assert!(p.sessions.is_empty());

        let id = add(&mut p, SendMode::Queue);
        p.taken(id);
        assert_eq!(step(&mut p, &l), [id]);
        l.state.run = RunState::Ended {
            run: RunSeq(1),
            outcome: chasm_model::RunOutcome::Exited {
                status: Some(1),
                signal: None,
            },
            at_ms: i64::MAX,
            cut_turn: None,
            cut_tasks: false,
        };
        assert!(step(&mut p, &l).is_empty());

        // Written into a run that had ended, to resume it: it waits for
        // the resumed run's turn.
        let id = add(&mut p, SendMode::Queue);
        p.taken(id);
        let RunState::Ended { at_ms, .. } = &mut l.state.run else {
            unreachable!()
        };
        *at_ms = 0;
        assert_eq!(step(&mut p, &l), [id]);

        // First seen written as its turn ran: that turn's end drops it.
        let mut p = Prompts::default();
        let mut l = live();
        let id = add(&mut p, SendMode::Queue);
        p.taken(id);
        running(&mut l, 1);
        l.state.last_turn = Some(turn(1));
        assert_eq!(step(&mut p, &l), [id]);
        ended(&mut l, 1);
        assert!(step(&mut p, &l).is_empty());
    }

    /// A prompt sent while a turn runs waits in the queue, out of the
    /// transcript, and moves into it once the turn ends.
    #[test]
    fn a_prompt_behind_a_running_turn_waits_in_the_queue() {
        let mut p = Prompts::default();
        let mut l = live();
        running(&mut l, 1);
        let id = add(&mut p, SendMode::Queue);
        assert!(step(&mut p, &l).is_empty(), "sent behind the turn");
        l.queued.push(queued(id));
        assert!(step(&mut p, &l).is_empty(), "waits in the queue");
        ended(&mut l, 1);
        assert_eq!(step(&mut p, &l), [id], "goes out as the turn ends");

        // A steer goes into the running turn.
        let mut p = Prompts::default();
        let mut l = live();
        running(&mut l, 1);
        let steer = add(&mut p, SendMode::Steer);
        assert_eq!(step(&mut p, &l), [steer]);

        // chasmd takes a steer into the turn past prompts that wait for it.
        let mut p = Prompts::default();
        let mut l = live();
        running(&mut l, 1);
        let waits = add(&mut p, SendMode::Queue);
        let steer = add(&mut p, SendMode::Steer);
        l.queued.push(queued(waits));
        assert_eq!(step(&mut p, &l), [steer], "sent past the queued one");
        l.queued.push(QueuedPrompt {
            source: None,
            editable: true,
            mode: SendMode::Steer,
            ..queued(steer)
        });
        assert_eq!(step(&mut p, &l), [steer], "queued past it");

        // Send now makes a queued prompt a steer.
        let mut p = Prompts::default();
        let mut l = live();
        running(&mut l, 1);
        let id = add(&mut p, SendMode::Queue);
        l.queued.push(queued(id));
        assert!(step(&mut p, &l).is_empty());
        l.queued[0].mode = SendMode::Steer;
        assert_eq!(step(&mut p, &l), [id]);
    }

    /// Another prompt sent before the first started its turn waits for
    /// that turn.
    #[test]
    fn a_second_prompt_waits_for_the_first() {
        let mut p = Prompts::default();
        let mut l = live();
        let first = add(&mut p, SendMode::Queue);
        let second = add(&mut p, SendMode::Queue);
        assert_eq!(step(&mut p, &l), [first]);
        l.queued = vec![queued(first), queued(second)];
        assert_eq!(step(&mut p, &l), [first]);
        l.queued = vec![queued(second)];
        l.outbox.push(row(first, OutboxStatus::Pending));
        assert_eq!(step(&mut p, &l), [first], "the second waits");
        l.outbox.clear();
        assert_eq!(step(&mut p, &l), [first], "the first is written");
    }

    fn killed(at_ms: i64) -> RunState {
        RunState::Ended {
            run: RunSeq(1),
            outcome: RunOutcome::Exited {
                status: None,
                signal: Some(9),
            },
            at_ms,
            cut_turn: None,
            cut_tasks: false,
        }
    }

    const STARTING: Gate = Gate {
        starting: true,
        ..GATE
    };

    /// chasmd leaves what a run left in the queue as it died to the user,
    /// until they send it now or write another prompt.
    #[test]
    fn a_prompt_behind_a_turn_waits_when_its_agent_dies() {
        for ours in [true, false] {
            let (mut u, mut p, mut l) = (Underway::default(), Prompts::default(), live());
            running(&mut l, 1);
            l.state.last_turn = Some(turn(1));
            let id = match ours {
                true => add(&mut p, SendMode::Queue),
                false => chasm_client::new_action_id(),
            };
            l.queued.push(queued(id));
            assert!(step(&mut p, &l).is_empty());
            ended(&mut l, 1);
            l.state.run = killed(i64::MAX);
            assert!(step(&mut p, &l).is_empty(), "nothing sends it");
            assert!(!follow(&mut u, &p, &l, false));

            // Sent now, a run starts for it.
            p.reconcile(session(), &l, STARTING, |_, _| Echo::Missing);
            assert_eq!(p.transcript(session(), &l, STARTING).len(), 1);
            l.queued.clear();
            p.reconcile(session(), &l, STARTING, |_, _| Echo::Missing);
            assert_eq!(p.transcript(session(), &l, STARTING).len(), 1, "written");
        }

        // One sent since has a run started for both.
        let (mut p, mut l) = (Prompts::default(), live());
        l.state.run = killed(1);
        let ids = [(); 2].map(|_| chasm_client::new_action_id());
        l.queued = ids.map(queued).to_vec();
        l.queued[1].queued_ms = 2;
        assert_eq!(step(&mut p, &l), [ids[0]]);

        // Chasm restarts an agent it stopped for that.
        l.queued.pop();
        let RunState::Ended { outcome, .. } = &mut l.state.run else {
            unreachable!()
        };
        *outcome = RunOutcome::Restarted {};
        assert_eq!(step(&mut p, &l), [ids[0]]);
    }

    /// Archiving the session empties its queue.
    #[test]
    fn a_prompt_taken_out_of_a_dead_agent_s_queue_is_not_on_its_way() {
        for blocked in [true, false] {
            let (mut u, mut p, mut l) = (Underway::default(), Prompts::default(), live());
            // Sent after the end, so a run could have taken it.
            l.state.run = killed(if blocked { 0 } else { i64::MAX });
            let id = add(&mut p, SendMode::Queue);
            l.queued.push(QueuedPrompt {
                queued_ms: 1,
                ..queued(id)
            });
            l.resume_blocked = blocked.then(|| "changed".into());
            assert!(step(&mut p, &l).is_empty());
            assert!(!follow(&mut u, &p, &l, false));
            l.queued.clear();
            // Out of view, only the sidebar follows it.
            assert!(!follow(&mut u, &p, &l, false));
            assert!(step(&mut p, &l).is_empty());
            assert!(p.sessions.is_empty());
        }

        // The chat left as it went out, before the resume was blocked.
        let (mut p, mut l) = (Prompts::default(), live());
        l.state.run = killed(0);
        let id = add(&mut p, SendMode::Queue);
        l.queued.push(QueuedPrompt {
            queued_ms: 1,
            ..queued(id)
        });
        assert_eq!(step(&mut p, &l), [id]);
        l.resume_blocked = Some("changed".into());
        l.queued.clear();
        assert!(step(&mut p, &l).is_empty());
        assert!(p.sessions.is_empty());
    }

    #[test]
    fn an_uncertain_write_shows_for_recovery_instead() {
        let mut p = Prompts::default();
        let id = add(&mut p, SendMode::Queue);
        let mut l = live();
        l.outbox.push(row(id, OutboxStatus::Uncertain));
        assert!(step(&mut p, &l).is_empty());
        assert!(needs_recovery(&l.outbox[0]));

        // Discarded: the row is retired and the prompt forgotten.
        l.outbox.clear();
        assert!(step(&mut p, &l).is_empty());
        assert!(p.sessions.is_empty());
    }

    fn follow(u: &mut Underway, p: &Prompts, l: &LiveSnapshot, working: bool) -> bool {
        u.follow(p, session(), Some(l), GATE, working, |_| false)
    }

    /// From the send until the `Index` tells of the turn, whichever of it
    /// and `Live` comes first, and not once the turn is over.
    #[test]
    fn a_prompt_is_underway_until_the_index_tells_of_its_turn() {
        let id = "01JEB6Q8Z3M4N5P6Q7R8S9T0VX".parse::<ActionId>().unwrap();
        let (mut u, mut p, mut l) = (Underway::default(), Prompts::default(), live());
        ended(&mut l, 1);
        assert!(!follow(&mut u, &p, &l, false));
        p.add(session(), id, "t".into(), vec![], SendMode::Queue);
        assert!(follow(&mut u, &p, &l, false));
        l.queued.push(queued(id));
        p.taken(id);
        assert!(follow(&mut u, &p, &l, false));
        l.queued.clear();
        assert!(follow(&mut u, &p, &l, false), "written");
        running(&mut l, 2);
        assert!(follow(&mut u, &p, &l, false), "the Index is late");
        follow(&mut u, &p, &l, true);
        ended(&mut l, 2);
        // The chat may not have dropped the prompt yet, or be closed.
        assert!(!follow(&mut u, &p, &l, false));
    }

    #[test]
    fn a_prompt_that_waits_is_not_underway() {
        let id = "01JEB6Q8Z3M4N5P6Q7R8S9T0VX".parse::<ActionId>().unwrap();
        let (mut u, mut p, mut l) = (Underway::default(), Prompts::default(), live());
        running(&mut l, 1);
        p.add(session(), id, "t".into(), vec![], SendMode::Queue);
        l.queued.push(queued(id));
        p.taken(id);
        // Behind the running turn, which the `Index` tells of.
        assert!(!follow(&mut u, &p, &l, true));
        ended(&mut l, 1);
        let held = Gate { held: true, ..GATE };
        assert!(!u.follow(&p, session(), Some(&l), held, false, |_| false));
        // Its turn to go.
        assert!(follow(&mut u, &p, &l, false));
        l.queued.clear();
        assert!(follow(&mut u, &p, &l, false));
        // Its run ended without a turn.
        l.state.run = RunState::Ended {
            run: RunSeq(1),
            outcome: chasm_model::RunOutcome::Exited {
                status: Some(1),
                signal: None,
            },
            at_ms: i64::MAX,
            cut_turn: None,
            cut_tasks: false,
        };
        assert!(!follow(&mut u, &p, &l, false));
    }

    #[test]
    fn a_steered_prompt_ends_with_the_turn_it_went_into() {
        let id = "01JEB6Q8Z3M4N5P6Q7R8S9T0VX".parse::<ActionId>().unwrap();
        let (mut u, mut p, mut l) = (Underway::default(), Prompts::default(), live());
        running(&mut l, 1);
        p.add(session(), id, "t".into(), vec![], SendMode::Steer);
        follow(&mut u, &p, &l, true);
        p.taken(id);
        follow(&mut u, &p, &l, true);
        ended(&mut l, 1);
        assert!(!follow(&mut u, &p, &l, false));
    }

    #[test]
    fn the_prompt_a_session_was_made_with_is_underway_unless_held() {
        let id = "01JEB6Q8Z3M4N5P6Q7R8S9T0VX".parse::<ActionId>().unwrap();
        let (mut u, mut p, mut l) = (Underway::default(), Prompts::default(), live());
        p.opened(session(), id, "t".into(), vec![]);
        let held = Gate { held: true, ..GATE };
        assert!(!u.follow(&p, session(), None, held, false, |_| false));
        assert!(u.follow(&p, session(), None, GATE, false, |_| false));
        assert!(follow(&mut u, &p, &l, false));
        // Its first turn came and went before `Live` was read.
        ended(&mut l, 1);
        assert!(!follow(&mut u, &p, &l, false));
    }
}
