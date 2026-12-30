//! chasmd's side of the sync protocol ([`chasm_protocol`]) on `chasmd.sock`.
//!
//! Every connection says `Hello` first. chasmd refuses another channel, a
//! protocol range it doesn't speak, and an app while another holds the
//! channel's `ui.lock`. An older client is otherwise accepted: only
//! `ShutdownForUpgrade` compares builds, and chasmd never exits for an older
//! one, judged by the lower of the build in its `Hello` and in the request.
//! A client refused for its protocol may still ask, so a newer app can
//! replace chasmd; one refused for another channel or the UI lock may not.
//! A refused connection is closed after.
//!
//! Each connection has a reader thread, which routes requests, and a writer
//! thread draining its [`out::Conn`] queue. Topics are published by the
//! actors that own their state: `Index` and `Workspace` by the
//! [`global`] actor, a session's `Live` and `Timeline` by its session actor
//! ([`session`]). Neither waits for a client.
//!
//! `chasm ctl` is a `Ctl` client: its requests ([`crate::ctl`]) are answered
//! by [`ctl`]. A connection's actions run in order on its own
//! [`command::Worker`](crate::command::Worker).

pub mod catalog;
pub mod ctl;
mod find_message;
mod find_sending;
pub mod global;
mod images;
pub mod inbox;
pub mod out;
mod outcome;
mod peek;
pub mod pr;
mod prompts;
pub mod session;
mod trees;
pub mod upstream;
mod usage;
mod watches;
pub(crate) use watches::{publish_changed, publish_committed};

use chasm_core::ipc::{IpcListener, IpcStream};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use chasm_model::{
    Handshake, InterruptReason, LiveState, PlanUsage, RunOutcome, RunState, SessionId, TaskKind,
    TurnOutcome, TurnState, WorkClock,
};
use chasm_protocol::queue::Limits;
use chasm_protocol::{
    ActResult, AttentionRank, AttentionReason, ClientKind, ClientMsg, EffectiveAttention,
    FetchBody, FetchError, FetchId, FetchReq, PROTOCOL, Refusal, Rejection, ServerMsg,
    SessionStatus, SubId, SubagentSummary, Topic, TurnClock, wire,
};

use self::global::GlobalMsg;
use self::out::Conn;
use self::session::{SessionFetch, SessionRead};
use crate::Shared;
use crate::command::{Control, Worker};
use crate::jobs::JobsMsg;
use crate::pool::Pool;
use crate::review::Msg as ReviewMsg;
use crate::status_bar::Msg as StatusBarMsg;

/// The lock an app holds for as long as it is connected.
pub const UI_LOCK: &str = "ui.lock";

/// How long an app's hello waits for another app's lock to go.
const UI_LOCK_WAIT: Duration = Duration::from_millis(500);
/// Characters of a draft an index row previews.
const DRAFT_PREVIEW: usize = 80;
/// How long a connection may take to say `Hello`.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How many client connections chasmd serves at once. Each has a reader
/// and a writer thread.
const MAX_CONNS: usize = 64;
/// The first and the longest wait after a failed `accept`.
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(10);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// Characters of a failure message an attention reason carries.
const REASON_MESSAGE: usize = 200;

/// What a session actor tells the index about its session, including
/// coalesced progress between state transitions.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionFacts {
    pub status: SessionStatus,
    /// What could draw attention, most pressing first. The first in force
    /// is the session's effective attention ([`Self::effective_at`]).
    pub causes: Vec<Cause>,
    /// One line describing the oldest open request.
    pub open_request: Option<String>,
    pub open_request_ids: Vec<chasm_model::RequestId>,
    /// When the latest evidence of activity was observed.
    pub last_activity_ms: i64,
    /// When it last changed state, but for what [`Self::clock`] tells
    /// ([`Self::changed_ms`]).
    pub state_ms: Option<i64>,
    /// A turn ended after the latest one the user has seen.
    pub unseen: bool,
    /// The user marked its latest finish unread, which is no news.
    pub marked_unread: bool,
    /// Its latest turn completed and no other has started ([`completed`]).
    pub completed: bool,
    /// Its latest turn, if that completed.
    pub worked: Option<chasm_model::TurnId>,
    pub last_turn_failed: bool,
    pub draft_preview: Option<String>,
    pub queued: u32,
    /// What can wake it without the user ([`Control::armed`]).
    pub armed: Option<chasm_protocol::Armed>,
    /// It was never sent a prompt ([`Control::unprompted`]).
    pub unprompted: bool,
    /// What its first background command still running runs, while its
    /// run is up and no turn runs.
    pub background: Option<String>,
    /// The subagents at work in it ([`SubagentSummary::all`]).
    pub subagents: Vec<SubagentSummary>,
    /// The session's name as its agent keeps it ([`LiveState::title`]).
    pub title: Option<String>,
    /// Its first prompt, shortened ([`LiveState::first_prompt`]).
    pub first_prompt: Option<String>,
    /// The name the user gave it in chasm.
    pub renamed: Option<String>,
    /// The title chasm generated for it ([`crate::titles`]).
    pub generated_title: Option<String>,
    /// Its agent's latest report of plan usage ([`LiveState::plan_usage`]).
    pub plan_usage: Option<PlanUsage>,
    /// When its running turn started; `None` while none runs. Not
    /// published: [`crate::jobs`] spares what a turn runs.
    pub turn_since_ms: Option<i64>,
    /// How long its turn has worked, or its last turn worked.
    pub clock: Option<TurnClock>,
    /// The usage limit of known reset its run last ran into.
    pub limit: Option<Limit>,
    /// chasmd continues the turns a limit failed in this session, by
    /// `agents.auto_continue` and its disposition. Set by the global actor,
    /// which follows both, not by the session's.
    pub auto_continue: bool,
    /// Whether it is continued however late that is
    /// ([`crate::auto_continue::any_time`]). Set as `auto_continue` is.
    pub any_time: bool,
}

/// How long after its reset a usage limit still needs the user in a session
/// whose agent has no process.
const ENDED_LIMIT_SHOWN: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// A cause of attention, in force until `until_ms` if that is known.
#[derive(Clone, Debug, PartialEq)]
pub struct Cause {
    pub attention: EffectiveAttention,
    pub until_ms: Option<i64>,
    /// In force only once the session's [`Limit`] is over: until then
    /// there is nothing the user can do about it.
    pub after_limit: bool,
}

/// A usage limit whose reset time the provider gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub resets_at_ms: i64,
    /// It failed the latest turn, and nothing [`crate::auto_continue`]
    /// leaves a turn alone for has happened since.
    pub continuable: bool,
}

impl Limit {
    /// When the session stops waiting for it: at the reset, or once it is
    /// too late for chasmd to continue the turn it failed.
    fn over_ms(&self, auto_continue: bool, any_time: bool) -> i64 {
        match auto_continue && self.continuable {
            true if any_time => i64::MAX,
            true => crate::auto_continue::latest(self.resets_at_ms),
            false => self.resets_at_ms,
        }
    }
}

impl Cause {
    fn in_force_at(&self, now_ms: i64) -> bool {
        self.until_ms.is_none_or(|until| now_ms < until)
    }

    fn is_run_lost(&self) -> bool {
        matches!(self.attention.reason, AttentionReason::RunLost { .. })
    }

    /// Whether it is a turn a limit failed that is the user's to continue
    /// after the reset.
    fn is_limit_over(&self) -> bool {
        self.after_limit && matches!(self.attention.reason, AttentionReason::RateLimited { .. })
    }
}

impl SessionFacts {
    /// The facts `live` shows of `session`, as of `at_ms`. Attention cause
    /// IDs name the session, as clients deduplicate them across sessions.
    pub fn from_live(session: &SessionId, live: &LiveState, at_ms: i64) -> Self {
        let request = live.open_requests.first();
        let status = match &live.run {
            RunState::NotStarted {} => SessionStatus::New {},
            RunState::Running { .. } if request.is_some() => SessionStatus::Blocked {},
            RunState::Running { .. } => match &live.turn {
                TurnState::Running { cause, .. } if !cause.is_idle_compact() => {
                    SessionStatus::Working {}
                }
                _ => SessionStatus::Idle {},
            },
            RunState::Ended {
                outcome: RunOutcome::SpawnFailed { message },
                ..
            } => SessionStatus::Failed {
                message: message.clone(),
            },
            RunState::Ended { outcome, at_ms, .. } => SessionStatus::Ended {
                outcome: outcome.clone(),
                at_ms: *at_ms,
                stopped: false,
                starting: false,
                lost: false,
                rebooted: !matches!(
                    outcome,
                    RunOutcome::Interrupted {
                        reason: InterruptReason::HostRestart
                    }
                ) && booted_ms().is_some_and(|booted| *at_ms < booted),
            },
        };
        let causes = causes(session, live);
        let mut status = status;
        if let SessionStatus::Ended { lost, .. } = &mut status {
            *lost = causes.iter().any(Cause::is_run_lost);
        }
        Self {
            status,
            causes,
            open_request: request.map(|r| request_line(&r.req)),
            open_request_ids: live.open_requests.iter().map(|r| r.id.clone()).collect(),
            last_activity_ms: at_ms,
            state_ms: None,
            unseen: false,
            marked_unread: false,
            completed: completed(live),
            worked: (live.last_turn_end.as_ref())
                .filter(|end| end.outcome == TurnOutcome::Completed {})
                .map(|end| end.turn),
            last_turn_failed: live
                .last_turn_end
                .as_ref()
                .is_some_and(|end| matches!(end.outcome, TurnOutcome::Error { .. })),
            draft_preview: None,
            queued: 0,
            armed: None,
            unprompted: false,
            background: background(live),
            subagents: SubagentSummary::all(live),
            title: live.title.clone(),
            first_prompt: live.first_prompt.clone(),
            renamed: None,
            generated_title: None,
            plan_usage: live.plan_usage.clone(),
            turn_since_ms: match &live.turn {
                TurnState::Running {
                    since_ms, cause, ..
                } if !cause.is_idle_compact() => Some(*since_ms),
                _ => None,
            },
            clock: clock(live, at_ms),
            limit: live.rate_limit_rejection.as_ref().and_then(|ep| {
                Some(Limit {
                    resets_at_ms: ep.resets_at_ms?,
                    continuable: live.limited_turn().is_some(),
                })
            }),
            auto_continue: false,
            any_time: false,
        }
    }

    /// The facts with the session's durable state beside `live`: a
    /// completion or turn error the user has seen draws no attention, nor does the
    /// end of a run the user asked to stop, nor a finish that is other
    /// agents' to act on ([`crate::finish`]).
    pub fn with_control(self, session: &SessionId, live: &LiveState, control: &Control) -> Self {
        self.with_control_stopped(session, live, control, false)
    }

