//! Waiting until agents stop needing time: their turn ended, they wait on
//! the user, or their run failed.
//!
//! A wait fenced to a prompt (`send --wait`) waits for the turn that
//! prompt's own user message belongs to, however many prompts were queued
//! before it; an unfenced one for the agent to be idle with nothing
//! queued or on its way.
//!
//! An agent that waits (CHASM_SESSION) also stops waiting once another
//! agent's message, or chasm's report on another agent's turn, reaches its
//! own session ([`Inbox`]): steered into its turn, the agent reads it as
//! soon as the command returns, so the wait returns at once instead of
//! holding the agent from it.

use std::cell::Cell;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::Result;
use chasm_client::{TopicHandle, View};
use chasm_model::{
    ActionId, ChasmSource, ItemBody, PromptSource, RunOutcome, RunSeq, RunState, ScopeId,
    SessionId, TurnId, TurnOutcome, TurnState,
};
use chasm_protocol::{
    AttentionReason, Key, LiveSnapshot, OutboxStatus, Row, SessionStatus, SessionSummary,
    TimelinePos, Topic,
};

use super::Ctx;
use super::address::{Agent, Agents};
use super::digest::State;
use crate::chasmd::Chasmd;
use chasm_core::clock::now_ms;

/// The exit code of a wait a message to the waiting agent ended.
pub const MESSAGE_EXIT: u8 = 6;

/// How many of a session's newest rows to follow to see a message reach it.
/// A reconnect replaces the rows followed with a new snapshot, so one that
/// arrived before it must not be buried by the few that came since.
const TAIL: u32 = 64;

/// The waiting agent's own session, watched for what reaches it from
/// other agents.
pub struct Inbox {
    timeline: TopicHandle,
    /// The newest item as the first snapshot showed it, once it arrived:
    /// only later ones reached it during the wait.
    seen: Option<Option<TimelinePos>>,
}

/// What reached the waiting agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrived {
    /// A message from the agent of this session.
    Message(SessionId),
    /// chasm's report on a turn of the agent of this session.
    Report(SessionId),
}

impl Inbox {
    /// Starts following the session `me`.
    pub fn follow(chasmd: &mut Chasmd<'_>, me: SessionId) -> Self {
        Self {
            timeline: chasmd.follow(Topic::Timeline {
                session: me,
                scope: ScopeId::Main {},
                tail: TAIL,
            }),
            seen: None,
        }
    }

    /// The first message or report that reached the session since its
    /// first snapshot, but for reports on the agents of `waited`, whose
    /// wait tells their end itself.
    fn arrived(&mut self, chasmd: &Chasmd<'_>, waited: &[Watch]) -> Option<Arrived> {
        let Some(View::Timeline(timeline)) = chasmd.view(self.timeline) else {
            return None;
        };
        let Some(seen) = self.seen else {
            self.seen = Some(timeline.rows.keys().next_back().copied());
            return None;
        };
        timeline
            .rows
            .iter()
            .filter(|(pos, _)| seen.is_none_or(|seen| **pos > seen))
            .find_map(|(_, row)| match &row.item.body {
                ItemBody::UserMessage {
                    source: Some(source),
                    ..
                } => arrival(source, waited),
                _ => None,
            })
    }
}

/// Messages always interrupt a wait. Reports only interrupt it for
/// agents whose outcomes the wait itself won't report.
fn arrival(source: &PromptSource, waited: &[Watch]) -> Option<Arrived> {
    match source {
        PromptSource::Agent { session, .. } => Some(Arrived::Message(*session)),
        PromptSource::Chasm {
            reason: ChasmSource::Report { session, .. },
        } if !waited.iter().any(|w| w.session == *session) => Some(Arrived::Report(*session)),
        PromptSource::Chasm { .. } => None,
    }
}