    /// [`Self::with_control`], with `stopped` if the run that ended was
    /// asked to stop though `control` doesn't say so.
    pub fn with_control_stopped(
        mut self,
        session: &SessionId,
        live: &LiveState,
        control: &Control,
        stopped: bool,
    ) -> Self {
        // chasm's own stops are asked for the same way, but keep their reason.
        let (asked, user_stopped) = match &live.run {
            RunState::Ended { run, outcome, .. } if stopped || control.stopped.contains(run) => (
                true,
                !matches!(
                    outcome,
                    RunOutcome::IdleStopped {}
                        | RunOutcome::Restarted {}
                        | RunOutcome::Rewound { .. }
                ),
            ),
            _ => (false, false),
        };
        if asked {
            self.causes.retain(|c| !c.is_run_lost());
        }
        if user_stopped && let SessionStatus::Ended { stopped, .. } = &mut self.status {
            *stopped = true;
        }
        // A run launched after the ended one is starting until its first
        // evidence, however long the agent takes to show any.
        // Prompts queued for an ended run go out in a new one only once a
        // resume from it is asked for and not blocked, or it has started;
        // any other waits on the user, as a run that cut a turn does.
        if let RunState::Ended {
            run,
            outcome,
            at_ms,
            ..
        } = &live.run
            && let SessionStatus::Ended { starting, .. } = &mut self.status
        {
            let launched = control.current_run.is_some_and(|current| current > *run);
            let asked = !control.queued.is_empty()
                && control.resuming.contains(run)
                && control.resume_blocked.is_none();
            // It resumes once the prompt it starts with is no longer edited.
            let edited = (control.edit.as_ref()).is_some_and(|e| {
                e.holds && control.queued.first().is_some_and(|q| q.action == e.prompt)
            });
            *starting = launched || (asked && !edited);
            if !*starting
                && !asked
                && !control.queued.is_empty()
                && !user_stopped
                && !signed_out_at_start(live, *run)
                && !self.causes.iter().any(Cause::is_run_lost)
            {
                let interrupt = match outcome {
                    RunOutcome::Interrupted { reason } => Some(*reason),
                    _ => None,
                };
                let reason = AttentionReason::RunLost { interrupt };
                // A lost run outranks turn outcomes and inline questions.
                let at = (self.causes.iter())
                    .position(|c| {
                        let id = &c.attention.cause_id;
                        id.starts_with("turn:") || id.starts_with("inline:")
                    })
                    .unwrap_or(self.causes.len());
                self.causes.insert(
                    at,
                    Cause {
                        attention: EffectiveAttention {
                            rank: reason.rank(),
                            reason,
                            cause_id: format!("run:{session}:{run}:lost"),
                            cause_ms: *at_ms,
                        },
                        until_ms: None,
                        after_limit: false,
                    },
                );
            }
        }
        if let SessionStatus::Ended { lost, .. } = &mut self.status {
            *lost = self.causes.iter().any(Cause::is_run_lost);
        }
        // Nothing runs in it until the user retries or continues the setup.
        if let Some(stop) = &control.setup_stopped {
            let reason = AttentionReason::SetupStopped {
                message: stop.message.as_deref().map(bounded),
            };
            self.causes.insert(
                0,
                Cause {
                    attention: EffectiveAttention {
                        rank: reason.rank(),
                        reason,
                        cause_id: format!("setup:{session}:{}", stop.attempt),
                        cause_ms: stop.at_ms,
                    },
                    until_ms: None,
                    after_limit: false,
                },
            );
        }
        if let (Some(limit), Some(ep)) = (&mut self.limit, &live.rate_limit_rejection) {
            limit.continuable &= control.prompted_ms.is_none_or(|at| at < ep.since_ms)
                && control.queued.is_empty()
                && !crate::auto_continue::stopped(live, &control.stopped);
        }
        // Who stopped the agent for good waits for nothing.
        if user_stopped {
            self.limit = None;
            self.causes.retain(|c| !c.is_limit_over());
        }
        // A prompt on its way goes on from the limit.
        if !control.queued.is_empty() {
            self.causes.retain(|c| !c.is_limit_over());
        }
        self.unseen = unseen(live.last_turn, control.seen);
        if let (Some(seen), Some(end)) = (control.seen, &live.last_turn_end)
            && end.turn <= seen
        {
            self.causes.retain(|c| {
                !matches!(
                    c.attention.reason,
                    AttentionReason::TurnCompleted {} | AttentionReason::TurnFailed { .. }
                )
            });
        }
        if let Some(end) = &live.last_turn_end {
            self.marked_unread = control.marked_unread(end.turn);
            if control.quiet(end.turn) {
                self.causes
                    .retain(|c| c.attention.reason != AttentionReason::TurnCompleted {});
            }
        }
        let open = open_questions(live, control);
        if open.len() < live.pending_questions.len() {
            let inline = format!("inline:{session}:");
            self.causes.retain(|c| {
                c.attention
                    .cause_id
                    .strip_prefix(&inline)
                    .is_none_or(|id| open.iter().any(|q| q.id == id))
            });
        }
        // A draft of attachments alone shows its first.
        self.draft_preview = control.draft.as_ref().and_then(|d| {
            let line = d.text.lines().find(|l| !l.trim().is_empty());
            let preview = |l: &str| l.chars().take(DRAFT_PREVIEW).collect();
            line.map(preview)
                .or_else(|| d.attachments.first().map(|a| preview(&a.label())))
        });
        self.queued = control.queued.len() as u32;
        self.armed = control.armed();
        self.unprompted = control.unprompted;
        // No evidence tells of a prompt until the first run shows some.
        if matches!(live.run, RunState::NotStarted {}) {
            let queued = control.queued.iter().map(|q| q.queued_ms);
            let sent = control.sent.as_ref().map(|s| s.queued_ms);
            self.last_activity_ms = queued.chain(sent).fold(self.last_activity_ms, i64::max);
        }
        if self.status == (SessionStatus::Idle {})
            && let Some(since_ms) = starting_turn(live, control)
        {
            // As the turn's start will: the last turn's outcome goes.
            let ended = format!("turn:{session}:");
            self.causes
                .retain(|c| !c.attention.cause_id.starts_with(&ended) && !c.is_limit_over());
            self.status = SessionStatus::Working {};
            self.completed = false;
            self.last_turn_failed = false;
            self.background = None;
            self.clock = Some(TurnClock::Working {
                since_ms,
                prior_ms: 0,
            });
        }
        // Until the agent shows the first prompt, the one sent or queued
        // to start its first turn titles it.
        if self.first_prompt.is_none() {
            self.first_prompt = (control.sent.as_ref())
                .and_then(|s| s.title.clone())
                .or_else(|| {
                    let queued = control.queued.first()?;
                    chasm_model::prompt_title_with(&queued.text, &queued.attachments)
                });
        }
        self.renamed.clone_from(&control.titles.renamed);
        self.generated_title.clone_from(&control.titles.generated);
        self
    }

    /// The session's effective attention at `now_ms`.
    pub fn effective_at(&self, now_ms: i64) -> Option<&EffectiveAttention> {
        self.in_force_at(now_ms).next()
    }

    /// What the session can't go on without the user's answer to at
    /// `now_ms`.
    pub fn asking_at(&self, now_ms: i64) -> Option<&EffectiveAttention> {
        self.in_force_at(now_ms).find(|a| a.reason.holds_run())
    }

    /// Whether the session waits for its usage limit at `now_ms`.
    fn limited_at(&self, now_ms: i64) -> bool {
        (self.limit).is_some_and(|limit| now_ms < limit.over_ms(self.auto_continue, self.any_time))
    }

    /// The usage limit the session waits for at `now_ms`, if it does.
    pub fn usage_limit_at(&self, now_ms: i64) -> Option<chasm_protocol::UsageLimit> {
        let limit = self.limit.filter(|_| self.limited_at(now_ms))?;
        Some(chasm_protocol::UsageLimit {
            resets_at_ms: limit.resets_at_ms,
            continues: self.auto_continue && limit.continuable,
        })
    }

    /// The causes in force at `now_ms`, most pressing first.
    pub fn in_force_at(&self, now_ms: i64) -> impl Iterator<Item = &EffectiveAttention> {
        let limited = self.limited_at(now_ms);
        self.causes
            .iter()
            .filter(move |c| c.in_force_at(now_ms) && !(limited && c.after_limit))
            .map(|c| &c.attention)
    }

    /// The urgent causes a snooze made at `now_ms` isn't to end for: those
    /// in force and those that follow a limit it waits for.
    pub fn snooze_baseline(&self, now_ms: i64) -> Vec<String> {
        self.causes
            .iter()
            .filter(|c| c.in_force_at(now_ms) && c.attention.rank == AttentionRank::NeedsYou)
            .map(|c| c.attention.cause_id.clone())
            .collect()
    }

    /// When the next cause in force at `now_ms` lapses, if one is known
    /// to, whether or not another masks it, or the usage limit waited for
    /// is over.
    pub fn next_lapse(&self, now_ms: i64) -> Option<i64> {
        let limit = (self.limit.filter(|_| self.limited_at(now_ms)))
            .map(|limit| limit.over_ms(self.auto_continue, self.any_time));
        self.causes
            .iter()
            .filter(|c| c.in_force_at(now_ms))
            .filter_map(|c| c.until_ms)
            .chain(limit)
            .min()
    }

    /// When it last changed state ([`SessionSummary::changed_ms`]).
    ///
    /// [`SessionSummary::changed_ms`]: chasm_protocol::SessionSummary::changed_ms
    pub fn changed_ms(&self) -> Option<i64> {
        match self.clock {
            Some(TurnClock::Working { since_ms, .. } | TurnClock::Waiting { since_ms, .. }) => {
                Some(since_ms)
            }
            _ => self.state_ms,
        }
    }

    /// Whether `other` shows the same state, whenever observed.
    pub fn same_state(&self, other: &Self) -> bool {
        self.status == other.status
            && self.causes == other.causes
            && self.limit == other.limit
            && self.open_request == other.open_request
            && self.open_request_ids == other.open_request_ids
            && self.unseen == other.unseen
            && self.marked_unread == other.marked_unread
            && self.completed == other.completed
            && self.worked == other.worked
            && self.last_turn_failed == other.last_turn_failed
            && self.draft_preview == other.draft_preview
            && self.queued == other.queued
            && self.armed == other.armed
            && self.unprompted == other.unprompted
            && self.background == other.background
            && self.subagents == other.subagents
            && self.title == other.title
            && self.first_prompt == other.first_prompt
            && self.renamed == other.renamed
            && self.generated_title == other.generated_title
            && self.plan_usage == other.plan_usage
            && self.clock == other.clock
            && self.state_ms == other.state_ms
    }

    /// The session's title ([`crate::command::title_over`]).
    pub fn display_title(&self) -> Option<String> {
        crate::command::title_over(
            self.renamed.as_deref(),
            self.title.as_deref(),
            self.generated_title.as_deref(),
            self.first_prompt.as_deref(),
        )
    }
}

/// When the prompt that is starting a turn in `live`'s idle running run
/// was sent, if one is: queued for the scheduler to send, unless it holds
/// it, or sent and waiting for the turn it starts to show. Such a session
/// works from when the prompt was sent, so a prompt sent to an idle agent
/// takes it straight to working rather than through a queued and an idle
/// state while chasmd checkpoints, writes it and the agent starts.
fn starting_turn(live: &LiveState, control: &Control) -> Option<i64> {
    let (&RunState::Running { run }, TurnState::Idle {}) = (&live.run, &live.turn) else {
        return None;
    };
    let sent = (control.sent.as_ref())
        .filter(|s| s.run == run && s.wait_turn == crate::command::turn_key(live.last_turn));
    match (sent, control.queued.first()) {
        (Some(sent), _) => Some(sent.queued_ms),
        (None, Some(queued)) if !control.held => Some(queued.queued_ms),
        _ => None,
    }
}

/// The turn clock `live` shows as of `at_ms`.
pub(crate) fn clock(live: &LiveState, at_ms: i64) -> Option<TurnClock> {
    // A turn whose start is unknown has no clock to tell, and a quiet idle
    // compaction runs without changing the session's turn clock.
    let work = match &live.turn {
        TurnState::Running {
            since_ms,
            work,
            cause,
            ..
        } if *since_ms > 0 && !cause.is_idle_compact() => Some(work),
        _ => None,
    };
    // A turn at work waits only for what keeps the agent itself from
    // working; with none, whatever is asked is waited for.
    let waited = match work {
        Some(_) => (live.open_requests.iter()).find(|r| live.blocks_agent(&r.req)),
        None => live.open_requests.first(),
    };
    match (&live.turn, waited) {
        (_, Some(request)) => Some(TurnClock::Waiting {
            since_ms: request.opened_ms,
            worked_ms: work.map(|w| w.worked_ms(request.opened_ms)),
        }),
        (TurnState::Running { cause, .. }, None) if !cause.is_idle_compact() => {
            Some(match *work? {
                WorkClock::Running { since_ms, prior_ms } => {
                    TurnClock::Working { since_ms, prior_ms }
                }
                // Paused only while a request waits.
                WorkClock::Paused { worked_ms } => TurnClock::Working {
                    since_ms: at_ms,
                    prior_ms: worked_ms,
                },
            })
        }
        (_, None) => live
            .last_worked_ms
            .map(|worked_ms| TurnClock::Ended { worked_ms }),
    }
}

/// The background task that keeps the process of `live`'s running run up
/// while no turn runs, as idle stops spare it: a command first, else any
/// of the agent's own, on one line ([`TaskState::label`]). Not a
/// subagent, which [`SubagentSummary::all`] tells of, nor a subagent's
/// own task.
fn background(live: &LiveState) -> Option<String> {
    if !matches!(live.run, RunState::Running { .. }) || !matches!(live.turn, TurnState::Idle {}) {
        return None;
    }
    let mut running = live.own_background_tasks();
    let first = running.clone().next()?;
    let task = running.find(|t| t.kind == TaskKind::Bash).unwrap_or(first);
    Some(task.label())
}

/// When the machine last booted, in Unix milliseconds.
fn booted_ms() -> Option<i64> {
    static BOOTED: std::sync::OnceLock<Option<i64>> = std::sync::OnceLock::new();
    *BOOTED.get_or_init(|| chasm_run::procs::boot_time_us().map(|us| (us / 1000) as i64))
}

/// Whether run `run`'s handshake failed because its agent is signed out,
/// which the user is told instead of the run's end.
fn signed_out_at_start(live: &LiveState, run: chasm_model::RunSeq) -> bool {
    let failed = live
        .handshake
        .as_ref()
        .is_some_and(|h| h.run == run && matches!(h.stage, Handshake::Failed {}));
    failed
        && live.last_turn_end.as_ref().is_some_and(|end| {
            end.turn.run == run && matches!(end.outcome, TurnOutcome::SignedOut {})
        })
}

/// The inline questions of `live` still open once the prompts on their way
/// that the transcript doesn't show yet, queued or in the outbox, reach it.
/// They follow everything in it, so the chat's question cards read them
/// the same way. A context command never becomes a user message.
fn open_questions(live: &LiveState, control: &Control) -> Vec<chasm_model::PendingQuestion> {
    let mut open = live.pending_questions.clone();
    let queued = control.queued.iter().map(|p| p.text.as_str());
    let unwritten = control.unwritten.iter().map(String::as_str);
    // Only Codex asks inline questions.
    for text in unwritten.chain(queued) {
        if chasm_model::Harness::Codex.context_command(text).is_none() {
            chasm_model::async_questions::settle(&mut open, text);
        }
    }
    open
}

/// What in `live` could draw attention, most pressing first: open
/// requests oldest first, a usage limit left to the user, a failed or lost
/// run, a failed turn, unanswered inline questions, then an unread
/// completion.
fn causes(session: &SessionId, live: &LiveState) -> Vec<Cause> {
    let cause = |reason: AttentionReason, cause_id: String, cause_ms: i64| Cause {
        attention: EffectiveAttention {
            rank: reason.rank(),
            reason,
            cause_id,
            cause_ms,
        },
        until_ms: None,
        after_limit: false,
    };
    // The turn a limit of known reset failed waits for it.
    let waits = live.limited_turn().is_some();
    let mut causes: Vec<Cause> = live
        .open_requests
        .iter()
        .map(|r| {
            cause(
                request_reason(&r.req),
                format!("req:{session}:{}:{}", r.id.run, r.id.provider),
                r.opened_ms,
            )
        })
        .collect();
    if let Some(episode) = &live.rate_limit_rejection
        && (waits || episode.resets_at_ms.is_none())
    {
        // An agent that is gone was left at some point: its limit isn't
        // the user's to act on for ever.
        let until_ms = match live.run {
            RunState::Ended { .. } => (episode.resets_at_ms)
                .map(|reset| reset.saturating_add(ENDED_LIMIT_SHOWN.as_millis() as i64)),
            _ => None,
        };
        causes.push(Cause {
            until_ms,
            after_limit: waits,
            ..cause(
                AttentionReason::RateLimited {
                    resets_at_ms: episode.resets_at_ms,
                },
                format!("limit:{session}:{}:{}", episode.run, episode.offset),
                episode.resets_at_ms.unwrap_or(episode.since_ms),
            )
        });
    }
    if let RunState::Ended {
        run,
        outcome,
        at_ms,
        cut_turn,
        cut_tasks,
    } = &live.run
    {
        // An end lost something only if it cut a turn or a background
        // task short; any other leaves an idle agent the next prompt
        // starts again, whatever ended it.
        let lost = cut_turn.is_some() || *cut_tasks;
        let failed = match outcome {
            RunOutcome::SpawnFailed { message } => Some((
                AttentionReason::SpawnFailed {
                    message: bounded(message),
                },
                "failed",
            )),
            RunOutcome::Interrupted { reason } if lost => Some((
                AttentionReason::RunLost {
                    interrupt: Some(*reason),
                },
                "lost",
            )),
            RunOutcome::Exited { .. } if lost => {
                Some((AttentionReason::RunLost { interrupt: None }, "lost"))
            }
            RunOutcome::Interrupted { .. }
            | RunOutcome::Exited { .. }
            | RunOutcome::Stopped {}
            | RunOutcome::Restarted {}
            | RunOutcome::IdleStopped {}
            | RunOutcome::Rewound { .. } => None,
        };
        if let Some((reason, what)) = failed {
            // What a limit's wait lost shows once the wait is over.
            causes.push(Cause {
                after_limit: waits,
                ..cause(reason, format!("run:{session}:{run}:{what}"), *at_ms)
            });
        }
    }
    let mut completion = None;
    if let Some(end) = &live.last_turn_end {
        let reason = match &end.outcome {
            TurnOutcome::Error { message } => Some(AttentionReason::TurnFailed {
                message: bounded(message),
            }),
            TurnOutcome::SignedOut {} => Some(AttentionReason::SignedOut {}),
            TurnOutcome::Completed {} => Some(AttentionReason::TurnCompleted {}),
            TurnOutcome::Interrupted {} => None,
        };
        if let Some(reason) = reason {
            let id = format!("turn:{session}:{}:{}", end.turn.run, end.turn.n);
            let turn = cause(reason, id, end.at_ms);
            if matches!(end.outcome, TurnOutcome::Completed {}) {
                completion = Some(turn);
            } else {
                causes.push(Cause {
                    after_limit: waits,
                    ..turn
                });
            }
        }
    }
    causes.extend(live.pending_questions.iter().map(|q| {
        cause(
            AttentionReason::Question {},
            format!("inline:{session}:{}", q.id),
            q.asked_ms,
        )
    }));
    causes.extend(completion);
    causes
}

/// Whether the session's latest turn, `last`, is after the latest the
/// user has seen.
pub(crate) fn unseen(last: Option<chasm_model::TurnId>, seen: Option<chasm_model::TurnId>) -> bool {
    last.is_some_and(|last| seen.is_none_or(|seen| last > seen))
}

/// Whether the latest turn of `live` completed and no other has started:
/// one the user can mark unread.
pub fn completed(live: &LiveState) -> bool {
    (matches!(live.turn, TurnState::Idle {}) || live.turn.is_idle_compacting())
        && live
            .last_turn_end
            .as_ref()
            .is_some_and(|end| matches!(end.outcome, chasm_model::TurnOutcome::Completed {}))
}

fn bounded(message: &str) -> String {
    message.chars().take(REASON_MESSAGE).collect()
}

fn request_reason(req: &chasm_model::Request) -> AttentionReason {
    match req {
        chasm_model::Request::Approval { tool, .. } => {
            AttentionReason::Approval { tool: tool.clone() }
        }
        chasm_model::Request::Interactive {} | chasm_model::Request::Question { .. } => {
            AttentionReason::Question {}
        }
        chasm_model::Request::Unsupported { subtype, .. } => AttentionReason::UnsupportedRequest {
            subtype: subtype.clone(),
        },
    }
}

/// One line on what `req` asks for, with what an approval's call acts on.
fn request_line(req: &chasm_model::Request) -> String {
    match req {
        chasm_model::Request::Approval { tool, input, .. } => {
            match crate::carry::subject(input).as_str() {
                "" => format!("approve {tool}"),
                subject => format!("approve {tool}: {subject}"),
            }
        }
        chasm_model::Request::Interactive {} => "a private request in chasm".to_owned(),
        chasm_model::Request::Question { questions } => questions
            .first()
            .map_or_else(|| "a question".to_owned(), |q| q.question.clone()),
        chasm_model::Request::Unsupported { subtype, .. } => format!("{subtype} request"),
    }
}

/// Where messages to the global actor, the catalog, the pull request, jobs
/// and metadata threads go. Its queues exist from construction, so a message
/// sent before [`Inboxes::start`] waits for its thread.
pub struct Publisher {
    pub global: Sender<GlobalMsg>,
    pub catalog: Sender<catalog::Load>,
    pub prs: Sender<pr::PrMsg>,
    pub jobs: Sender<crate::jobs::JobsMsg>,
    pub(crate) status_bar: crate::status_bar::StatusBar,
    pub(crate) reviews: crate::review::Reviews,
    pub meta: Arc<global::MetaInbox>,
    /// Where `gh` can't answer, as the pull request poller found.
    pub gh: Arc<pr::Gh>,
    pub inbox: Sender<inbox::InboxMsg>,
    /// Each project's repository on GitHub, as the inbox thread read it.
    pub github: Arc<inbox::GithubState>,
    pub upstreams: Sender<upstream::UpstreamMsg>,
    /// How each project's main checkout stands to its remote branch.
    pub upstream: Arc<upstream::UpstreamState>,
}

impl Publisher {
    /// The web URL of `project`'s repository on GitHub, as last read.
    pub(crate) fn repo_url(&self, project: &chasm_protocol::ProjectId) -> Option<String> {
        inbox::repo_url(&self.github, project)
    }
}

impl Drop for Publisher {
    /// Gone with chasmd: the global actor, woken, sees that and ends.
    fn drop(&mut self) {
        let _ = self.global.send(GlobalMsg::Phase);
        self.status_bar.stop();
    }
}

/// The receiving ends of a [`Publisher`]'s queues, taken by the threads
/// [`Inboxes::start`] spawns.
pub struct Inboxes {
    global: Receiver<GlobalMsg>,
    catalog: Receiver<catalog::Load>,
    prs: Receiver<pr::PrMsg>,
    jobs: Receiver<crate::jobs::JobsMsg>,
    status_bar: Receiver<StatusBarMsg>,
    reviews: Receiver<ReviewMsg>,
    inbox: Receiver<inbox::InboxMsg>,
    upstreams: Receiver<upstream::UpstreamMsg>,
}

impl Publisher {
    /// A publisher with its queues, which no thread drains yet.
    pub fn channels() -> (Self, Inboxes) {
        let (global, global_rx) = mpsc::channel();
        let (catalog, catalog_rx) = mpsc::channel();
        let (prs, prs_rx) = mpsc::channel();
        let (jobs, jobs_rx) = mpsc::channel();
        let (status_bar, status_bar_rx) = crate::status_bar::StatusBar::channel();
        let (reviews, reviews_rx) = crate::review::Reviews::channel();
        let (inbox, inbox_rx) = mpsc::channel();
        let (upstreams, upstreams_rx) = mpsc::channel();
        (
            Self {
                global,
                catalog,
                prs,
                jobs,
                status_bar,
                reviews,
                meta: Arc::default(),
                gh: Arc::default(),
                inbox,
                github: Arc::default(),
                upstreams,
                upstream: Arc::default(),
            },
            Inboxes {
                global: global_rx,
                catalog: catalog_rx,
                prs: prs_rx,
                jobs: jobs_rx,
                status_bar: status_bar_rx,
                reviews: reviews_rx,
                inbox: inbox_rx,
                upstreams: upstreams_rx,
            },
        )
    }
}

impl Inboxes {
    /// Starts the global actor, the catalog, pull request, jobs and status
    /// bar threads on the queues of `shared`'s publisher.
    pub fn start(self, shared: &Arc<Shared>) -> Result<(), String> {
        let publisher = &shared.publisher;
        let db_path = shared.paths.data_dir.join(crate::db::DB_FILE);
        let db = crate::db::open(&db_path).map_err(|e| e.to_string())?;
        pr::spawn(
            Arc::downgrade(shared),
            db_path.clone(),
            publisher.global.clone(),
            publisher.inbox.clone(),
            shared.settings.clone(),
            publisher.gh.clone(),
            self.prs,
        );
        crate::review::spawn(
            Arc::downgrade(shared),
            crate::db::open(&db_path).map_err(|e| e.to_string())?,
            self.reviews,
        )?;
        inbox::spawn(
            db_path.clone(),
            publisher.global.clone(),
            shared.settings.clone(),
            publisher.github.clone(),
            self.inbox,
        );
        upstream::spawn(
            db_path.clone(),
            publisher.global.clone(),
            shared.settings.clone(),
            publisher.upstream.clone(),
            self.upstreams,
        );
        catalog::spawn(
            db_path,
            publisher.global.clone(),
            publisher.prs.clone(),
            publisher.upstreams.clone(),
            shared.settings.clone(),
            shared.watches.clone(),
            self.catalog,
        );
        let setup = global::Setup {
            shared: Arc::downgrade(shared),
            db,
            cache_path: shared.paths.data_dir.join(crate::cache::CACHE_FILE),
            instance: shared.instance,
            store_id: shared.store_id.clone(),
            projection_epoch: shared.engine().projection_epoch(),
            catalog: publisher.catalog.clone(),
            meta: publisher.meta.clone(),
            settings: shared.settings.clone(),
            logins: shared.logins.clone(),
            global: publisher.global.clone(),
            github: publisher.github.clone(),
            upstream: publisher.upstream.clone(),
        };
        let changed = publisher.global.clone();
        shared.logins.on_change(move || {
            let _ = changed.send(GlobalMsg::Harnesses);
        });
        let rx = self.global;
        thread::Builder::new()
            .name("chasmd-global".into())
            .spawn(move || global::run(setup, rx))
            .map_err(|e| e.to_string())?;
        let _ = publisher.global.send(GlobalMsg::CatchUp);
        crate::jobs::spawn(
            Arc::downgrade(shared),
            publisher.global.clone(),
            publisher.jobs.clone(),
            self.jobs,
        );
        publisher
            .status_bar
            .spawn(shared.settings.clone(), self.status_bar);
        Ok(())
    }
}