/// The line a wait that `arrived` ended prints.
pub fn arrived_line(agents: &Agents, arrived: Arrived) -> String {
    match arrived {
        Arrived::Message(from) => format!(
            "stopped waiting: a message from agent {} reached you; it follows this output",
            agents.name(from)
        ),
        Arrived::Report(on) => format!(
            "stopped waiting: chasm's report on agent {} reached you; it follows this output",
            agents.name(on)
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    Done,
    NeedsYou,
    Failed,
    Timeout,
}

impl Outcome {
    pub fn exit_code(self) -> ExitCode {
        ExitCode::from(match self {
            Self::Done => 0,
            Self::NeedsYou => 3,
            Self::Failed => 4,
            Self::Timeout => 5,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::NeedsYou => "needs-you",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
        }
    }
}

/// One agent waited on.
pub struct Watch {
    session: SessionId,
    live: TopicHandle,
    index: TopicHandle,
    fence: Option<Fence>,
    /// The run whose failure the agent was in before the prompt went,
    /// which says nothing of the prompt; a later run's failure does.
    failed_run: Option<RunSeq>,
    /// The latest run, if it had ended before the prompt went: the prompt
    /// goes to a later one.
    ended_run: Option<RunSeq>,
}

/// The prompt whose user message identifies the turn to wait for.
struct Fence {
    action: ActionId,
    timeline: TopicHandle,
    /// The message's turn as last seen: the snapshot a reconnect brings may
    /// no longer reach back to it.
    seen: Cell<Option<Option<TurnId>>>,
}

impl Watch {
    /// Follows a prompt before sending it. A fast turn's rows may bury it
    /// before the first snapshot arrives.
    pub fn follow_send(chasmd: &mut Chasmd<'_>, session: SessionId, action: ActionId) -> Self {
        Self::follow_prompt(chasmd, session, action, TAIL)
    }

    /// A new session's prompt may have been delivered already: read its
    /// timeline as far back as chasmd sends.
    pub fn follow_new(chasmd: &mut Chasmd<'_>, session: SessionId, action: ActionId) -> Self {
        Self::follow_prompt(chasmd, session, action, u32::MAX)
    }

    fn follow_prompt(
        chasmd: &mut Chasmd<'_>,
        session: SessionId,
        action: ActionId,
        tail: u32,
    ) -> Self {
        Self {
            session,
            live: chasmd.follow(Topic::Live { session }),
            fence: Some(Fence {
                action,
                timeline: chasmd.follow(Topic::Timeline {
                    session,
                    scope: ScopeId::Main {},
                    tail,
                }),
                seen: Cell::new(None),
            }),
            index: chasmd.follow(Topic::Index {}),
            failed_run: None,
            ended_run: None,
        }
    }

    /// Sets the agent as it was before the prompt goes, by `live`.
    pub fn after(mut self, live: &LiveSnapshot) -> Self {
        self.ended_run = ended_run(live);
        self
    }

    /// Ignores the failure the agent is in already, in [`Self::started`].
    pub fn after_failure(mut self, live: &LiveSnapshot) -> Self {
        self.failed_run = ended_run(live);
        self
    }

    fn snapshots<'a>(
        &self,
        chasmd: &'a Chasmd<'_>,
    ) -> Option<(&'a SessionSummary, &'a LiveSnapshot)> {
        let View::Live(Some(live)) = chasmd.view(self.live)? else {
            return None;
        };
        let summary = session_summary(chasmd.view(self.index)?, self.session)?;
        Some((summary, live))
    }

    /// Whether the fenced prompt's turn has started: `Ok` once its user
    /// message is in the timeline, `Err` with why when it can't.
    fn started(&self, chasmd: &Chasmd<'_>) -> Option<Result<(), String>> {
        let fence = self.fence.as_ref()?;
        let (summary, live) = self.snapshots(chasmd)?;
        let View::Timeline(timeline) = chasmd.view(fence.timeline)? else {
            return None;
        };
        let delivered = fence.turn(timeline).is_some();
        if !delivered && signed_out(live, self.ended_run) {
            return Some(Err("it is signed out".to_owned()));
        }
        start_outcome(summary, live, fence.action, delivered, self.failed_run)
    }

    /// How the wait ended, if it has.
    fn outcome(&self, chasmd: &Chasmd<'_>) -> Option<Outcome> {
        let (summary, live) = self.snapshots(chasmd)?;
        let Some(fence) = &self.fence else {
            return idle_outcome(summary, live);
        };
        let View::Timeline(timeline) = chasmd.view(fence.timeline)? else {
            return None;
        };
        let turn = fence.turn(timeline);
        if turn.is_none() && signed_out(live, self.ended_run) {
            return Some(Outcome::NeedsYou);
        }
        fenced_outcome(summary, live, fence.action, turn)
    }
}

impl Fence {
    fn turn(&self, timeline: &chasm_client::TimelineView) -> Option<Option<TurnId>> {
        let shown = timeline.rows.values().find_map(|r| match &r.item.body {
            ItemBody::UserMessage {
                action: Some(a), ..
            } if *a == self.action => Some(r.item.turn),
            _ => None,
        });
        if shown.is_some() {
            self.seen.set(shown);
        }
        self.seen.get()
    }
}

fn session_summary(index: &View, id: SessionId) -> Option<&SessionSummary> {
    let View::Index(rows) = index else {
        return None;
    };
    match rows.get(&Key::Session { id })? {
        Row::Session(summary) => Some(summary),
        _ => None,
    }
}

/// The agent's state, by `live` where the index may lag it: a request
/// `live` no longer holds doesn't need the user.
fn state(summary: &SessionSummary, live: &LiveSnapshot) -> State {
    let state = State::of_summary(summary);
    if state != State::NeedsYou
        || !live.state.open_requests.is_empty()
        || !live.open_pending_questions().is_empty()
    {
        return state;
    }
    let for_request = matches!(summary.status, SessionStatus::Blocked {})
        || summary.effective_attention.as_ref().is_some_and(|a| {
            matches!(
                a.reason,
                AttentionReason::Approval { .. }
                    | AttentionReason::Secret {}
                    | AttentionReason::Question {}
            )
        });
    match (for_request, &live.state.turn) {
        (false, _) => state,
        (true, TurnState::Running { .. }) => State::Working,
        (true, TurnState::Idle {}) => State::Idle,
    }
}

/// An unfenced wait's outcome: idle with nothing queued or on its way,
/// waiting on the user, or failed.
fn idle_outcome(summary: &SessionSummary, live: &LiveSnapshot) -> Option<Outcome> {
    if live.secret.is_some() || !live.state.open_requests.is_empty() {
        return Some(Outcome::NeedsYou);
    }
    let pending = live
        .outbox
        .iter()
        .any(|o| o.text.is_some() && o.status == OutboxStatus::Pending);
    let running = matches!(live.state.turn, TurnState::Running { .. });
    match state(summary, live) {
        State::Failed => Some(Outcome::Failed),
        State::NeedsYou => Some(Outcome::NeedsYou),
        State::Working => None,
        State::Idle | State::Archived if running || pending || !live.queued.is_empty() => None,
        State::Idle | State::Archived => Some(Outcome::Done),
    }
}

fn delivery_failed(live: &LiveSnapshot, action: ActionId) -> bool {
    live.outbox.iter().any(|o| {
        o.action == Some(action)
            && matches!(
                o.status,
                OutboxStatus::Failed | OutboxStatus::Unsent | OutboxStatus::Uncertain
            )
    })
}

/// A fenced wait's outcome: the prompt `action` sent has run its turn,
/// failed to go, or the agent waits on the user. `turn` is the turn of
/// the prompt's user message, once it is seen: `Some(None)` if it has
/// none.
fn fenced_outcome(
    summary: &SessionSummary,
    live: &LiveSnapshot,
    action: ActionId,
    turn: Option<Option<TurnId>>,
) -> Option<Outcome> {
    if delivery_failed(live, action) {
        return Some(Outcome::Failed);
    }
    if live.secret.is_some() || !live.state.open_requests.is_empty() {
        return Some(Outcome::NeedsYou);
    }
    if state(summary, live) == State::Failed {
        return Some(Outcome::Failed);
    }
    match turn {
        // Not delivered yet, and not going to be if it can't be resumed.
        None if live.resume_blocked.is_some() => Some(Outcome::Failed),
        None => None,
        Some(None) => idle_outcome(summary, live),
        Some(Some(turn)) => match live.state.turn {
            TurnState::Running { turn: now, .. } if now <= turn => None,
            // A later turn runs: the prompt's has ended.
            TurnState::Running { .. } => Some(Outcome::Done),
            TurnState::Idle {} if live.state.last_turn.is_none_or(|last| last < turn) => None,
            TurnState::Idle {} => match state(summary, live) {
                State::NeedsYou => Some(Outcome::NeedsYou),
                _ => Some(Outcome::Done),
            },
        },
    }
}

/// Whether the prompt `action` sent has started its turn, `delivered`
/// being its user message in the timeline: `Err` with the reason when it
/// can't, such as a run that never started.
fn start_outcome(
    summary: &SessionSummary,
    live: &LiveSnapshot,
    action: ActionId,
    delivered: bool,
    failed_run: Option<RunSeq>,
) -> Option<Result<(), String>> {
    if delivered {
        return Some(Ok(()));
    }
    if delivery_failed(live, action) {
        return Some(Err(failure(summary).unwrap_or_else(|| {
            "the prompt could not be delivered to the agent".to_owned()
        })));
    }
    if let Some(reason) = &live.resume_blocked {
        return Some(Err(format!("the prompt wasn't sent: {reason}")));
    }
    // A run that failed to start, by `live`, which the index may lag.
    if let RunState::Ended {
        run,
        outcome: RunOutcome::SpawnFailed { message },
        ..
    } = &live.state.run
        && Some(*run) != failed_run
    {
        return Some(Err(message.clone()));
    }
    // Without a failure from before, the index's says it too.
    if failed_run.is_none() && state(summary, live) == State::Failed {
        return Some(Err(
            failure(summary).unwrap_or_else(|| "its run failed".to_owned())
        ));
    }
    None
}

/// Whether a run later than `before` ended with its agent signed out: a
/// prompt it hasn't taken waits for the user to sign in.
fn signed_out(live: &LiveSnapshot, before: Option<RunSeq>) -> bool {
    ended_run(live).is_some_and(|run| {
        Some(run) != before
            && live.state.last_turn_end.as_ref().is_some_and(|end| {
                end.turn.run == run && matches!(end.outcome, TurnOutcome::SignedOut {})
            })
    })
}

/// The run that has ended, if the latest has.
fn ended_run(live: &LiveSnapshot) -> Option<RunSeq> {
    match live.state.run {
        RunState::Ended { run, .. } => Some(run),
        _ => None,
    }
}

/// Why the agent's run failed, in full, if it says.
fn failure(summary: &SessionSummary) -> Option<String> {
    if let SessionStatus::Failed { message } = &summary.status {
        return Some(message.clone());
    }
    match &summary.effective_attention.as_ref()?.reason {
        AttentionReason::SpawnFailed { message } => Some(format!("it did not start: {message}")),
        AttentionReason::RunLost { .. } => Some("its run was lost".to_owned()),
        AttentionReason::SetupStopped { message: Some(m) } => {
            Some(format!("its worktree's setup failed: {m}"))
        }
        AttentionReason::SetupStopped { message: None } => {
            Some("its worktree's setup was interrupted".to_owned())
        }
        _ => None,
    }
}

/// Waits until the prompt `watch` is fenced to has started its turn, or
/// can't: `Some(Err)` with the reason. `None` if the deadline passes first.
pub fn started(
    ctx: &mut Ctx<'_>,
    watch: &Watch,
    deadline: Option<Instant>,
) -> Result<Option<Result<(), String>>> {
    loop {
        if let Some(result) = watch.started(&ctx.chasmd) {
            return Ok(Some(result));
        }
        if !ctx.chasmd.changed(deadline)? {
            return Ok(None);
        }
    }
}

/// Waits on `watches` until the first ends, or every one with `all`, or
/// the deadline passes, or something reaches the waiting agent's `inbox`:
/// each one's outcome, `Timeout` for one still waiting, and what reached
/// the agent if anything did.
pub fn until(
    ctx: &mut Ctx<'_>,
    watches: &[Watch],
    all: bool,
    mut inbox: Option<&mut Inbox>,
    deadline: Option<Instant>,
) -> Result<(Vec<Outcome>, Option<Arrived>)> {
    let mut outcomes: Vec<Option<Outcome>> = vec![None; watches.len()];
    let mut arrived = None;
    loop {
        for (watch, outcome) in watches.iter().zip(outcomes.iter_mut()) {
            if outcome.is_none() {
                *outcome = watch.outcome(&ctx.chasmd);
            }
        }
        let ended = outcomes.iter().filter(|o| o.is_some()).count();
        if ended == watches.len() || (!all && ended > 0) {
            break;
        }
        if let Some(inbox) = inbox.as_deref_mut() {
            arrived = inbox.arrived(&ctx.chasmd, watches);
            if arrived.is_some() {
                break;
            }
        }
        if !ctx.chasmd.changed(deadline)? {
            break;
        }
    }
    let outcomes = outcomes
        .into_iter()
        .map(|o| o.unwrap_or(Outcome::Timeout))
        .collect();
    Ok((outcomes, arrived))
}

/// `chasm agent wait`: prints the digest of each agent whose wait ended
/// (every one's with `all`) and exits with the most pressing outcome.
pub fn many(
    ctx: &mut Ctx<'_>,
    agents: &[Agent],
    all: bool,
    deadline: Option<Instant>,
    json: bool,
) -> Result<ExitCode> {
    let index = ctx.chasmd.follow(Topic::Index {});
    let watches: Vec<Watch> = agents
        .iter()
        .map(|a| Watch {
            session: a.id(),
            live: ctx.chasmd.follow(Topic::Live { session: a.id() }),
            index,
            fence: None,
            failed_run: None,
            ended_run: None,
        })
        .collect();
    let mut inbox = super::me().map(|me| Inbox::follow(&mut ctx.chasmd, me));
    let (outcomes, arrived) = until(ctx, &watches, all, inbox.as_mut(), deadline)?;
    ctx.refresh()?;
    if let Some(arrived) = arrived {
        // The agents waited on are still going; what reached the agent
        // comes first.
        match json {
            true => println!(
                "{}",
                serde_json::json!({
                    "outcome": "message",
                    "line": arrived_line(&ctx.agents, arrived),
                })
            ),
            false => println!("{}", arrived_line(&ctx.agents, arrived)),
        }
        return Ok(ExitCode::from(MESSAGE_EXIT));
    }
    let mut worst = None;
    let first = !all && outcomes.iter().any(|o| *o != Outcome::Timeout);
    let mut printed = false;
    for (agent, outcome) in agents.iter().zip(&outcomes) {
        // Without --all, the agents still going aren't shown.
        if first && *outcome == Outcome::Timeout {
            continue;
        }
        let agent = ctx.agent(agent.id())?;
        if json {
            let live = ctx.live(agent.id()).ok();
            let rows = ctx.rows(agent.id(), 300)?;
            let digest = super::digest::json(&agent, live.as_ref(), &rows, 1, now_ms());
            println!(
                "{}",
                serde_json::json!({
                    "agent": agent.address,
                    "outcome": outcome.as_str(),
                    "digest": digest,
                })
            );
        } else {
            if printed {
                println!();
            }
            if *outcome == Outcome::Timeout {
                println!("timed out waiting on {}", agent.address);
            }
            ctx.print_digest(&agent, super::digest::Shown::LATEST, false)?;
            printed = true;
        }
        // Timeout first, then failed, needs you, done.
        let rank = |o: Outcome| match o {
            Outcome::Timeout => 3,
            Outcome::Failed => 2,
            Outcome::NeedsYou => 1,
            Outcome::Done => 0,
        };
        if worst.is_none_or(|w| rank(*outcome) > rank(w)) {
            worst = Some(*outcome);
        }
    }
    Ok(worst.unwrap_or(Outcome::Timeout).exit_code())
}

#[cfg(test)]
mod tests {
    use chasm_model::{LiveState, RunSeq, TurnCause};
    use chasm_protocol::{
        Disposition, Draft, DraftRev, EffectiveAttention, OutboxRow, QueuedPrompt, SendMode,
    };

    use super::*;

    fn summary(status: SessionStatus) -> SessionSummary {
        SessionSummary {
            parent: None,
            role: Default::default(),
            run_of: None,
            id: "01JEB6R2A1B2C3D4E5F6G7H8J0".parse().unwrap(),
            harness: chasm_model::Harness::Claude,
            approvals: Default::default(),
            model: None,
            mode: None,
            effort: None,
            defaults: None,
            run_approvals: None,
            cwd: "/w".into(),
            project: None,
            worktree: None,
            profile: String::new(),
            title: None,
            status,
            clock: None,
            effective_attention: None,
            usage_limit: None,
            unseen: false,
            completed: false,
            last_turn_failed: false,
            disposition: None,
            stop: None,
            draft_preview: None,
            queued: 0,
            armed: None,
            unprompted: false,
            background: None,
            subagents: Vec::new(),
            open_request: None,
            open_request_ids: Vec::new(),
            created_ms: 0,
            changed_ms: None,
            last_activity_ms: 0,
        }
    }

    fn live(turn: TurnState, last: Option<TurnId>) -> LiveSnapshot {
        LiveSnapshot {
            usage: None,
            pace: None,
            state: LiveState {
                turn,
                last_turn: last,
                ..LiveState::default()
            },
            draft: Draft {
                rev: DraftRev(0),
                text: String::new(),
                attachments: Vec::new(),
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

    fn running(n: u32) -> TurnState {
        TurnState::Running {
            turn: turn(n),
            cause: TurnCause::Resume {},
            since_ms: 0,
            work: chasm_model::WorkClock::start(0),
        }
    }

    const ACTION: &str = "01JF0000000000000000000000";

    #[test]
    fn a_waited_agents_message_interrupts_the_wait_but_its_report_does_not() {
        let session = summary(SessionStatus::Idle {}).id;
        let waited = [Watch {
            session,
            live: TopicHandle(0),
            index: TopicHandle(1),
            fence: None,
            failed_run: None,
            ended_run: None,
        }];
        let message = PromptSource::Agent {
            session,
            no_report: false,
        };
        let report = PromptSource::Chasm {
            reason: ChasmSource::Report {
                session,
                request: None,
            },
        };
        assert_eq!(arrival(&message, &waited), Some(Arrived::Message(session)));
        assert_eq!(arrival(&report, &waited), None);
        assert_eq!(arrival(&report, &[]), Some(Arrived::Report(session)));
    }

    #[test]
    fn stale_request_attention_and_archived_failures_do_not_stop_live_work() {
        let mut stale = summary(SessionStatus::Idle {});
        let reason = AttentionReason::Question {};
        stale.effective_attention = Some(EffectiveAttention {
            rank: reason.rank(),
            reason,
            cause_id: "request".into(),
            cause_ms: 0,
        });
        let mut archived = summary(SessionStatus::Failed {
            message: "lost".into(),
        });
        archived.disposition = Some(Disposition::Archived { since_ms: 0 });
        for s in [stale, summary(SessionStatus::Blocked {}), archived] {
            assert_eq!(idle_outcome(&s, &live(running(1), None)), None);
            assert_eq!(
                idle_outcome(&s, &live(TurnState::Idle {}, None)),
                Some(Outcome::Done)
            );
        }
    }

    /// An agent waiting out a usage limit won't go on now, which ends a
    /// wait on it though the user has nothing to do.
    #[test]
    fn a_usage_limit_ends_a_wait_as_needing_the_user() {
        let action: ActionId = ACTION.parse().unwrap();
        let mut limited = summary(SessionStatus::Idle {});
        limited.last_turn_failed = true;
        limited.usage_limit = Some(chasm_protocol::UsageLimit {
            resets_at_ms: 1,
            continues: true,
        });
        let live = live(TurnState::Idle {}, Some(turn(2)));
        assert_eq!(idle_outcome(&limited, &live), Some(Outcome::NeedsYou));
        assert_eq!(
            fenced_outcome(&limited, &live, action, Some(Some(turn(2)))),
            Some(Outcome::NeedsYou)
        );
    }

    #[test]
    fn a_fenced_wait_waits_for_its_own_turn() {
        let action: ActionId = ACTION.parse().unwrap();
        let working = summary(SessionStatus::Working {});
        let idle = summary(SessionStatus::Idle {});
        // Not seen yet: an earlier turn ending doesn't end it.
        assert_eq!(
            fenced_outcome(
                &idle,
                &live(TurnState::Idle {}, Some(turn(1))),
                action,
                None
            ),
            None
        );
        // Its turn runs, then ends.
        assert_eq!(
            fenced_outcome(
                &working,
                &live(running(2), Some(turn(2))),
                action,
                Some(Some(turn(2)))
            ),
            None
        );
        assert_eq!(
            fenced_outcome(
                &idle,
                &live(TurnState::Idle {}, Some(turn(2))),
                action,
                Some(Some(turn(2)))
            ),
            Some(Outcome::Done)
        );
        // A later prompt's turn already runs.
        assert_eq!(
            fenced_outcome(
                &working,
                &live(running(3), Some(turn(3))),
                action,
                Some(Some(turn(2)))
            ),
            Some(Outcome::Done)
        );
    }

    /// A reconnect's snapshot holds only the newest rows, and a turn may
    /// have added more than those since its prompt.
    #[test]
    fn a_fence_knows_its_turn_once_the_prompt_is_past_the_rows_followed() {
        use chasm_model::{Item, ItemId, ItemStatus};
        use chasm_protocol::{ItemRev, TimelineRow};

        let fence = Fence {
            action: ACTION.parse().unwrap(),
            timeline: TopicHandle(0),
            seen: Cell::new(None),
        };
        let mut view = chasm_client::TimelineView::default();
        assert_eq!(fence.turn(&view), None);
        let pos = TimelinePos(1);
        view.rows.insert(
            pos,
            TimelineRow {
                pos,
                rev: ItemRev { epoch: 1, n: 1 },
                item: Item {
                    id: ItemId::user("prompt"),
                    scope: ScopeId::Main {},
                    parent: None,
                    turn: Some(turn(2)),
                    status: ItemStatus::Complete,
                    at_ms: 0,
                    body: ItemBody::UserMessage {
                        text: "hi".into(),
                        action: Some(fence.action),
                        attachments: Vec::new(),
                        source: None,
                        steers: None,
                    },
                },
                text_total: None,
            },
        );
        assert_eq!(fence.turn(&view), Some(Some(turn(2))));
        view.rows.clear();
        assert_eq!(fence.turn(&view), Some(Some(turn(2))));
    }

    #[test]
    fn queued_and_pending_prompts_keep_an_idle_wait_open() {
        let idle = summary(SessionStatus::Idle {});
        let mut quiet = live(TurnState::Idle {}, None);
        quiet.queued.push(QueuedPrompt {
            source: None,
            editable: true,
            action: ACTION.parse().unwrap(),
            text: "hi".into(),
            attachments: Vec::new(),
            mode: SendMode::Queue,
            queued_ms: 0,
        });
        assert_eq!(idle_outcome(&idle, &quiet), None);
        quiet.queued.clear();
        quiet.outbox.push(prompt(OutboxStatus::Pending));
        assert_eq!(idle_outcome(&idle, &quiet), None);
        quiet.outbox[0].status = OutboxStatus::Written;
        assert_eq!(idle_outcome(&idle, &quiet), Some(Outcome::Done));
    }

    fn prompt(status: OutboxStatus) -> OutboxRow {
        OutboxRow {
            intent_id: "i".into(),
            kind: "user".into(),
            status,
            created_ms: 0,
            text: Some("hi".into()),
            attachments: Vec::new(),
            action: Some(ACTION.parse().unwrap()),
        }
    }

    #[test]
    fn failed_delivery_ends_only_the_matching_prompts_wait() {
        let idle = summary(SessionStatus::Idle {});
        let action = ACTION.parse().unwrap();
        let other = chasm_client::new_action_id();
        let mut lost = live(TurnState::Idle {}, None);
        for status in [
            OutboxStatus::Failed,
            OutboxStatus::Unsent,
            OutboxStatus::Uncertain,
        ] {
            lost.outbox = vec![prompt(status)];
            assert_eq!(
                fenced_outcome(&idle, &lost, action, None),
                Some(Outcome::Failed)
            );
            assert!(matches!(
                start_outcome(&idle, &lost, action, false, None),
                Some(Err(_))
            ));
            assert_eq!(fenced_outcome(&idle, &lost, other, None), None);
            assert_eq!(start_outcome(&idle, &lost, other, false, None), None);
        }
    }

    #[test]
    fn an_unfenced_wait_ends_once_nothing_is_left() {
        let idle = summary(SessionStatus::Idle {});
        assert_eq!(
            idle_outcome(&idle, &live(TurnState::Idle {}, None)),
            Some(Outcome::Done)
        );
        assert_eq!(
            idle_outcome(&summary(SessionStatus::Working {}), &live(running(1), None)),
            None
        );
        assert_eq!(
            idle_outcome(
                &summary(SessionStatus::Failed {
                    message: "x".into()
                }),
                &live(TurnState::Idle {}, None)
            ),
            Some(Outcome::Failed)
        );
    }

    #[test]
    fn a_start_wait_ends_when_the_prompt_is_delivered_or_cannot_be() {
        let action: ActionId = ACTION.parse().unwrap();
        let idle = summary(SessionStatus::Idle {});
        let quiet = live(TurnState::Idle {}, None);
        assert_eq!(start_outcome(&idle, &quiet, action, false, None), None);
        assert_eq!(
            start_outcome(&idle, &quiet, action, true, None),
            Some(Ok(()))
        );
        // The run failed to start, with its reason in full.
        let failed = summary(SessionStatus::Failed {
            message: "no such model".into(),
        });
        assert_eq!(
            start_outcome(&failed, &quiet, action, false, None),
            Some(Err("no such model".to_owned()))
        );
        // A failure from before the prompt says nothing of it, a later
        // run's does.
        let mut ended = live(TurnState::Idle {}, None);
        ended.state.run = RunState::Ended {
            run: RunSeq(1),
            outcome: chasm_model::RunOutcome::SpawnFailed {
                message: "x".into(),
            },
            at_ms: 0,
            cut_turn: None,
            cut_tasks: false,
        };
        assert_eq!(
            start_outcome(&failed, &ended, action, false, Some(RunSeq(1))),
            None
        );
        assert!(matches!(
            start_outcome(&failed, &ended, action, false, Some(RunSeq(0))),
            Some(Err(_))
        ));
        // The agent can't be resumed.
        let mut blocked = live(TurnState::Idle {}, None);
        blocked.resume_blocked = Some("its transcript is gone".into());
        let ended = start_outcome(&idle, &blocked, action, false, None);
        assert!(
            matches!(&ended, Some(Err(r)) if r.contains("transcript is gone")),
            "{ended:?}"
        );
    }
}