/// Serves `listener` in the background. `shutdown` is sent when a client
/// stops chasmd.
pub fn serve(
    shared: &Arc<Shared>,
    listener: IpcListener,
    shutdown: Sender<()>,
) -> std::io::Result<()> {
    let shared = Arc::downgrade(shared);
    thread::Builder::new()
        .name("chasmd-accept".into())
        .spawn(move || accept(&listener, &shared, &shutdown))?;
    Ok(())
}

/// Accepts connections until chasmd drops `shared`, serving each on its own
/// thread while fewer than [`MAX_CONNS`] are open. A connection past the
/// bound is closed unanswered. Accept errors, such as running out of file
/// descriptors, back off up to [`ACCEPT_BACKOFF_MAX`] instead of spinning.
fn accept(listener: &IpcListener, shared: &Weak<Shared>, shutdown: &Sender<()>) {
    let open = Arc::new(AtomicUsize::new(0));
    let mut backoff = Duration::ZERO;
    let mut refused_logged = false;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => {
                backoff = Duration::ZERO;
                stream
            }
            Err(e) => {
                backoff = (backoff * 2).clamp(ACCEPT_BACKOFF_MIN, ACCEPT_BACKOFF_MAX);
                eprintln!("chasmd: accept failed, retrying in {backoff:?}: {e}");
                thread::sleep(backoff);
                continue;
            }
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        if open.fetch_add(1, Ordering::AcqRel) >= MAX_CONNS {
            open.fetch_sub(1, Ordering::AcqRel);
            if !refused_logged {
                eprintln!("chasmd: {MAX_CONNS} connections open; closing new ones");
            }
            refused_logged = true;
            continue;
        }
        refused_logged = false;
        let slot = Arc::new(ConnSlot(open.clone()));
        let shutdown = shutdown.clone();
        let spawned = thread::Builder::new()
            .name("chasmd-conn".into())
            .spawn(move || serve_conn(&shared, stream, slot, &shutdown));
        if let Err(e) = spawned {
            eprintln!("chasmd: cannot serve a connection: {e}");
        }
    }
}

/// One of [`accept`]'s open connections, given back once its reader and
/// its writer have both ended.
struct ConnSlot(Arc<AtomicUsize>);

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A connection's queue bounds; `CHASM_SUB_BYTES` sets another
/// subscription bound.
fn limits() -> Limits {
    let mut limits = Limits::default();
    if let Some(bytes) = std::env::var("CHASM_SUB_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        limits.sub_bytes = bytes;
    }
    limits
}

/// Where a subscription's requests go.
#[derive(Clone)]
enum Route {
    Global,
    Session(String),
    Jobs,
    StatusBar,
    Devices,
    Review,
    /// Unsubscribed. The owning actor drops the subscription from the
    /// connection's queue later, so the ID stays taken: a new subscription
    /// under it could be dropped by that late unsubscribe.
    Gone,
}

fn serve_conn(shared: &Arc<Shared>, stream: IpcStream, slot: Arc<ConnSlot>, shutdown: &Sender<()>) {
    let conn = Arc::new(Conn::new(stream, limits()));
    let writer = conn.clone();
    let spawned = thread::Builder::new()
        .name("chasmd-writer".into())
        .spawn(move || {
            let _slot = slot;
            writer.run_writer();
        });
    if let Err(e) = spawned {
        eprintln!("chasmd: cannot start a connection's writer: {e}");
        return;
    }
    let mut reader = conn.reader();
    let _ = reader.get_ref().set_read_timeout(Some(HELLO_TIMEOUT));
    let (ui_lock, build_seq) = match hello(shared, &conn, &mut reader) {
        Hello::Accepted { ui_lock, build_seq } => {
            if ui_lock.is_some() {
                crate::merge_removal::connected(shared, conn.id);
            }
            (ui_lock, build_seq)
        }
        Hello::Refused {
            may_upgrade: Some(build_seq),
        } => {
            after_refusal(shared, &conn, &mut reader, build_seq, shutdown);
            conn.close_when_drained();
            return;
        }
        Hello::Refused { may_upgrade: None } | Hello::Dropped => {
            conn.close_when_drained();
            return;
        }
    };
    let _ = reader.get_ref().set_read_timeout(None);
    let mut routes: HashMap<SubId, Route> = HashMap::new();
    let mut worker = None;
    let weak = Arc::downgrade(shared);
    while let Ok(Some(payload)) = wire::read_payload(&mut reader) {
        let msg = match wire::decode::<ClientMsg>(&payload) {
            Ok(msg) => msg,
            Err(e) => {
                // An action or fetch this chasmd doesn't know is still
                // answered.
                match wire::routing(&payload) {
                    Some(wire::Routing::Act { action_id }) => {
                        conn.push_global(ServerMsg::Ack {
                            action_id,
                            result: ActResult::Rejected {
                                reason: Rejection::Unsupported {},
                            },
                        });
                        continue;
                    }
                    Some(wire::Routing::Fetch { req }) => {
                        conn.push_global(ServerMsg::FetchResult {
                            req,
                            body: Err(FetchError::Internal {
                                message: format!("this chasmd doesn't support it: {e}"),
                            }),
                        });
                        continue;
                    }
                    Some(wire::Routing::Ctl { req }) => {
                        let message = format!("this chasmd doesn't support it: {e}");
                        conn.push_global(ServerMsg::CtlResult {
                            req,
                            response: Box::new(chasm_protocol::ctl::Response::Error(message)),
                        });
                        continue;
                    }
                    _ => {}
                }
                eprintln!("chasmd: closing a connection that sent {e}");
                break;
            }
        };
        if !handle(
            &weak,
            &conn,
            &mut routes,
            &mut worker,
            build_seq,
            msg,
            shutdown,
        ) {
            break;
        }
    }
    drop(ui_lock);
    // What was queued, such as a refusal, still goes out.
    conn.close_when_drained();
    shared.worktree_ops.connection_closed();
    shared.publish(GlobalMsg::Closed(conn.id));
    shared.jobs(JobsMsg::Closed(conn.id));
    if routes.values().any(|r| matches!(r, Route::StatusBar)) {
        shared.status_bar().tell(StatusBarMsg::Closed(conn.id));
    }
    shared.devices.closed(conn.id);
    if routes.values().any(|r| matches!(r, Route::Review)) {
        shared.reviews().tell(ReviewMsg::Closed(conn.id));
    }
    crate::merge_removal::closed(shared, conn.id);
    let sessions: std::collections::HashSet<String> = routes
        .into_values()
        .filter_map(|r| match r {
            Route::Session(session) => Some(session),
            Route::Global
            | Route::Jobs
            | Route::StatusBar
            | Route::Devices
            | Route::Review
            | Route::Gone => None,
        })
        .collect();
    for session in sessions {
        shared.engine().closed(&session, conn.id);
    }
}

/// Handles one message of an accepted connection; `false` ends it.
fn handle(
    shared: &Weak<Shared>,
    conn: &Arc<Conn>,
    routes: &mut HashMap<SubId, Route>,
    worker: &mut Option<Worker>,
    build_seq: u64,
    msg: ClientMsg,
    shutdown: &Sender<()>,
) -> bool {
    let Some(shared) = shared.upgrade() else {
        return false;
    };
    match msg {
        ClientMsg::Hello { .. } => return false,
        ClientMsg::Subscribe { sub, .. } if routes.contains_key(&sub) => {
            eprintln!("chasmd: closing a connection that reused subscription {sub:?}");
            return false;
        }
        ClientMsg::Subscribe { sub, topic } => match topic {
            topic @ (Topic::Index {} | Topic::Workspace {}) => {
                routes.insert(sub, Route::Global);
                shared.publish(GlobalMsg::Subscribe {
                    conn: conn.clone(),
                    sub,
                    topic,
                });
            }
            Topic::Jobs {} => {
                routes.insert(sub, Route::Jobs);
                shared.jobs(JobsMsg::Subscribe {
                    conn: conn.clone(),
                    sub,
                });
            }
            Topic::StatusBar {} => {
                routes.insert(sub, Route::StatusBar);
                shared.status_bar().tell(StatusBarMsg::Subscribe {
                    conn: conn.clone(),
                    sub,
                });
            }
            Topic::PullReview { worktree } => {
                routes.insert(sub, Route::Review);
                shared.reviews().tell(ReviewMsg::Subscribe {
                    conn: conn.clone(),
                    sub,
                    worktree,
                });
            }
            Topic::Devices {} => {
                routes.insert(sub, Route::Devices);
                shared.devices.subscribe(conn.clone(), sub);
            }
            Topic::Live { ref session } | Topic::Timeline { ref session, .. } => {
                let session = session.to_string();
                routes.insert(sub, Route::Session(session.clone()));
                shared
                    .engine()
                    .subscribe(&session, conn.clone(), sub, topic);
            }
        },
        ClientMsg::Unsubscribe { sub } => match routes.insert(sub, Route::Gone) {
            Some(Route::Global) => shared.publish(GlobalMsg::Unsubscribe { conn: conn.id, sub }),
            Some(Route::Session(session)) => shared.engine().unsubscribe(&session, conn, sub),
            Some(Route::Jobs) => shared.jobs(JobsMsg::Unsubscribe { conn: conn.id, sub }),
            Some(Route::StatusBar) => {
                let conn = conn.id;
                (shared.status_bar()).tell(StatusBarMsg::Unsubscribe { conn, sub });
            }
            Some(Route::Devices) => shared.devices.unsubscribe(conn.id, sub),
            Some(Route::Review) => {
                let conn = conn.id;
                (shared.reviews()).tell(ReviewMsg::Unsubscribe { conn, sub });
            }
            Some(Route::Gone) => {}
            None => {
                routes.remove(&sub);
            }
        },
        ClientMsg::LoadOlder { sub, cursor, until } => {
            if let Some(Route::Session(session)) = routes.get(&sub) {
                shared
                    .engine()
                    .load_older(session, conn.clone(), sub, cursor, until);
            }
        }
        ClientMsg::Fetch { req, what } => {
            handle_fetch(&shared, conn, req, what);
        }
        ClientMsg::Act { action_id, action } => {
            worker
                .get_or_insert_with(|| Worker::spawn(Arc::downgrade(&shared), conn.clone()))
                .send(action_id, action);
        }
        ClientMsg::ShutdownForUpgrade { build_seq: asked } => {
            shutdown_for_upgrade(&shared, conn, asked.min(build_seq), shutdown);
            return false;
        }
        ClientMsg::Ctl { req, request } => {
            ctl::spawn(
                shared.clone(),
                conn.clone(),
                req,
                *request,
                shutdown.clone(),
            );
        }
        ClientMsg::Focused {} => shared.focused(),
        ClientMsg::MachineReply { id, result } => shared.publish(GlobalMsg::MachineReply {
            conn: conn.id,
            id,
            result: *result,
        }),
        ClientMsg::BrowserReply { call, result } => shared.publish(GlobalMsg::BrowserReply {
            conn: conn.id,
            call,
            result,
        }),
        ClientMsg::WatchJobs {
            worktrees,
            all,
            ports,
        } => shared.jobs(JobsMsg::Watch {
            conn: conn.id,
            worktrees,
            all,
            ports,
        }),
        ClientMsg::Showing {
            worktrees,
            sessions,
            terminals,
        } => crate::merge_removal::showing(&shared, conn.id, worktrees, sessions, terminals),
        // Only the app has a window the user is in.
        ClientMsg::StatusFocus { focus } => {
            if conn.is_app() {
                shared.status_bar().tell(StatusBarMsg::Focus(focus));
            }
        }
    }
    true
}

/// How a connection's `Hello` went.
enum Hello {
    /// An app's connection holds the UI lock.
    Accepted {
        ui_lock: Option<File>,
        build_seq: u64,
    },
    /// The build to judge a `ShutdownForUpgrade` by, if the client may
    /// still ask.
    Refused { may_upgrade: Option<u64> },
    /// No `Hello` came.
    Dropped,
}

/// What a queued request does if its client disconnects before a worker starts it.
#[derive(Clone, Copy)]
pub(super) enum Disconnect {
    /// Read-only work: skip running it when the client is already gone.
    Skip,
    /// Side-effecting or caller-aware work: still run its own logic.
    Complete,
}

/// Ensures an admitted request running on a worker always answers the client
/// with one terminal message, even if the work closure panics.
struct ReplyGuard<E: FnOnce(&str) -> ServerMsg> {
    conn: Arc<Conn>,
    error: Option<E>,
}

impl<E: FnOnce(&str) -> ServerMsg> ReplyGuard<E> {
    fn send(&mut self, msg: ServerMsg) {
        if self.error.take().is_some() {
            self.conn.push_global(msg);
        }
    }

    fn skip(&mut self) {
        self.error = None;
    }
}

impl<E: FnOnce(&str) -> ServerMsg> Drop for ReplyGuard<E> {
    fn drop(&mut self) {
        if let Some(error) = self.error.take()
            && !self.conn.is_closed()
        {
            self.conn.push_global(error("internal error"));
        }
    }
}

/// Runs `work` on `pool` (leaving at least `reserve` waiting slots free) and
/// pushes one terminal [`ServerMsg`] on `conn`. Overload, shutdown
/// cancellation, and panics all produce an explicit error via `error` without
/// running `work` inline.
pub(super) fn submit_reply<T>(
    pool: &Arc<Pool>,
    reserve: usize,
    conn: &Arc<Conn>,
    disconnect: Disconnect,
    work: impl FnOnce() -> T + Send + 'static,
    reply: impl FnOnce(T) -> ServerMsg + Send + 'static,
    error: impl Fn(&str) -> ServerMsg + Send + Sync + 'static,
) {
    let error = Arc::new(error);
    let run_conn = conn.clone();
    let run_err = error.clone();
    let cancel_conn = conn.clone();
    let cancel_err = error.clone();
    let submitted = pool.try_submit_with_cancel(
        reserve,
        Box::new(move || {
            let mut guard = ReplyGuard {
                conn: run_conn,
                error: Some(move |msg: &str| run_err(msg)),
            };
            if matches!(disconnect, Disconnect::Skip) && guard.conn.is_closed() {
                guard.skip();
                return;
            }
            let out = work();
            guard.send(reply(out));
        }),
        Box::new(move || {
            if !cancel_conn.is_closed() {
                cancel_conn.push_global(cancel_err(crate::pool::SubmitError::Closed.message()));
            }
        }),
    );
    if let Err(err) = submitted {
        conn.push_global(error(err.message()));
    }
}

/// Ends a `FilesMoved` watch registration on every exit path (queue overload,
/// disconnect skip, shutdown cancellation, panic, or normal completion).
struct AskedGuard {
    watches: Arc<crate::fs_watch::Watches>,
    asked: crate::fs_watch::Asked,
}

impl Drop for AskedGuard {
    fn drop(&mut self) {
        self.watches.end(self.asked);
    }
}

/// Routes a `ClientMsg::Fetch` to its owning service, pool, or session actor
/// in a single exhaustive match.
fn handle_fetch(shared: &Arc<Shared>, conn: &Arc<Conn>, req: FetchId, what: FetchReq) {
    let session_fetch = |session: SessionId, what: SessionFetch| {
        if !shared
            .engine()
            .fetch(&session.to_string(), conn.clone(), req, what)
        {
            conn.push_global(ServerMsg::FetchResult {
                req,
                body: Err(FetchError::NotFound {}),
            });
        }
    };
    match what {
        what @ (FetchReq::SearchHistory { .. }
        | FetchReq::BrowseHistory { .. }
        | FetchReq::HistorySession { .. }
        | FetchReq::HistoryMessages { .. }
        | FetchReq::HistoryDeletion { .. }) => {
            let conn = conn.clone();
            let id = conn.id;
            shared.history.search(
                id,
                what,
                Box::new(move |body| {
                    conn.push_global(ServerMsg::FetchResult { req, body });
                }),
            );
        }
        FetchReq::Usage { query } => {
            let conn = conn.clone();
            shared.usage.ask(
                conn.id,
                query,
                Box::new(move |body| {
                    conn.push_global(ServerMsg::FetchResult { req, body });
                }),
            );
        }
        FetchReq::FindMessage {
            session, ref find, ..
        } => {
            // The index says what the message is, then the session's actor
            // where its timeline shows it.
            let (find, shared_then, conn) = (find.clone(), shared.clone(), conn.clone());
            let id = conn.id;
            shared.history.search(
                id,
                what,
                Box::new(move |body| {
                    let message = match body {
                        Ok(FetchBody::HistoryMessages { messages, .. }) => {
                            messages.into_iter().next()
                        }
                        Ok(_) => None,
                        Err(e) => {
                            conn.push_global(ServerMsg::FetchResult { req, body: Err(e) });
                            return;
                        }
                    };
                    let asked = message.is_some_and(|m| {
                        let wanted = find_message::Wanted {
                            user: m.user,
                            at_ms: m.at_ms,
                            text: m.text,
                            find,
                        };
                        shared_then.engine().fetch(
                            &session.to_string(),
                            conn.clone(),
                            req,
                            SessionFetch::Read(SessionRead::FindMessage(wanted)),
                        )
                    });
                    if !asked {
                        let body = Err(FetchError::NotFound {});
                        conn.push_global(ServerMsg::FetchResult { req, body });
                    }
                }),
            );
        }
        FetchReq::PromptHistory { sessions, limit } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::prompts::recall(&job_shared.db(), &sessions, limit)
                        .map(|prompts| FetchBody::PromptHistory { prompts })
                        .map_err(|e| FetchError::Internal {
                            message: e.to_string(),
                        })
                },
            );
        }
        FetchReq::Ci { session, command } => {
            let job = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Complete,
                move || {
                    crate::ci::command(&job, session, command)
                        .map(|text| FetchBody::Ci { text })
                        .map_err(|message| FetchError::Internal { message })
                },
            );
        }
        FetchReq::Automation {
            automation,
            before,
            limit,
        } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::automation::fetch(&job_shared, &automation, before.as_ref(), limit),
            );
        }
        FetchReq::Wakeups { session } => {
            // Asking the actor can start it and replay its log.
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    let id = session.to_string();
                    if !job_shared.engine().exists(&id) {
                        return Err(FetchError::NotFound {});
                    }
                    // The session's actor answers before the database is held.
                    let live = job_shared.engine().live(&id).ok();
                    let db = job_shared.db();
                    crate::schedule::list_tracked(&db, &id)
                        .map(|tracked| match &live {
                            Some(live) => crate::schedule::started(&tracked, live),
                            None => tracked.into_iter().map(|t| t.wakeup).collect(),
                        })
                        .map(|wakeups| FetchBody::Wakeups { wakeups })
                        .map_err(|e| FetchError::Internal {
                            message: e.to_string(),
                        })
                },
            );
        }
        what @ (FetchReq::Watches { .. }
        | FetchReq::Watch { .. }
        | FetchReq::WatchFindings { .. }) => watches::fetch(shared, conn, req, what),
        what @ (FetchReq::InspectWorktree { .. }
        | FetchReq::CleanupCandidates { .. }
        | FetchReq::WorktreeSize { .. }) => {
            // Hashes checkouts and walks history on the bounded inspections pool.
            let job_shared = shared.clone();
            let caller = conn.caller();
            submit_fetch(
                &shared.pools.inspections,
                conn,
                req,
                Disconnect::Skip,
                move || match &what {
                    FetchReq::CleanupCandidates { project } => {
                        Ok(crate::cleanup::candidates(&job_shared, project.as_ref()))
                    }
                    FetchReq::WorktreeSize { worktree, fresh } => {
                        crate::cleanup::size(&job_shared, worktree, *fresh)
                            .map(|size| FetchBody::WorktreeSize { size })
                    }
                    _ => crate::worktree::fetch(&job_shared, &what, caller),
                },
            );
        }
        FetchReq::MoveOptions { session } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::worktree::move_options(&job_shared, session),
            );
        }
        what @ (FetchReq::RemovedWorktrees { .. }
        | FetchReq::PullRequests { .. }
        | FetchReq::Branches { .. }
        | FetchReq::CheckoutBranches { .. }
        | FetchReq::MissingEnv { .. }
        | FetchReq::WorktreeLog { .. }) => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::worktree::fetch(&job_shared, &what, None),
            );
        }
        FetchReq::GitState { worktree } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::worktree::git::state(&job_shared, &worktree),
            );
        }
        FetchReq::GithubInbox { project } => {
            // Read again for the next one; this answers with what is known.
            let _ = (shared.publisher.inbox).send(inbox::InboxMsg::Opened(project.clone()));
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::github_inbox::fetch(&job_shared, &project),
            );
        }
        FetchReq::GithubReferences { project, find } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::github_inbox::references(&job_shared, &project, find.as_deref()),
            );
        }
        FetchReq::StartModels { harness, cwd } => {
            let job_shared = shared.clone();
            submit_fetch(&shared.pools.mcp, conn, req, Disconnect::Skip, move || {
                crate::harness::start_models(&job_shared, harness, std::path::Path::new(&cwd))
            });
        }
        FetchReq::StartDefaults {
            project,
            cwd,
            harness,
            model,
            wait,
        } => {
            let job_shared = shared.clone();
            let pool = match wait {
                true => &shared.pools.mcp,
                false => &shared.pools.fetches,
            };
            submit_fetch(pool, conn, req, Disconnect::Skip, move || {
                let (cwd, model) = (cwd.as_deref(), model.as_deref());
                crate::harness::start_defaults(&job_shared, &project, cwd, harness, model, wait)
            });
        }
        FetchReq::Interaction {
            session,
            request,
            decision,
        } => {
            let job_shared = shared.clone();
            let client = conn.clone();
            let expires = std::time::SystemTime::now() + crate::mcp::RPC_TIMEOUT;
            let disconnect = if matches!(decision, chasm_protocol::interaction::Decision::Inspect) {
                Disconnect::Skip
            } else {
                Disconnect::Complete
            };
            submit_fetch(
                &shared.pools.interactions,
                conn,
                req,
                disconnect,
                move || {
                    crate::mcp::interaction(
                        &job_shared,
                        session,
                        request,
                        decision,
                        expires,
                        || client.is_closed(),
                    )
                },
            );
        }
        FetchReq::Mcp {
            session,
            run,
            sign_in,
            callback,
        } => {
            let job_shared = shared.clone();
            let disconnect = if sign_in.is_none() && callback.is_none() {
                Disconnect::Skip
            } else {
                Disconnect::Complete
            };
            submit_fetch(&shared.pools.mcp, conn, req, disconnect, move || {
                crate::mcp::fetch(&job_shared, session, run, sign_in, callback)
            });
        }
        FetchReq::RewindPreview { session, to } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.changes,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::rewind::preview(&job_shared, session, &to)
                        .map(|preview| FetchBody::RewindPreview { preview })
                },
            );
        }
        FetchReq::SessionInfo { session } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::session_info::info(&job_shared, session).map(|info| {
                        FetchBody::SessionInfo {
                            info: Box::new(info),
                        }
                    })
                },
            );
        }
        what @ (FetchReq::Changes { .. }
        | FetchReq::ChangedFile { .. }
        | FetchReq::UnchangedLines { .. }
        | FetchReq::PlaceThreads { .. }) => {
            let deadline = crate::changes::deadline();
            let job_shared = shared.clone();
            let listed = what.clone();
            submit_fetch(
                &shared.pools.changes,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    let body = crate::changes::fetch(&job_shared, &what, deadline);
                    crate::changes::warm_neighbours(&job_shared, &what, &body);
                    body
                },
            );
            crate::changes::warm_patches(shared, &listed);
        }
        FetchReq::WorktreeHistory { worktree, session } => {
            let deadline = crate::changes::deadline();
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.changes,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::worktree_history::fetch(&job_shared, &worktree, session, deadline).map(
                        |history| FetchBody::WorktreeHistory {
                            history: Box::new(history),
                        },
                    )
                },
            );
        }
        FetchReq::FilesMoved { worktree, seen } => {
            // Asked synchronously so an immediate `FilesMovedEnd` finds it;
            // `guard` ensures cleanup on rejection, disconnect, shutdown, or panic.
            let asked = (conn.id, req.0);
            shared.watches.ask(asked);
            let guard = AskedGuard {
                watches: shared.watches.clone(),
                asked,
            };
            let job_shared = shared.clone();
            let gone_conn = conn.clone();
            submit_fetch(
                &shared.pools.file_watches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    let _guard = guard;
                    let gone = || gone_conn.is_closed() || job_shared.pools.is_closed();
                    crate::changes::files_moved(&job_shared, &worktree, seen, asked, &gone)
                },
            );
        }
        FetchReq::FilesMovedEnd { req: ended } => {
            shared.watches.end((conn.id, ended.0));
            conn.push_global(ServerMsg::FetchResult {
                req,
                body: Ok(FetchBody::FilesMovedEnded {}),
            });
        }
        FetchReq::HostInfo {} => {
            conn.push_global(ServerMsg::FetchResult {
                req,
                body: Ok(FetchBody::HostInfo {
                    info: Box::new(shared.host_info()),
                }),
            });
        }
        FetchReq::PopupOutput { terminal } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::terminal::popup_output(&job_shared, terminal)
                        .map(|text| FetchBody::PopupOutput { text })
                },
            );
        }
        FetchReq::RunScript { call } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.ctl_scripts,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::script::run(&job_shared, &call, crate::script::Definition::Given)
                        .map(|()| FetchBody::RunScript {})
                        .map_err(|message| FetchError::Internal { message })
                },
            );
        }
        FetchReq::ConfigFile {} => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    (job_shared.settings.ensure_file())
                        .map(|path| FetchBody::ConfigFile { path })
                        .map_err(|message| FetchError::Internal { message })
                },
            );
        }
        FetchReq::LaunchStatus { request_id } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::remote::launch_status(&job_shared.db(), request_id)
                        .map(|status| FetchBody::LaunchStatus { request_id, status })
                },
            );
        }
        FetchReq::ActivitySince { after_seq, limit } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::remote::activity_since(&mut job_shared.db(), after_seq, limit),
            );
        }
        FetchReq::BrowseDirectory { path, after, limit } => {
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::remote::browse_directory(&path, after.as_deref(), limit),
            );
        }
        FetchReq::ProjectFolders {} => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::project_files::folders(&job_shared),
            );
        }
        FetchReq::FileFacts { paths } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::project_files::facts(&job_shared, &paths),
            );
        }
        FetchReq::NamedCommits { worktree, hashes } => {
            let deadline = crate::changes::deadline();
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.changes,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    crate::worktree_history::named(&job_shared, &worktree, &hashes, deadline)
                        .map(|commits| FetchBody::NamedCommits { commits })
                },
            );
        }
        FetchReq::ValidateCheckout { path } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    let config = job_shared.settings.config();
                    let tools = crate::worktree::tools(&job_shared)
                        .unwrap_or_else(|_| chasm_catalog::Tools::inherit());
                    crate::remote::validate_checkout(&job_shared.db(), &config, &tools, &path)
                },
            );
        }
        FetchReq::Transfer { query } => {
            let job_shared = shared.clone();
            submit_fetch(
                &shared.pools.fetches,
                conn,
                req,
                Disconnect::Skip,
                move || crate::transfer::fetch(&job_shared, &query),
            );
        }
        FetchReq::Repos {} => {
            // Each listing opens chasm.sqlite and history.sqlite. SQLite
            // can keep both descriptors for reuse after the readers close.
            let paths = shared.paths.clone();
            let config = shared.settings.config();
            submit_fetch(
                &shared.pools.repo_listings,
                conn,
                req,
                Disconnect::Skip,
                move || crate::repos::list(&paths, &config),
            );
        }
        FetchReq::RootPreview { path } => {
            let config = shared.settings.config();
            submit_fetch(
                &shared.pools.repo_listings,
                conn,
                req,
                Disconnect::Skip,
                move || {
                    let preview = crate::repos::preview(&config, std::path::Path::new(&path));
                    Ok(FetchBody::RootPreview { preview })
                },
            );
        }
        FetchReq::Secret { session, request } => {
            session_fetch(session, SessionFetch::Secret(request));
        }
        FetchReq::ItemContent {
            session,
            item,
            offset,
            max,
        } => {
            session_fetch(
                session,
                SessionFetch::Read(SessionRead::ItemContent { item, offset, max }),
            );
        }
        FetchReq::ToolImage {
            session,
            item,
            index,
        } => {
            session_fetch(
                session,
                SessionFetch::Read(SessionRead::ToolImage { item, index }),
            );
        }
        FetchReq::Peek {
            session,
            tail,
            preview,
            before,
        } => {
            session_fetch(
                session,
                SessionFetch::Read(SessionRead::Peek {
                    tail,
                    preview,
                    before,
                }),
            );
        }
        FetchReq::SessionPrompts { session, before } => {
            session_fetch(
                session,
                SessionFetch::Read(SessionRead::SessionPrompts { before }),
            );
        }
        FetchReq::FindSending { session, prompt } => {
            session_fetch(
                session,
                SessionFetch::Read(SessionRead::FindSending { prompt }),
            );
        }
        FetchReq::RequestOutcome {
            session,
            request,
            whole,
        } => {
            session_fetch(
                session,
                SessionFetch::Read(SessionRead::RequestOutcome { request, whole }),
            );
        }
    }
}

/// Runs `work` on `pool` and sends its result as the answer to fetch `req`.
/// When `pool` is saturated, closed, or cannot spawn a worker, answers
/// immediately with [`FetchError::Internal`] without running `work` inline.
fn submit_fetch(
    pool: &Arc<Pool>,
    conn: &Arc<Conn>,
    req: FetchId,
    disconnect: Disconnect,
    work: impl FnOnce() -> Result<FetchBody, FetchError> + Send + 'static,
) {
    submit_reply(
        pool,
        0,
        conn,
        disconnect,
        work,
        move |body| ServerMsg::FetchResult { req, body },
        move |message| ServerMsg::FetchResult {
            req,
            body: Err(FetchError::Internal {
                message: message.to_owned(),
            }),
        },
    );
}

/// Reads the `Hello` and welcomes or refuses it.
fn hello(shared: &Arc<Shared>, conn: &Arc<Conn>, reader: &mut impl Read) -> Hello {
    let Ok(Some(ClientMsg::Hello {
        protocol_min,
        protocol_max,
        channel,
        client,
        build_seq,
        ..
    })) = wire::read::<ClientMsg>(reader)
    else {
        return Hello::Dropped;
    };
    let ours = shared.paths.channel.to_string();
    let refusal = if channel != ours {
        Some(Refusal::WrongChannel { channel: ours })
    } else if !(protocol_min..=protocol_max).contains(&PROTOCOL) {
        Some(Refusal::Protocol {
            min: PROTOCOL,
            max: PROTOCOL,
            build_id: chasm_build::BUILD_ID.to_owned(),
            build_seq: chasm_build::BUILD_SEQ,
        })
    } else {
        None
    };
    if let Some(reason) = refusal {
        let may_upgrade = matches!(reason, Refusal::Protocol { .. }).then_some(build_seq);
        conn.push_global(ServerMsg::Refused { reason });
        return Hello::Refused { may_upgrade };
    }
    let ui_lock = match client {
        ClientKind::App => match ui_lock(shared) {
            Some(lock) => {
                conn.set_app();
                Some(lock)
            }
            None => {
                conn.push_global(ServerMsg::Refused {
                    reason: Refusal::UiLocked {},
                });
                return Hello::Refused { may_upgrade: None };
            }
        },
        ClientKind::Ctl => None,
    };
    let (done, welcomed) = mpsc::channel();
    shared.publish(GlobalMsg::Welcome {
        conn: conn.clone(),
        protocol: PROTOCOL,
        done,
    });
    if welcomed.recv().is_err() {
        return Hello::Dropped;
    }
    Hello::Accepted { ui_lock, build_seq }
}

/// Takes the channel's UI lock without waiting; `None` if an app holds it.
fn ui_lock(shared: &Shared) -> Option<File> {
    let file = chasm_core::os::private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(shared.paths.data_dir.join(UI_LOCK))
        .inspect_err(|e| eprintln!("chasmd: cannot open {UI_LOCK}: {e}"))
        .ok()?;
    // The lock of an app that just disconnected goes once its connection
    // is torn down, which may trail the app's reconnect.
    let deadline = Instant::now() + UI_LOCK_WAIT;
    loop {
        if file.try_lock().is_ok() {
            return Some(file);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// After a refused `Hello` from `build_seq`, waits for a
/// `ShutdownForUpgrade`.
fn after_refusal(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    reader: &mut impl Read,
    build_seq: u64,
    shutdown: &Sender<()>,
) {
    if let Ok(Some(ClientMsg::ShutdownForUpgrade { build_seq: asked })) = wire::read(reader) {
        shutdown_for_upgrade(shared, conn, asked.min(build_seq), shutdown);
    }
}

/// Stops chasmd for a build at least as new as this one; refuses an older
/// one.
fn shutdown_for_upgrade(shared: &Shared, conn: &Conn, build_seq: u64, shutdown: &Sender<()>) {
    if build_seq < chasm_build::BUILD_SEQ {
        conn.push_global(ServerMsg::Refused {
            reason: Refusal::OlderBuild {
                build_seq: chasm_build::BUILD_SEQ,
            },
        });
        return;
    }
    shared.stop();
    conn.close_when_drained();
    let _ = shutdown.send(());
}

#[cfg(test)]
mod tests {
    use chasm_model::{
        InterruptReason, OpenRequest, RateLimitEpisode, Request, RequestId, RunSeq, TurnEnd, TurnId,
    };

    use super::*;

    fn session() -> SessionId {
        "01M91M5TCT9HJRT52DHQ2HS1QE".parse().unwrap()
    }

    fn turn(n: u32) -> TurnId {
        TurnId { run: RunSeq(1), n }
    }

    /// A running run whose turn 1 ended at 100 as `outcome`.
    fn ended(outcome: TurnOutcome) -> LiveState {
        LiveState {
            run: RunState::Running { run: RunSeq(1) },
            last_turn: Some(turn(1)),
            last_turn_end: Some(TurnEnd {
                turn: turn(1),
                outcome,
                since_ms: 0,
                at_ms: 100,
            }),
            ..LiveState::default()
        }
    }

    fn request(provider: &str, opened_ms: i64) -> OpenRequest {
        OpenRequest {
            id: RequestId {
                run: RunSeq(1),
                provider: provider.into(),
            },
            req: Request::Approval {
                tool: "Bash".into(),
                input: serde_json::Value::Null,
                item: None,
                always: None,
                options: None,
                subagent: None,
                flagged: None,
            },
            opened_ms,
        }
    }

    fn control(seen: Option<TurnId>) -> Control {
        Control {
            seen,
            ..Control::default()
        }
    }

    fn effective(
        live: &LiveState,
        seen: Option<TurnId>,
        now_ms: i64,
    ) -> Option<EffectiveAttention> {
        SessionFacts::from_live(&session(), live, 0)
            .with_control(&session(), live, &control(seen))
            .effective_at(now_ms)
            .cloned()
    }

    #[test]
    fn prompts_on_their_way_settle_inline_questions_as_the_transcript_will() {
        let mut live = LiveState::default();
        let asked = |id: &str| chasm_model::PendingQuestion {
            id: id.into(),
            asked_ms: 42,
            title: "Which?".into(),
            options: Vec::new(),
        };
        live.pending_questions = vec![asked("a"), asked("b")];
        let question = |id: &str| chasm_model::AsyncQuestion {
            id: id.into(),
            title: "Which?".into(),
            options: Vec::new(),
        };
        let open = |queued: &[&str], unwritten: &[&str]| {
            let control = Control {
                queued: (queued.iter())
                    .map(|text| chasm_protocol::QueuedPrompt {
                        source: None,
                        editable: true,
                        action: "01JEB6Q8Z3M4N5P6Q7R8S9T0A1".parse().unwrap(),
                        text: (*text).into(),
                        attachments: Vec::new(),
                        mode: chasm_protocol::SendMode::Queue,
                        queued_ms: 400,
                    })
                    .collect(),
                unwritten: unwritten.iter().map(|t| (*t).into()).collect(),
                ..Control::default()
            };
            SessionFacts::from_live(&session(), &live, 0)
                .with_control(&session(), &live, &control)
                .in_force_at(0)
                .map(|a| a.cause_id.rsplit(':').next().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let reply = |id: &str| chasm_model::async_questions::reply(&question(id), "yes");
        assert_eq!(open(&[], &[]), ["a", "b"]);
        assert_eq!(open(&[&reply("a")], &[]), ["b"]);
        assert_eq!(open(&[], &[&reply("b")]), ["a"]);
        assert_eq!(open(&[&reply("a")], &[&reply("b")]), Vec::<String>::new());
        assert_eq!(open(&["never mind"], &[]), Vec::<String>::new());
        assert_eq!(open(&[], &["never mind"]), Vec::<String>::new());
        assert_eq!(open(&["/compact"], &[]), ["a", "b"]);
    }

    #[test]
    fn turn_outcomes_draw_their_own_attention() {
        let s = session();
        let done = effective(&ended(TurnOutcome::Completed {}), None, 0).unwrap();
        assert_eq!(done.rank, AttentionRank::FinishedUnread);
        assert_eq!(done.reason, AttentionReason::TurnCompleted {});
        assert_eq!(done.cause_id, format!("turn:{s}:1:1"));
        assert_eq!(done.cause_ms, 100);
        // Seeing it clears it.
        let live = ended(TurnOutcome::Completed {});
        assert_eq!(effective(&live, Some(turn(1)), 0), None);

        // An ordinary interruption draws none.
        let live = ended(TurnOutcome::Interrupted {});
        assert_eq!(effective(&live, None, 0), None);

        // Seeing a failure clears attention but preserves the outcome.
        let live = ended(TurnOutcome::Error {
            message: "overloaded".into(),
        });
        let failed = effective(&live, None, 0).unwrap();
        assert_eq!(failed.rank, AttentionRank::NeedsYou);
        assert_eq!(
            failed.reason,
            AttentionReason::TurnFailed {
                message: "overloaded".into()
            }
        );
        let seen =
            SessionFacts::from_live(&s, &live, 0).with_control(&s, &live, &control(Some(turn(1))));
        assert!(seen.last_turn_failed);
        assert!(seen.effective_at(0).is_none());
    }

    #[test]
    fn a_limit_is_waited_out_then_needs_the_user_unless_chasm_continues() {
        let s = session();
        let run = RunSeq(1);
        let mut live = ended(TurnOutcome::Error {
            message: "limit".into(),
        });
        live.run = RunState::Running { run };
        live.last_turn = Some(turn(1));
        live.rate_limit_rejection = Some(RateLimitEpisode {
            run,
            offset: 640,
            since_ms: 50,
            resets_at_ms: Some(1_000),
        });
        let facts = |live: &LiveState, control: &Control, auto_continue| {
            let mut facts = SessionFacts::from_live(&s, live, 0).with_control(&s, live, control);
            facts.auto_continue = auto_continue;
            facts
        };
        let waits = |continues| {
            Some(chasm_protocol::UsageLimit {
                resets_at_ms: 1_000,
                continues,
            })
        };
        let latest = crate::auto_continue::latest(1_000);

        // A request comes first, whatever else holds.
        let mut asking = live.clone();
        asking.open_requests = vec![request("perm-1", 200), request("perm-2", 300)];
        let first = facts(&asking, &control(None), true);
        let first = first.effective_at(0).unwrap();
        assert_eq!(first.cause_id, format!("req:{s}:1:perm-1"));

        // Chasm doesn't continue it: the user's from the reset on, whether
        // or not they saw it fail.
        let prompted = Control {
            prompted_ms: Some(60),
            ..control(None)
        };
        for (control, auto_continue) in [
            (control(None), false),
            (control(Some(turn(1))), false),
            (prompted, true),
        ] {
            let facts = facts(&live, &control, auto_continue);
            assert_eq!(facts.effective_at(999), None);
            assert_eq!(facts.usage_limit_at(999), waits(false));
            assert_eq!(facts.next_lapse(999), Some(1_000));
            let over = facts.effective_at(1_000).unwrap();
            assert_eq!(over.rank, AttentionRank::NeedsYou);
            assert_eq!(
                over.reason,
                AttentionReason::RateLimited {
                    resets_at_ms: Some(1_000)
                }
            );
            assert_eq!(over.cause_id, format!("limit:{s}:1:640"));
            assert_eq!(over.cause_ms, 1_000);
            assert_eq!(facts.usage_limit_at(1_000), None);
            assert_eq!(facts.next_lapse(1_000), None);
            // A snooze made while it waited isn't ended by the reset.
            assert!(facts.snooze_baseline(0).contains(&over.cause_id));
        }

        // Chasm is to: nothing is asked between the reset and its prompt,
        // unless that never comes.
        let continued = facts(&live, &control(Some(turn(1))), true);
        for now in [0, 1_000, latest - 1] {
            assert_eq!(continued.effective_at(now), None);
            assert_eq!(continued.usage_limit_at(now), waits(true));
            assert_eq!(continued.next_lapse(now), Some(latest));
        }
        assert!(continued.effective_at(latest).is_some());

        // A turn that completed leaves nothing to continue.
        let mut done = live.clone();
        done.last_turn_end.as_mut().unwrap().outcome = TurnOutcome::Completed {};
        let done = facts(&done, &control(Some(turn(1))), true);
        assert_eq!(done.usage_limit_at(999), waits(false));
        assert_eq!(done.effective_at(999), None);
        assert_eq!(done.effective_at(1_000), None);

        // The end of its process changes nothing of the wait, whatever it
        // took along, unless the user asked for it.
        let mut gone = live.clone();
        gone.run = RunState::Ended {
            run,
            outcome: RunOutcome::Exited {
                status: None,
                signal: Some(15),
            },
            at_ms: 200,
            cut_turn: None,
            cut_tasks: true,
        };
        let waiting = facts(&gone, &control(Some(turn(1))), true);
        for now in [200, 1_000, latest - 1] {
            assert_eq!(waiting.effective_at(now), None);
            assert_eq!(waiting.usage_limit_at(now), waits(true));
        }
        // Never continued, as when the machine was off, it needs the user,
        // but not for ever.
        let over = waiting.effective_at(latest).unwrap();
        assert_eq!(over.cause_id, format!("limit:{s}:1:640"));
        let shown = 1_000 + ENDED_LIMIT_SHOWN.as_millis() as i64;
        let limit = |now| {
            (waiting.in_force_at(now))
                .any(|e| matches!(e.reason, AttentionReason::RateLimited { .. }))
        };
        assert!(limit(shown - 1) && !limit(shown));
        let stopped = Control {
            stopped: vec![run],
            ..control(Some(turn(1)))
        };
        let stopped = facts(&gone, &stopped, true);
        assert_eq!(stopped.usage_limit_at(200), None);
        assert_eq!(stopped.effective_at(latest), None);

        // With no reset time there is nothing to wait for.
        live.rate_limit_rejection.as_mut().unwrap().resets_at_ms = None;
        let unknown = facts(&live, &control(None), true);
        assert_eq!(unknown.usage_limit_at(0), None);
        let unknown = unknown.effective_at(0).unwrap();
        assert_eq!(unknown.rank, AttentionRank::NeedsYou);
        assert_eq!(
            unknown.reason,
            AttentionReason::RateLimited { resets_at_ms: None }
        );
        assert_eq!(unknown.cause_ms, 50);
    }

    #[test]
    fn failed_and_lost_runs_need_the_user() {
        let s = session();
        let run_ended = |outcome, cut_turn| LiveState {
            run: RunState::Ended {
                run: RunSeq(2),
                outcome,
                at_ms: 500,
                cut_turn,
                cut_tasks: false,
            },
            ..LiveState::default()
        };
        let cases = [
            (
                run_ended(
                    RunOutcome::SpawnFailed {
                        message: "no such file".into(),
                    },
                    None,
                ),
                Some((
                    AttentionReason::SpawnFailed {
                        message: "no such file".into(),
                    },
                    format!("run:{s}:2:failed"),
                )),
            ),
            (
                run_ended(
                    RunOutcome::Interrupted {
                        reason: InterruptReason::ShimCrash,
                    },
                    Some(turn(3)),
                ),
                Some((
                    AttentionReason::RunLost {
                        interrupt: Some(InterruptReason::ShimCrash),
                    },
                    format!("run:{s}:2:lost"),
                )),
            ),
            (
                run_ended(
                    RunOutcome::Exited {
                        status: None,
                        signal: Some(9),
                    },
                    Some(turn(3)),
                ),
                Some((
                    AttentionReason::RunLost { interrupt: None },
                    format!("run:{s}:2:lost"),
                )),
            ),
            (
                run_ended(
                    RunOutcome::Exited {
                        status: None,
                        signal: Some(15),
                    },
                    None,
                ),
                None,
            ),
            // Killed or lost while idle, it lost nothing.
            (
                run_ended(
                    RunOutcome::Interrupted {
                        reason: InterruptReason::HostRestart,
                    },
                    None,
                ),
                None,
            ),
            (
                run_ended(
                    RunOutcome::Exited {
                        status: Some(1),
                        signal: None,
                    },
                    None,
                ),
                None,
            ),
            // A background task died with it.
            (
                LiveState {
                    run: RunState::Ended {
                        run: RunSeq(2),
                        outcome: RunOutcome::Exited {
                            status: None,
                            signal: Some(9),
                        },
                        at_ms: 500,
                        cut_turn: None,
                        cut_tasks: true,
                    },
                    ..LiveState::default()
                },
                Some((
                    AttentionReason::RunLost { interrupt: None },
                    format!("run:{s}:2:lost"),
                )),
            ),
            (
                run_ended(
                    RunOutcome::Exited {
                        status: Some(0),
                        signal: None,
                    },
                    None,
                ),
                None,
            ),
        ];
        for (live, expected) in cases {
            let got = effective(&live, None, 0).map(|a| (a.reason, a.cause_id));
            assert_eq!(got, expected, "{live:?}");
            if let Some(a) = effective(&live, None, 0) {
                assert_eq!((a.rank, a.cause_ms), (AttentionRank::NeedsYou, 500));
            }
        }
    }

    #[test]
    fn a_run_the_user_stopped_is_not_lost() {
        let live = LiveState {
            run: RunState::Ended {
                run: RunSeq(2),
                outcome: RunOutcome::Exited {
                    status: None,
                    signal: Some(9),
                },
                at_ms: 500,
                cut_turn: Some(turn(3)),
                cut_tasks: false,
            },
            last_turn_end: Some(TurnEnd {
                turn: turn(2),
                outcome: TurnOutcome::Error {
                    message: "boom".into(),
                },
                since_ms: 0,
                at_ms: 400,
            }),
            ..LiveState::default()
        };
        let stopped = |runs: Vec<RunSeq>| {
            SessionFacts::from_live(&session(), &live, 0).with_control(
                &session(),
                &live,
                &Control {
                    stopped: runs,
                    ..Control::default()
                },
            )
        };
        // Another run's stop leaves this run's loss alone.
        let other = stopped(vec![RunSeq(1)]);
        assert!(matches!(
            other.effective_at(0).unwrap().reason,
            AttentionReason::RunLost { .. }
        ));
        // Its own stop hides the loss; the failed turn before it stays.
        let own = stopped(vec![RunSeq(2)]);
        let shown = own.effective_at(0).unwrap();
        assert!(matches!(shown.reason, AttentionReason::TurnFailed { .. }));
        assert!(matches!(
            own.status,
            SessionStatus::Ended { stopped: true, .. }
        ));
        // chasm's idle stop isn't the user's.
        let mut live = live;
        if let RunState::Ended { outcome, .. } = &mut live.run {
            *outcome = RunOutcome::IdleStopped {};
        }
        let idle = SessionFacts::from_live(&session(), &live, 0).with_control(
            &session(),
            &live,
            &Control {
                stopped: vec![RunSeq(2)],
                ..Control::default()
            },
        );
        assert!(matches!(
            idle.status,
            SessionStatus::Ended { stopped: false, .. }
        ));
    }

    /// A prompt sent to an idle agent takes it straight from idle to
    /// working: while it is queued for the scheduler, once it is sent and
    /// until its turn shows, and through that turn. Only a prompt chasmd
    /// holds leaves it idle with the prompt queued.
    #[test]
    fn a_prompt_sent_to_an_idle_agent_works_until_its_turn_starts() {
        let idle = ended(TurnOutcome::Completed {});
        let facts = |live: &LiveState, control: &Control| {
            SessionFacts::from_live(&session(), live, 300).with_control(&session(), live, control)
        };
        let queued = chasm_protocol::QueuedPrompt {
            source: None,
            editable: true,
            action: "01JEB6Q8Z3M4N5P6Q7R8S9T0A1".parse().unwrap(),
            text: "go on".into(),
            attachments: Vec::new(),
            mode: chasm_protocol::SendMode::Queue,
            queued_ms: 400,
        };
        let sent = crate::command::Sent {
            run: RunSeq(1),
            wait_turn: crate::command::turn_key(Some(turn(1))),
            queued_ms: 400,
            title: Some("go on".into()),
        };
        let shown = |f: &SessionFacts| {
            (
                f.status.clone(),
                f.queued,
                f.completed,
                f.clock,
                f.effective_at(0).cloned(),
            )
        };
        let working = |queued| {
            (
                SessionStatus::Working {},
                queued,
                false,
                Some(TurnClock::Working {
                    since_ms: 400,
                    prior_ms: 0,
                }),
                // The unread end of the turn before it goes, as its turn's
                // start takes it.
                None,
            )
        };
        let before = facts(&idle, &Control::default());
        assert_eq!(before.status, SessionStatus::Idle {});
        assert!(before.completed);
        assert_eq!(
            before.effective_at(0).unwrap().reason,
            AttentionReason::TurnCompleted {}
        );
        // Queued, sent and on its way: working from when it was sent.
        let queued_control = Control {
            queued: vec![queued.clone()],
            ..Control::default()
        };
        assert_eq!(shown(&facts(&idle, &queued_control)), working(1));
        let sent_control = Control {
            sent: Some(sent.clone()),
            unwritten: vec!["go on".into()],
            ..Control::default()
        };
        assert_eq!(shown(&facts(&idle, &sent_control)), working(0));
        let written = Control {
            sent: Some(sent.clone()),
            ..Control::default()
        };
        assert_eq!(shown(&facts(&idle, &written)), working(0));
        // Its turn shows: working by the evidence.
        let mut started = idle.clone();
        started.last_turn = Some(turn(2));
        started.turn = TurnState::Running {
            turn: turn(2),
            since_ms: 450,
            cause: chasm_model::TurnCause::Prompt {
                action: None,
                message: None,
            },
            work: chasm_model::WorkClock::Running {
                since_ms: 450,
                prior_ms: 0,
            },
        };
        assert_eq!(facts(&started, &written).status, SessionStatus::Working {});
        // Once that turn ended, the prompt sent behind turn 1 no longer
        // keeps it working.
        let mut after = idle.clone();
        after.last_turn = Some(turn(2));
        assert_eq!(facts(&after, &written).status, SessionStatus::Idle {});
        // Nor does one sent to another run.
        let other_run = Control {
            sent: Some(crate::command::Sent {
                run: RunSeq(2),
                ..sent
            }),
            ..Control::default()
        };
        assert_eq!(facts(&idle, &other_run).status, SessionStatus::Idle {});
        // A prompt chasmd holds waits, queued, in an idle session.
        let held = Control {
            held: true,
            ..queued_control
        };
        let held = facts(&idle, &held);
        assert_eq!((held.status, held.queued), (SessionStatus::Idle {}, 1));
    }

    #[test]
    fn a_prompt_waiting_for_the_first_run_is_activity() {
        let live = LiveState::default();
        let last = |control: &Control| {
            SessionFacts::from_live(&session(), &live, 100)
                .with_control(&session(), &live, control)
                .last_activity_ms
        };
        assert_eq!(last(&Control::default()), 100);
        let queued = Control {
            queued: vec![chasm_protocol::QueuedPrompt {
                source: None,
                editable: true,
                action: "01JEB6Q8Z3M4N5P6Q7R8S9T0A1".parse().unwrap(),
                text: "go".into(),
                attachments: Vec::new(),
                mode: chasm_protocol::SendMode::Queue,
                queued_ms: 400,
            }],
            ..Control::default()
        };
        assert_eq!(last(&queued), 400);
        // Sent, its run still showing nothing.
        let sent = Control {
            sent: Some(crate::command::Sent {
                run: RunSeq(1),
                wait_turn: String::new(),
                queued_ms: 400,
                title: None,
            }),
            ..Control::default()
        };
        assert_eq!(last(&sent), 400);
    }

    #[test]
    fn prompts_left_queued_by_a_quiet_end_need_the_user_unless_resuming() {
        let live = LiveState {
            run: RunState::Ended {
                run: RunSeq(1),
                outcome: RunOutcome::Exited {
                    status: None,
                    signal: Some(15),
                },
                at_ms: 500,
                cut_turn: None,
                cut_tasks: false,
            },
            ..LiveState::default()
        };
        let facts = |control: Control| {
            SessionFacts::from_live(&session(), &live, 0).with_control(&session(), &live, &control)
        };
        let lost = |f: &SessionFacts| f.causes.iter().any(Cause::is_run_lost);
        // Nothing queued: a quiet end.
        let quiet = facts(Control::default());
        assert!(!lost(&quiet));
        assert!(matches!(
            quiet.status,
            SessionStatus::Ended {
                lost: false,
                starting: false,
                ..
            }
        ));
        let queued = vec![chasm_protocol::QueuedPrompt {
            source: None,
            editable: true,
            action: "01JEB6Q8Z3M4N5P6Q7R8S9T0A1".parse().unwrap(),
            text: "go on".into(),
            attachments: Vec::new(),
            mode: chasm_protocol::SendMode::Queue,
            queued_ms: 400,
        }];
        // Queued while it ran, with no resume asked for: stranded.
        let stranded = facts(Control {
            queued: queued.clone(),
            ..Control::default()
        });
        assert!(lost(&stranded));
        let stranded_turn = SessionFacts::from_live(
            &session(),
            &LiveState {
                last_turn_end: ended(TurnOutcome::Completed {}).last_turn_end,
                ..live.clone()
            },
            0,
        )
        .with_control(
            &session(),
            &live,
            &Control {
                queued: queued.clone(),
                ..Control::default()
            },
        );
        assert!(matches!(
            stranded_turn.effective_at(0).unwrap().reason,
            AttentionReason::RunLost { .. }
        ));
        assert!(matches!(
            stranded.status,
            SessionStatus::Ended {
                lost: true,
                starting: false,
                ..
            }
        ));
        // Sent to resume it: starting, nothing lost.
        let resuming = facts(Control {
            queued: queued.clone(),
            resuming: vec![RunSeq(1)],
            ..Control::default()
        });
        assert!(!lost(&resuming));
        assert!(matches!(
            resuming.status,
            SessionStatus::Ended { starting: true, .. }
        ));
        // A blocked resume leaves them waiting on the user, after chasm's
        // own idle stop too.
        let blocked = Control {
            queued: queued.clone(),
            resuming: vec![RunSeq(1)],
            resume_blocked: Some("changed".into()),
            ..Control::default()
        };
        assert!(lost(&facts(blocked.clone())));
        let mut idle = live.clone();
        if let RunState::Ended { outcome, .. } = &mut idle.run {
            *outcome = RunOutcome::IdleStopped {};
        }
        let stopped = Control {
            stopped: vec![RunSeq(1)],
            ..blocked
        };
        let after_idle =
            SessionFacts::from_live(&session(), &idle, 0).with_control(&session(), &idle, &stopped);
        assert!(lost(&after_idle));
        // Not after the user's stop: they wait for the user's next prompt.
        let users = SessionFacts::from_live(&session(), &live, 0).with_control(
            &session(),
            &live,
            &Control {
                queued,
                stopped: vec![RunSeq(1)],
                ..Control::default()
            },
        );
        assert!(!lost(&users));
    }

    #[test]
    fn a_run_launched_after_an_idle_stop_is_starting_until_its_first_evidence() {
        let live = LiveState {
            run: RunState::Ended {
                run: RunSeq(3),
                outcome: RunOutcome::IdleStopped {},
                at_ms: 500,
                cut_turn: None,
                cut_tasks: false,
            },
            ..LiveState::default()
        };
        let queued = vec![chasm_protocol::QueuedPrompt {
            source: None,
            editable: true,
            action: "01JEB6Q8Z3M4N5P6Q7R8S9T0A1".parse().unwrap(),
            text: "go on".into(),
            attachments: Vec::new(),
            mode: chasm_protocol::SendMode::Queue,
            queued_ms: 400,
        }];
        let facts = |control: Control| {
            SessionFacts::from_live(&session(), &live, 0).with_control(&session(), &live, &control)
        };
        let starting = |f: &SessionFacts| {
            !f.causes.iter().any(Cause::is_run_lost)
                && matches!(
                    f.status,
                    SessionStatus::Ended {
                        starting: true,
                        lost: false,
                        ..
                    }
                )
        };
        // The prompt asks to resume from run 3.
        assert!(starting(&facts(Control {
            queued: queued.clone(),
            resuming: vec![RunSeq(3)],
            stopped: vec![RunSeq(3)],
            current_run: Some(RunSeq(3)),
            ..Control::default()
        })));
        // Run 4 is launched and the prompt's resume mark cleared, but the
        // agent hasn't written anything yet.
        assert!(starting(&facts(Control {
            queued: queued.clone(),
            stopped: vec![RunSeq(3)],
            current_run: Some(RunSeq(4)),
            ..Control::default()
        })));
        // The prompt is written to run 4 before its first output.
        assert!(starting(&facts(Control {
            stopped: vec![RunSeq(3)],
            current_run: Some(RunSeq(4)),
            ..Control::default()
        })));
    }

    #[cfg(unix)]
    fn conn_pair() -> (Arc<Conn>, std::io::BufReader<IpcStream>) {
        let (stream, peer) = IpcStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let conn = Arc::new(Conn::new(stream, Limits::default()));
        let writer = conn.clone();
        thread::spawn(move || writer.run_writer());
        (conn, std::io::BufReader::new(peer))
    }

    #[test]
    #[cfg(unix)]
    fn submit_fetch_handles_overload_closed_conn_panic_and_shutdown() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicBool;

        let pool = Arc::new(Pool::new(1, 1, "test-fetch"));
        let (conn, mut peer) = conn_pair();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        // 1. Occupy the single worker.
        let (e, r) = (entered.clone(), release.clone());
        submit_fetch(&pool, &conn, FetchId(1), Disconnect::Skip, move || {
            e.wait();
            r.wait();
            Ok(FetchBody::FilesMovedEnded {})
        });
        entered.wait();

        // 2. Queue a read-only fetch on a second connection that closes before
        //    the worker picks it up; its closure must not run.
        let (closed_conn, closed_peer) = conn_pair();
        let closed_ran = Arc::new(AtomicBool::new(false));
        let closed_flag = closed_ran.clone();
        submit_fetch(
            &pool,
            &closed_conn,
            FetchId(2),
            Disconnect::Skip,
            move || {
                closed_flag.store(true, Ordering::SeqCst);
                Ok(FetchBody::FilesMovedEnded {})
            },
        );
        closed_conn.close();
        drop(closed_peer);

        // 3. Pool is now full (1 active + 1 queued): next fetch gets an
        //    immediate Internal error without running inline.
        let inline_ran = Arc::new(AtomicBool::new(false));
        let inline_flag = inline_ran.clone();
        submit_fetch(&pool, &conn, FetchId(3), Disconnect::Skip, move || {
            inline_flag.store(true, Ordering::SeqCst);
            Ok(FetchBody::FilesMovedEnded {})
        });
        assert!(!inline_ran.load(Ordering::SeqCst));
        match wire::read::<ServerMsg>(&mut peer).unwrap() {
            Some(ServerMsg::FetchResult {
                req: FetchId(3),
                body: Err(FetchError::Internal { message }),
            }) => assert!(message.contains("busy"), "{message}"),
            other => panic!("expected overload error, got {other:?}"),
        }

        // Release worker 1; queued fetch 2 is skipped due to closed conn.
        release.wait();
        match wire::read::<ServerMsg>(&mut peer).unwrap() {
            Some(ServerMsg::FetchResult {
                req: FetchId(1),
                body: Ok(FetchBody::FilesMovedEnded {}),
            }) => {}
            other => panic!("expected FetchId(1) ok, got {other:?}"),
        }

        // 4. A panicking fetch still replies with an Internal error and keeps
        //    the worker usable for the next fetch.
        submit_fetch(&pool, &conn, FetchId(4), Disconnect::Skip, move || {
            panic!("boom");
        });
        match wire::read::<ServerMsg>(&mut peer).unwrap() {
            Some(ServerMsg::FetchResult {
                req: FetchId(4),
                body: Err(FetchError::Internal { .. }),
            }) => {}
            other => panic!("expected panic error, got {other:?}"),
        }
        assert!(!closed_ran.load(Ordering::SeqCst));

        // 5. Shutdown cancels queued work with an explicit error.
        let entered2 = Arc::new(Barrier::new(2));
        let release2 = Arc::new(Barrier::new(2));
        let (e2, r2) = (entered2.clone(), release2.clone());
        submit_fetch(&pool, &conn, FetchId(5), Disconnect::Skip, move || {
            e2.wait();
            r2.wait();
            Ok(FetchBody::FilesMovedEnded {})
        });
        entered2.wait();
        submit_fetch(&pool, &conn, FetchId(6), Disconnect::Skip, move || {
            Ok(FetchBody::FilesMovedEnded {})
        });
        pool.shutdown();
        match wire::read::<ServerMsg>(&mut peer).unwrap() {
            Some(ServerMsg::FetchResult {
                req: FetchId(6),
                body: Err(FetchError::Internal { message }),
            }) => assert!(message.contains("shutting down"), "{message}"),
            other => panic!("expected shutdown cancellation, got {other:?}"),
        }
        release2.wait();
        assert!(pool.wait_workers_exit(Duration::from_secs(5)));
    }
}
