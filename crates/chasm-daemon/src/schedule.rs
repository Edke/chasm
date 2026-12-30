//! Wake-ups: prompts chasm sends a session on a clock, by wall-clock time.
//!
//! A wake-up wakes one session, once (`WakeupCadence::At`),
//! every so often or at the clock times of a cron expression. A deadline
//! thread keeps the time: due times are Unix milliseconds, since a
//! monotonic clock doesn't advance while the Mac sleeps. It looks every
//! [`TICK`] and sooner when a wake-up is added or removed or the next one
//! falls due. A look after a sleep (a wall-clock
//! jump the monotonic clock didn't make, [`Clock`]) waits [`AFTER_SLEEP`]
//! of awake time before anything fires, so the network is back first.
//!
//! A slot that falls due makes the wake-up's wake **pending**
//! (`pending_ms`), outside the `prompts` queue. A pending wake is admitted
//! once its session is ready: no turn, no prompt queued or on its way, no
//! open request, no rate limit still in force. Admission is one
//! transaction that checks the wake-up is still live and unexpired,
//! queues the prompt as chasm's ([`crate::command::queue_system_prompt`])
//! and counts the run. So a wake never piles up behind a long turn, a
//! removal or expiry cancels it before it reaches the queue, and it never
//! goes ahead of a prompt the user typed. A slot that falls due while a
//! wake is pending is folded into it (`last_coalesced_ms`); slots missed
//! while asleep or while chasmd was down fire once.
//!
//! The same looks run watch checks ([`crate::watches::sched`]) and
//! automations ([`crate::automation::clock`]); the thread sleeps until the
//! soonest of them is due.
//!
//! A wake-up ends when one that wakes once fires, on `RemoveWakeup`, at its
//! expiry or `max_runs`, or when its session is archived. One an archive
//! ended keeps when it was due (`held_ms`), and restoring the session brings
//! it back ([`restore_session`]).

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chasm_model::{
    ActionId, ChasmSource, LiveState, PromptSource, RunState, SessionId, TurnId, TurnState,
};
use chasm_protocol::{Repeat, WakeState, Wakeup, WakeupCadence, WakeupEnd};
use chrono::{DateTime, Local, TimeZone};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::command::{Writable, writable};
use crate::source::parse_run;
use crate::{Shared, now_ms};

/// The shortest interval: the deadline thread's resolution.
pub const MIN_EVERY_MS: u64 = 60_000;

/// The longest the deadline thread goes between looks.
pub(crate) const TICK: Duration = Duration::from_secs(30);

/// How often it looks while a wake waits for its session.
const PENDING_TICK: Duration = Duration::from_secs(5);

/// How far the wall clock may run ahead of the monotonic one between two
/// looks before that counts as a sleep or a clock step.
const SLEEP_SLACK_MS: i64 = 15_000;

/// How long nothing fires after a sleep, in awake time.
const AFTER_SLEEP: Duration = Duration::from_secs(120);

/// The longest wait between two looks, and how long nothing fires after a
/// sleep, for tests that move the clock ([`chasm_core::clock::TEST_SHIFT_ENV`]):
/// `CHASM_TEST_SCHEDULE_MS`, honoured only in a debug build.
fn test_wait() -> Option<Duration> {
    let wait = crate::test_time::or_env("CHASM_TEST_SCHEDULE_MS", Duration::ZERO);
    honoured(cfg!(debug_assertions), wait)
}

/// `wait`, if there is one and this is a debug build.
fn honoured(debug_build: bool, wait: Duration) -> Option<Duration> {
    (debug_build && !wait.is_zero()).then_some(wait)
}

/// The longest a prompt or name may be.
const MAX_PROMPT: usize = 16 * 1024;
const MAX_NAME: usize = 40;

/// The first slot of `repeat` after `after_ms`: an interval's slots are
/// anchored at `anchor_ms`, a cron expression's are clock times in the
/// machine's local time zone. `None` when a cron expression has no slot
/// left. Slots missed before `after_ms` are not
/// counted: they collapse into this one.
pub fn next_slot(repeat: &Repeat, anchor_ms: i64, after_ms: i64) -> Option<i64> {
    repeat.next_after(anchor_ms, after_ms, &Local)
}

/// What the local time zone is read from: the `TZ` variable, else
/// `/etc/localtime`, its target and when it was replaced. It covers what
/// chrono's `Local` checks, so it differs after the zone changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ZoneSource {
    tz: Option<std::ffi::OsString>,
    target: Option<std::path::PathBuf>,
    replaced: Option<std::time::SystemTime>,
}

impl ZoneSource {
    pub(crate) fn now() -> Self {
        const LOCALTIME: &str = "/etc/localtime";
        Self {
            tz: std::env::var_os("TZ"),
            target: std::fs::read_link(LOCALTIME).ok(),
            replaced: std::fs::symlink_metadata(LOCALTIME)
                .and_then(|m| m.modified())
                .ok(),
        }
    }
}

/// How long a zone change stands before schedules move to it: chrono's
/// `Local` reuses a zone it read for up to a second.
const ZONE_SETTLE: Duration = Duration::from_millis(1_100);

/// Notices time zone changes for [`rezone`].
#[derive(Default)]
pub(crate) struct Zone {
    /// The zone schedules were last recomputed for.
    applied: Option<ZoneSource>,
    /// A different zone, and when it was first seen (monotonic and wall
    /// clock: chrono's `Local` caches its zone by `SystemTime` for a second,
    /// so both clocks must clear [`ZONE_SETTLE`]).
    seen: Option<(ZoneSource, Instant, SystemTime)>,
}

/// What [`Zone::look`] makes of the zone.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ZoneLook {
    /// Schedules are in it.
    Same,
    /// It changed; schedules may move to it this long from now.
    Settling(Duration),
    /// It changed and settled: move schedules to it.
    Move,
}

impl Zone {
    /// Looks at `source` at `mono` and `wall`. A zone not yet applied counts
    /// as a change, so a zone that changed while chasmd was down is caught
    /// too.
    pub(crate) fn look(
        &mut self,
        source: &ZoneSource,
        mono: Instant,
        wall: SystemTime,
    ) -> ZoneLook {
        if self.applied.as_ref() == Some(source) {
            self.seen = None;
            return ZoneLook::Same;
        }
        match &mut self.seen {
            Some((seen, since_mono, since_wall)) if seen == source => {
                if wall < *since_wall {
                    *since_wall = wall;
                }
                let mono_left = (*since_mono + ZONE_SETTLE).saturating_duration_since(mono);
                let wall_elapsed = wall.duration_since(*since_wall).unwrap_or(Duration::ZERO);
                let wall_left = ZONE_SETTLE.saturating_sub(wall_elapsed);
                let left = mono_left.max(wall_left);
                if left.is_zero() {
                    ZoneLook::Move
                } else {
                    ZoneLook::Settling(left)
                }
            }
            _ => {
                self.seen = Some((source.clone(), mono, wall));
                ZoneLook::Settling(ZONE_SETTLE)
            }
        }
    }

    /// Notes that schedules were recomputed for `source`.
    pub(crate) fn applied(&mut self, source: ZoneSource) {
        self.applied = Some(source);
        self.seen = None;
    }
}

/// Recomputes, as of `now`, when each live cron wake-up and cron watch
/// next falls due, for the local time zone in force. A slot due already is
/// left to fire. The sessions whose schedules moved.
pub(crate) fn rezone(db: &mut Connection, now: i64) -> rusqlite::Result<Vec<String>> {
    rezone_in(db, now, &Local)
}

fn rezone_in<Tz: TimeZone>(
    db: &mut Connection,
    now: i64,
    tz: &Tz,
) -> rusqlite::Result<Vec<String>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rows: Vec<(String, String, String, i64, i64)> = tx
        .prepare(
            "SELECT id, session_id, cadence, anchor_ms, next_ms FROM schedules \
             WHERE kind = 'heartbeat' AND ended IS NULL AND next_ms > ?1",
        )?
        .query_map([now], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut moved = Vec::new();
    for (id, session, cadence, anchor, at) in rows {
        let Some(repeat @ Repeat::Cron { .. }) =
            parse_cadence(&cadence).ok().and_then(|c| c.repeat())
        else {
            continue;
        };
        let next = repeat.next_after(anchor, now, tz);
        if next != Some(at) {
            tx.execute(
                "UPDATE schedules SET next_ms = ?2 WHERE id = ?1",
                params![id, next],
            )?;
            moved.push(session);
        }
    }
    tx.commit()?;
    moved.extend(crate::watches::store::rezone(db, now, tz)?);
    moved.sort();
    moved.dedup();
    Ok(moved)
}

/// Checks the cron expression `cron` and writes it with single spaces:
/// how it is stored, or why it can't be a schedule.
pub(crate) fn normal_cron(cron: &str) -> Result<String, String> {
    chasm_protocol::parse_cron(cron)?;
    Ok(cron.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Tells wall-clock jumps from time passing, and holds firing back after
/// one.
pub struct Clock {
    wall_ms: i64,
    mono: Instant,
    quiet_until: Option<Instant>,
    /// How long nothing fires after a sleep: [`AFTER_SLEEP`], but for tests.
    after_sleep: Duration,
}

impl Clock {
    pub fn new(wall_ms: i64, mono: Instant) -> Self {
        Self {
            wall_ms,
            mono,
            quiet_until: None,
            after_sleep: AFTER_SLEEP,
        }
    }

    /// Notes a look at `wall_ms` and `mono`, and whether firing is held
    /// back at it: the wall clock ran more than [`SLEEP_SLACK_MS`] ahead of
    /// the monotonic one since the last look (a sleep, or a forward step of
    /// the clock, handled alike), or it did less than `after_sleep` ago.
    pub fn look(&mut self, wall_ms: i64, mono: Instant) -> bool {
        let wall = wall_ms - self.wall_ms;
        let awake = i64::try_from(mono.saturating_duration_since(self.mono).as_millis())
            .unwrap_or(i64::MAX);
        self.wall_ms = wall_ms;
        self.mono = mono;
        if wall - awake > SLEEP_SLACK_MS {
            self.quiet_until = Some(mono + self.after_sleep);
        }
        match self.quiet_until {
            Some(until) if mono < until => true,
            _ => {
                self.quiet_until = None;
                false
            }
        }
    }
}

/// Starts the deadline thread; a message on `rx` wakes it early.
pub(crate) fn spawn(shared: Weak<Shared>, rx: Receiver<()>) {
    let _ = thread::Builder::new()
        .name("chasmd-schedule".into())
        .spawn(move || {
            let mut clock = Clock::new(now_ms(), Instant::now());
            let test_wait = test_wait();
            if let Some(wait) = test_wait {
                clock.after_sleep = wait;
            }
            let mut zone = Zone::default();
            let mut wait = Duration::ZERO;
            loop {
                match rx.recv_timeout(test_wait.map_or(wait, |most| wait.min(most))) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                while rx.try_recv().is_ok() {}
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                // Cancelling spends nothing, so it waits for neither.
                if let Err(e) = crate::watches::sched::cancel_stale(&*shared) {
                    eprintln!("chasmd: cannot look at watch checks: {e}");
                }
                let now = now_ms();
                let held = clock.look(now, Instant::now());
                wait = TICK;
                if !shared.state().global_blockers().is_empty() {
                    continue;
                }
                let source = ZoneSource::now();
                let mut settling = None;
                match zone.look(&source, Instant::now(), SystemTime::now()) {
                    ZoneLook::Same => {}
                    ZoneLook::Settling(left) => settling = Some(left),
                    ZoneLook::Move => {
                        let moved = rezone(&mut shared.db(), now);
                        let automations = crate::automation::clock::rezone(&shared.db(), now);
                        for session in moved.iter().flatten() {
                            shared.engine().control_changed(session);
                        }
                        if matches!(automations, Ok(true)) {
                            crate::automation::changed(&shared);
                        }
                        match moved.and(automations) {
                            Ok(_) => zone.applied(source),
                            Err(e) => eprintln!("chasmd: cannot move schedules to the zone: {e}"),
                        }
                    }
                }
                if held {
                    if let Err(e) = crate::automation::clock::asked(&shared, now) {
                        eprintln!("chasmd: cannot start the runs asked for: {e}");
                    }
                    wait = PENDING_TICK;
                    continue;
                }
                wait = soonest([
                    pass(&shared, now)
                        .inspect_err(|e| eprintln!("chasmd: cannot look at wake-ups: {e}")),
                    crate::watches::sched::pass(&shared)
                        .inspect_err(|e| eprintln!("chasmd: cannot look at watches: {e}")),
                    crate::automation::clock::pass(&shared, now)
                        .inspect_err(|e| eprintln!("chasmd: cannot look at automations: {e}")),
                    crate::idle_compact::pass(&shared, now)
                        .inspect_err(|e| eprintln!("chasmd: cannot look at idle compactions: {e}")),
                ]);
                if let Some(settling) = settling {
                    wait = wait.min(settling);
                }
            }
        });
}

/// How long until the next look, given what each look asked for: the
/// soonest, and [`TICK`] for a look that failed, so one failing never
/// stops the others.
fn soonest<const N: usize>(looks: [Result<Duration, String>; N]) -> Duration {
    looks
        .into_iter()
        .map(|next| next.unwrap_or(TICK))
        .fold(TICK, Duration::min)
}

/// One look at `now`: ends what expired, makes wakes of the slots that fell
/// due, and admits the wakes whose sessions are ready. Returns how long
/// until the next look.
pub fn pass(shared: &Arc<Shared>, now: i64) -> Result<Duration, String> {
    let sql = |e: rusqlite::Error| e.to_string();
    let touched = fall_due(&mut shared.db(), now).map_err(sql)?;
    for session in &touched {
        shared.engine().control_changed(session);
    }
    // A session deleted outright (discarded, its history deleted) takes its
    // wake-ups with it.
    shared
        .db()
        .execute(
            "UPDATE schedules SET ended = 'archived', ended_ms = ?1, pending_ms = NULL, \
             next_ms = NULL WHERE kind = 'heartbeat' AND ended IS NULL AND session_id NOT IN \
             (SELECT session_id FROM sessions)",
            [now],
        )
        .map_err(sql)?;
    let pending: Vec<(String, String)> = {
        let db = shared.db();
        let mut stmt = db
            .prepare(
                "SELECT id, session_id FROM schedules \
                 WHERE kind = 'heartbeat' AND ended IS NULL AND pending_ms IS NOT NULL \
                 ORDER BY pending_ms",
            )
            .map_err(sql)?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(sql)?
            .collect::<rusqlite::Result<_>>()
            .map_err(sql)?
    };
    let mut waiting = false;
    for (id, session) in pending {
        match admit(shared, &id, &session, now) {
            Ok(true) => {}
            Ok(false) => waiting = true,
            Err(e) => eprintln!("chasmd: wake-up {id}: cannot wake {session}: {e}"),
        }
    }
    let next: Option<i64> = shared
        .db()
        .query_row(
            "SELECT MIN(next_ms) FROM schedules \
             WHERE kind = 'heartbeat' AND ended IS NULL AND next_ms IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .map_err(sql)?;
    let until = next.map_or(TICK, |at| {
        Duration::from_millis(u64::try_from((at - now).max(0)).unwrap_or(0))
    });
    let tick = if waiting { PENDING_TICK } else { TICK };
    Ok(until.min(tick))
}

fn parse_cadence(text: &str) -> rusqlite::Result<WakeupCadence> {
    serde_json::from_str(text).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

/// Ends the wake-ups that expired, and makes pending wakes of the slots
/// that fell due, as of `now`: the sessions whose wake-ups changed.
fn fall_due(db: &mut Connection, now: i64) -> rusqlite::Result<Vec<String>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut touched: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT session_id FROM schedules WHERE kind = 'heartbeat' \
             AND ended IS NULL AND expires_ms IS NOT NULL AND expires_ms <= ?1",
        )?;
        stmt.query_map([now], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    tx.execute(
        "UPDATE schedules SET ended = 'expired', ended_ms = ?1, pending_ms = NULL, \
         next_ms = NULL WHERE kind = 'heartbeat' AND ended IS NULL \
         AND expires_ms IS NOT NULL AND expires_ms <= ?1",
        [now],
    )?;
    let due: Vec<(String, String, i64, i64, Option<i64>, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, cadence, anchor_ms, next_ms, pending_ms, session_id FROM schedules \
             WHERE kind = 'heartbeat' AND ended IS NULL AND next_ms IS NOT NULL \
             AND next_ms <= ?1",
        )?;
        stmt.query_map([now], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    for (id, cadence, anchor, slot, pending, session) in due {
        touched.push(session);
        let next = parse_cadence(&cadence)?
            .repeat()
            .and_then(|repeat| next_slot(&repeat, anchor, now));
        // A slot due while a wake is pending joins it.
        let (pending, coalesced) = match pending {
            Some(_) => (pending, Some(now)),
            None => (Some(slot), None),
        };
        tx.execute(
            "UPDATE schedules SET next_ms = ?2, pending_ms = ?3, \
             last_coalesced_ms = COALESCE(?4, last_coalesced_ms) WHERE id = ?1",
            params![id, next, pending, coalesced],
        )?;
    }
    tx.commit()?;
    touched.sort();
    touched.dedup();
    Ok(touched)
}

/// Whether the session can take a wake now, as far as its own state says.
pub(crate) fn ready(
    shared: &Shared,
    tx: &Connection,
    session: &str,
    live: &LiveState,
    now: i64,
) -> rusqlite::Result<bool> {
    if crate::worktree::holds(tx, session)?
        || crate::removal::holds_session(tx, session)?
        || crate::rewind::stepping(tx, session)?
        || crate::handover::waiting(tx, session, live)?
    {
        return Ok(false);
    }
    let current: Option<String> = crate::session_row::current_run(tx, session)
        .optional()?
        .flatten();
    let st = shared.state();
    let writable = match current.as_deref().and_then(parse_run) {
        Some(run) => writable(tx, &st, session, run)?,
        None => Writable::Gone,
    };
    drop(st);
    let limited = live
        .rate_limit_rejection
        .as_ref()
        .and_then(|ep| ep.resets_at_ms)
        .is_some_and(|reset| reset > now);
    Ok(match writable {
        // The run is being attached; ask again.
        Writable::NotNow => false,
        // An ended run is resumed by the prompt, once the limit is over.
        Writable::Gone => !limited,
        Writable::Yes(_) => {
            matches!(live.run, RunState::Running { .. })
                && matches!(live.turn, TurnState::Idle {})
                && live.open_requests.is_empty()
                && !limited
        }
    })
}

/// Admits the pending wake of wake-up `id` if its session is ready:
/// whether it did.
fn admit(shared: &Arc<Shared>, id: &str, session: &str, now: i64) -> Result<bool, String> {
    let sql = |e: rusqlite::Error| e.to_string();
    let Ok(session_id) = session.parse::<SessionId>() else {
        return Ok(false);
    };
    if !shared.state().session_blockers(session).is_empty() || shared.resuming(session) {
        return Ok(false);
    }
    // The mark first: a write after it shows in the check below, whatever
    // the state read next missed.
    let mark = crate::idle_stop::writes_mark(&shared.db(), session).map_err(sql)?;
    // A session that can't say what it is doing yet isn't ready.
    let Ok(live) = shared.engine().live(session) else {
        return Ok(false);
    };
    {
        let mut db = shared.db();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let Some(beat) = load(&tx, id).map_err(sql)? else {
            return Ok(false);
        };
        let (owner, reports): (Option<String>, Option<String>) = tx
            .query_row(
                "SELECT session_id, reports FROM schedules WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(sql)?;
        // A handover may have moved it since the scan: the next pass reads
        // its new session.
        if owner.as_deref() != Some(session) || beat.ended.is_some() || beat.pending_ms.is_none() {
            return Ok(false);
        }
        if beat.expires_ms.is_some_and(|at| at <= now) {
            end(&tx, id, WakeupEnd::Expired {}, now).map_err(sql)?;
            tx.commit().map_err(sql)?;
            shared.engine().control_changed(session);
            return Ok(false);
        }
        if crate::idle_stop::writes_mark(&tx, session).map_err(sql)? != mark
            || !ready(shared, &tx, session, &live, now).map_err(sql)?
        {
            return Ok(false);
        }
        let run = beat.runs + 1;
        let once = beat.cadence.once();
        // Unreadable reports are dropped: the wake goes all the same.
        let reports = reports
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or_default();
        let source = PromptSource::Chasm {
            reason: ChasmSource::Wakeup {
                id: beat.id.clone(),
                name: beat.name.clone(),
                once,
                run,
                reports,
            },
        };
        let text = wake_text(&beat, run, now);
        let queued = crate::command::queue_system_prompt(
            &tx,
            &shared.settings.config(),
            &shared.paths,
            &live,
            now,
            crate::command::SystemPrompt {
                session: session_id,
                action_id: ActionId(ulid::Ulid::generate()),
                text: &text,
                source: &source,
                mode: chasm_protocol::SendMode::Queue,
            },
        )
        .map_err(sql)?;
        if queued.is_err() {
            // Retry after a stop or once the harness is available.
            // Archiving the session ends the wake-up.
            return Ok(false);
        }
        tx.execute(
            "UPDATE schedules SET runs = ?2, pending_ms = NULL WHERE id = ?1",
            params![id, run],
        )
        .map_err(sql)?;
        if once {
            end(&tx, id, WakeupEnd::Fired {}, now).map_err(sql)?;
        } else if beat.max_runs.is_some_and(|max| run >= max) {
            end(&tx, id, WakeupEnd::MaxRuns {}, now).map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
    }
    eprintln!("chasmd: session {session}: woken by wake-up {id}");
    shared.engine().control_changed(session);
    shared.poke(session);
    Ok(true)
}

fn end_text(end: WakeupEnd) -> &'static str {
    match end {
        WakeupEnd::Fired {} => "fired",
        WakeupEnd::Removed {} => "removed",
        WakeupEnd::Expired {} => "expired",
        WakeupEnd::MaxRuns {} => "max_runs",
        WakeupEnd::Archived {} => "archived",
        WakeupEnd::FolderGone {} => "folder_gone",
    }
}

fn parse_end(text: &str) -> Option<WakeupEnd> {
    Some(match text {
        "fired" => WakeupEnd::Fired {},
        "removed" => WakeupEnd::Removed {},
        "expired" => WakeupEnd::Expired {},
        "max_runs" => WakeupEnd::MaxRuns {},
        "archived" => WakeupEnd::Archived {},
        "folder_gone" => WakeupEnd::FolderGone {},
        _ => return None,
    })
}

/// Ends wake-up `id`, dropping its pending wake.
fn end(tx: &Connection, id: &str, why: WakeupEnd, now: i64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE schedules SET ended = ?2, ended_ms = ?3, pending_ms = NULL, next_ms = NULL \
         WHERE id = ?1 AND ended IS NULL",
        params![id, end_text(why), now],
    )
    .map(drop)
}

/// Ends every live wake-up of `session`, which is archived, for
/// [`restore_session`] to bring back: how many that wake once and how many
/// recurring ones.
pub(crate) fn hold_session(
    tx: &Connection,
    session: &str,
    now: i64,
) -> rusqlite::Result<(u32, u32)> {
    let ended: Vec<String> = tx
        .prepare(
            "UPDATE schedules SET held_ms = COALESCE(pending_ms, next_ms), ended = 'archived', \
             ended_ms = ?2, pending_ms = NULL, next_ms = NULL \
             WHERE session_id = ?1 AND ended IS NULL AND kind = 'heartbeat' RETURNING cadence",
        )?
        .query_map(params![session, now], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let once = (ended.iter())
        .filter(|c| parse_cadence(c).is_ok_and(|c| c.once()))
        .count() as u32;
    Ok((once, ended.len() as u32 - once))
}

/// Brings back the wake-ups the archive of `session` ended, as of `now`:
/// how many wake-ups fell due meanwhile, which fire at once. A recurring one
/// goes on from its next slot. With the session's folder `gone`, no agent
/// can be woken there, so they end for that instead.
pub(crate) fn restore_session(
    tx: &Connection,
    session: &str,
    gone: bool,
    now: i64,
) -> rusqlite::Result<u32> {
    const HELD: &str = "session_id = ?1 AND ended = 'archived' AND held_ms IS NOT NULL";
    if gone {
        tx.execute(
            &format!("UPDATE schedules SET ended = ?2, ended_ms = ?3, held_ms = NULL WHERE {HELD}"),
            params![session, end_text(WakeupEnd::FolderGone {}), now],
        )?;
        return Ok(0);
    }
    let held: Vec<(String, String, i64, i64)> = tx
        .prepare(&format!(
            "SELECT id, cadence, anchor_ms, held_ms FROM schedules WHERE {HELD}"
        ))?
        .query_map([session], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut overdue = 0;
    for (id, cadence, anchor, due) in held {
        let next = match parse_cadence(&cadence)?.repeat() {
            Some(repeat) => next_slot(&repeat, anchor, now),
            None => {
                overdue += u32::from(due <= now);
                Some(due)
            }
        };
        tx.execute(
            "UPDATE schedules SET ended = NULL, ended_ms = NULL, held_ms = NULL, next_ms = ?2 \
             WHERE id = ?1",
            params![id, next],
        )?;
    }
    Ok(overdue)
}

/// Gives `to` the live wake-ups of `from`, whose conversation it carries
/// on.
pub(crate) fn move_session(tx: &Connection, from: &str, to: &str) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE schedules SET session_id = ?2 WHERE session_id = ?1 AND ended IS NULL \
         AND kind = 'heartbeat'",
        [from, to],
    )
    .map(drop)
}

/// Deletes wake-ups that ended before `cutoff`, but not those that come
/// back when their session is restored.
pub(crate) fn prune(tx: &Connection, cutoff: i64) -> rusqlite::Result<usize> {
    tx.execute(
        "DELETE FROM schedules WHERE ended IS NOT NULL AND ended_ms < ?1 AND (held_ms IS NULL \
         OR session_id NOT IN (SELECT session_id FROM sessions))",
        [cutoff],
    )
}

const COLUMNS: &str = "id, name, prompt, cadence, created_ms, next_ms, pending_ms, runs, \
                       max_runs, expires_ms, last_coalesced_ms, ended, ended_ms";

fn from_row(r: &Row) -> rusqlite::Result<Wakeup> {
    let ended: Option<String> = r.get(11)?;
    let ended_ms: Option<i64> = r.get(12)?;
    Ok(Wakeup {
        id: r.get(0)?,
        name: r.get(1)?,
        prompt: r.get(2)?,
        cadence: parse_cadence(&r.get::<_, String>(3)?)?,
        created_ms: r.get(4)?,
        next_ms: r.get(5)?,
        pending_ms: r.get(6)?,
        runs: r.get(7)?,
        max_runs: r.get(8)?,
        expires_ms: r.get(9)?,
        last_coalesced_ms: r.get(10)?,
        ended: ended.as_deref().and_then(parse_end).zip(ended_ms),
        wake: None,
    })
}

fn load(db: &Connection, id: &str) -> rusqlite::Result<Option<Wakeup>> {
    db.query_row(
        &format!("SELECT {COLUMNS} FROM schedules WHERE id = ?1"),
        [id],
        from_row,
    )
    .optional()
}

/// A wake-up together with the turn its latest `Sent` prompt waits behind, so
/// [`started`] can clear `Sent` against [`LiveState`] without querying SQLite.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackedWakeup {
    pub wakeup: Wakeup,
    wait_turn: Option<String>,
}

fn list_raw(db: &Connection, session: &str) -> rusqlite::Result<Vec<Wakeup>> {
    let mut stmt = db.prepare(&format!(
        "SELECT {COLUMNS} FROM schedules WHERE kind = 'heartbeat' AND session_id = ?1 \
         ORDER BY ended IS NOT NULL, COALESCE(next_ms, pending_ms, 0), ended_ms DESC, id"
    ))?;
    stmt.query_map([session], from_row)?.collect()
}

/// Populates `wake` and `wait_turn` for every wake-up in `beats` that has
/// fired at least once, in a single indexed scan of `session`'s prompts.
fn fill_wake_states(
    db: &Connection,
    session: &str,
    beats: Vec<Wakeup>,
) -> rusqlite::Result<Vec<TrackedWakeup>> {
    let mut needed: HashSet<String> = beats
        .iter()
        .filter(|b| b.runs > 0)
        .map(|b| b.id.clone())
        .collect();
    let mut found: HashMap<String, (Option<WakeState>, Option<String>)> =
        HashMap::with_capacity(needed.len());
    if !needed.is_empty() {
        let mut stmt = db.prepare_cached(
            "SELECT p.source, p.status, p.wait_turn, o.status FROM prompts p \
             LEFT JOIN outbox o ON o.intent_id = p.intent_id \
             WHERE p.session_id = ?1 AND p.source LIKE '%\"Heartbeat\":{\"id\":\"%' \
             ORDER BY p.action_id DESC",
        )?;
        let mut rows = stmt.query([session])?;
        while let Some(r) = rows.next()? {
            let source: String = r.get(0)?;
            let Ok(PromptSource::Chasm {
                reason: ChasmSource::Wakeup { id, .. },
            }) = serde_json::from_str(&source)
            else {
                continue;
            };
            if !needed.remove(&id) {
                continue;
            }
            let status: String = r.get(1)?;
            let wait_turn: Option<String> = r.get(2)?;
            let out: Option<String> = r.get(3)?;
            let state = match (status.as_str(), out.as_deref()) {
                ("queued", _) => (Some(WakeState::Queued {}), None),
                (_, Some("pending" | "written")) => (Some(WakeState::Sent {}), wait_turn),
                _ => (None, None),
            };
            found.insert(id, state);
            if needed.is_empty() {
                break;
            }
        }
    }
    Ok(beats
        .into_iter()
        .map(|mut wakeup| {
            let (wake, wait_turn) = found.remove(&wakeup.id).unwrap_or((None, None));
            wakeup.wake = wake;
            TrackedWakeup { wakeup, wait_turn }
        })
        .collect())
}

/// The wake-ups of `session` with their tracked `wait_turn`: live ones by
/// next slot, then ended ones, latest first.
pub(crate) fn list_tracked(db: &Connection, session: &str) -> rusqlite::Result<Vec<TrackedWakeup>> {
    fill_wake_states(db, session, list_raw(db, session)?)
}

/// The wake-ups of `session`: live ones by next slot, then ended ones,
/// latest first.
#[cfg(test)]
pub(crate) fn list(db: &Connection, session: &str) -> rusqlite::Result<Vec<Wakeup>> {
    Ok(list_tracked(db, session)?
        .into_iter()
        .map(|t| t.wakeup)
        .collect())
}

/// Drops the `Sent` of wakes whose turn has begun: a prompt written while
/// the session was idle is on its way only until a turn later than the
/// one it waited behind starts.
pub(crate) fn started(beats: &[TrackedWakeup], live: &chasm_model::LiveState) -> Vec<Wakeup> {
    let latest = crate::command::turn_key(live.last_turn);
    // A prompt written into a running turn (a steer) has no turn of its
    // own to wait for, and one whose run is over never will start one.
    let over = !matches!(live.run, RunState::Running { .. });
    beats
        .iter()
        .map(|tracked| {
            let mut beat = tracked.wakeup.clone();
            if beat.wake == Some(WakeState::Sent {}) {
                match tracked.wait_turn.as_deref() {
                    Some(w) if w == latest && !over => {}
                    _ => beat.wake = None,
                }
            }
            beat
        })
        .collect()
}

/// The most live wake-ups a live snapshot carries.
const SNAPSHOT_LIVE: usize = 50;
/// The most ended wake-ups a live snapshot carries.
const SNAPSHOT_ENDED: usize = 20;
/// The longest prompt a live snapshot carries, in characters; a longer one
/// is cut and ends in [`CUT`], and its whole is in `FetchReq::Wakeups`.
const SNAPSHOT_PROMPT: usize = 400;
const CUT: char = '\u{2026}';

/// What a live snapshot shows of `session`'s wake-ups: the first
/// [`SNAPSHOT_LIVE`] live ones and the latest [`SNAPSHOT_ENDED`] that ended,
/// their prompts cut to [`SNAPSHOT_PROMPT`] characters, so that however many
/// a session has, the snapshot stays far from the frame limit.
pub(crate) fn recent(db: &Connection, session: &str) -> rusqlite::Result<Vec<TrackedWakeup>> {
    fill_wake_states(db, session, capped(list_raw(db, session)?))
}

fn capped(mut beats: Vec<Wakeup>) -> Vec<Wakeup> {
    let live = beats.iter().take_while(|b| b.ended.is_none()).count();
    let ended = (beats.len() - live).min(SNAPSHOT_ENDED);
    let mut kept: Vec<Wakeup> = beats.drain(..live.min(SNAPSHOT_LIVE)).collect();
    kept.extend(
        beats
            .into_iter()
            .skip(live.saturating_sub(SNAPSHOT_LIVE))
            .take(ended),
    );
    for beat in &mut kept {
        if let Some((at, _)) = beat.prompt.char_indices().nth(SNAPSHOT_PROMPT) {
            beat.prompt.truncate(at);
            beat.prompt.push(CUT);
        }
    }
    kept
}

/// A wake-up to add: what it sends, what it is called, how often it
/// fires and when it ends.
pub(crate) struct NewWakeup<'a> {
    pub prompt: &'a str,
    pub name: Option<&'a str>,
    pub cadence: WakeupCadence,
    pub expires_in_ms: Option<u64>,
    pub max_runs: Option<u32>,
}

/// The reports a wake-up carries on from the turn its agent armed it in
/// ([`crate::report`]).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Carry {
    /// That turn, as [`armed_in`] names it.
    pub armed_in: String,
    /// The prompts of other agents it owes reports on: each one's action
    /// and sender.
    pub reports: Vec<(ActionId, SessionId)>,
}

/// What names the turn of `session` whose first ID is `turn` as the one a
/// wake-up was armed in.
pub(crate) fn armed_in(session: SessionId, turn: TurnId) -> String {
    format!("{session}:{}.{}", turn.run.0, turn.n)
}

/// A wake-up armed in a turn, carrying its reports.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ArmedWakeup {
    /// When it is due, or fired.
    pub due_ms: i64,
    pub reports: Vec<(ActionId, SessionId)>,
}

/// The wake-ups armed in the turn `armed_in` names that are live, or fired
/// since `since_ms`, so their wake is on its way.
pub(crate) fn wake_ups(
    db: &Connection,
    armed_in: &str,
    since_ms: i64,
) -> rusqlite::Result<Vec<ArmedWakeup>> {
    let mut stmt = db.prepare(
        "SELECT COALESCE(pending_ms, next_ms, ended_ms), reports FROM schedules \
         WHERE armed_in = ?1 AND kind = 'heartbeat' \
         AND (ended IS NULL OR (ended = 'fired' AND ended_ms >= ?2))",
    )?;
    let rows = stmt.query_map(params![armed_in, since_ms], |r| {
        Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut wake_ups = Vec::new();
    for row in rows {
        let (Some(due_ms), Some(reports)) = row? else {
            continue;
        };
        let Ok(reports) = serde_json::from_str(&reports) else {
            continue;
        };
        wake_ups.push(ArmedWakeup { due_ms, reports });
    }
    Ok(wake_ups)
}

/// Adds a wake-up to `session` in `tx`: its ID, or why it can't be.
/// `carry` is for a wake-up only.
pub(crate) fn add(
    tx: &Connection,
    session: &str,
    wakeup: NewWakeup<'_>,
    created_by: Option<SessionId>,
    carry: Option<&Carry>,
    now: i64,
) -> rusqlite::Result<Result<String, String>> {
    let NewWakeup {
        prompt,
        name,
        cadence,
        expires_in_ms,
        max_runs,
    } = wakeup;
    if prompt.trim().is_empty() {
        return Ok(Err("the prompt is empty".into()));
    }
    if prompt.len() > MAX_PROMPT {
        return Ok(Err(format!("the prompt is over {MAX_PROMPT} bytes")));
    }
    if let Some(name) = name {
        let fine = !name.is_empty()
            && name.len() <= MAX_NAME
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !fine {
            return Ok(Err(format!(
                "a name is 1 to {MAX_NAME} letters, digits, - _ or ."
            )));
        }
        let taken = tx
            .query_row(
                "SELECT 1 FROM schedules WHERE session_id = ?1 AND name = ?2 AND ended IS NULL",
                [session, name],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if taken {
            return Ok(Err(format!("the session has a wake-up named {name}")));
        }
    }
    let (cadence, next) = match cadence {
        WakeupCadence::Every { every_ms } if every_ms < MIN_EVERY_MS => {
            return Ok(Err("an interval is at least 1 minute".into()));
        }
        WakeupCadence::Every { every_ms } => {
            let Some(next) = i64::try_from(every_ms)
                .ok()
                .and_then(|every| now.checked_add(every))
            else {
                return Ok(Err("the interval is too long".into()));
            };
            (cadence, next)
        }
        WakeupCadence::Cron { cron } => {
            let cron = match normal_cron(&cron) {
                Ok(cron) => cron,
                Err(e) => return Ok(Err(e)),
            };
            let repeat = Repeat::Cron { cron: cron.clone() };
            let Some(next) = next_slot(&repeat, now, now) else {
                return Ok(Err("the cron expression never matches".into()));
            };
            (WakeupCadence::Cron { cron }, next)
        }
        WakeupCadence::At { at_ms } if at_ms <= now => {
            return Ok(Err("that time has passed: give a later one".into()));
        }
        WakeupCadence::At { at_ms } => (cadence, at_ms),
    };
    if max_runs == Some(0) || expires_in_ms == Some(0) {
        return Ok(Err("a limit is at least 1".into()));
    }
    if cadence.once() && (expires_in_ms.is_some() || max_runs.is_some()) {
        return Ok(Err(
            "a wake-up fires once: it takes no expiry or run limit".into()
        ));
    }
    let expires = match expires_in_ms {
        Some(ms) => match i64::try_from(ms).ok().and_then(|ms| now.checked_add(ms)) {
            Some(at) => Some(at),
            None => return Ok(Err("the expiry is too far off".into())),
        },
        None => None,
    };
    if !cadence.once() && expires.is_some_and(|at| at <= next) {
        return Ok(Err(
            "it expires before its first wake, so it would never wake".into(),
        ));
    }
    let carry = carry.filter(|c| cadence.once() && !c.reports.is_empty());
    let reports = carry.map(|c| serde_json::to_string(&c.reports).expect("reports encode"));
    let cadence = serde_json::to_string(&cadence).expect("a cadence encodes");
    // Short enough to type, from the random end of a ULID.
    for _ in 0..8 {
        let id = ulid::Ulid::generate().to_string()[20..].to_ascii_lowercase();
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO schedules (id, kind, name, session_id, prompt, cadence, \
             created_by, created_ms, anchor_ms, expires_ms, max_runs, next_ms, armed_in, \
             reports) \
             VALUES (?1, 'heartbeat', ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                id,
                name,
                session,
                prompt,
                cadence,
                created_by.map(|s| s.to_string()),
                now,
                expires,
                max_runs,
                next,
                carry.map(|c| c.armed_in.as_str()),
                reports,
            ],
        )?;
        if inserted == 1 {
            return Ok(Ok(id));
        }
    }
    Ok(Err("cannot find a free ID".into()))
}

/// Ends the live wake-up `id` of `session`: whether there was one. Only
/// the ID names a wake-up here: a name can come to belong to another one
/// once the first has ended, so a client that knows a wake-up by name
/// resolves it to its ID when it asks.
pub(crate) fn remove(tx: &Connection, session: &str, id: &str, now: i64) -> rusqlite::Result<bool> {
    let live: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM schedules WHERE session_id = ?1 AND id = ?2 \
         AND ended IS NULL AND kind = 'heartbeat')",
        [session, id],
        |r| r.get(0),
    )?;
    if live {
        end(tx, id, WakeupEnd::Removed {}, now)?;
    }
    Ok(live)
}

/// Ends every live wake-up of `session` for `why`.
pub(crate) fn end_all(
    tx: &Connection,
    session: &str,
    why: WakeupEnd,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE schedules SET ended = ?2, ended_ms = ?3, pending_ms = NULL, next_ms = NULL \
         WHERE session_id = ?1 AND kind = 'heartbeat' AND ended IS NULL",
        params![session, end_text(why), now],
    )
    .map(drop)
}

/// Wall-clock `ms` in the Mac's local zone, as `HH:MM`, with the date when
/// it isn't today.
pub(crate) fn local(ms: i64, now: i64) -> String {
    let at = |ms| -> Option<DateTime<Local>> { Local.timestamp_millis_opt(ms).single() };
    match (at(ms), at(now)) {
        (Some(t), Some(n)) if t.date_naive() == n.date_naive() => t.format("%H:%M").to_string(),
        (Some(t), _) => t.format("%b %-d %H:%M").to_string(),
        _ => "an unknown time".into(),
    }
}

/// The prompt a wake sends: `run` is this wake's number.
fn wake_text(beat: &Wakeup, run: u32, now: i64) -> String {
    let Some(repeat) = beat.cadence.repeat() else {
        return format!(
            "Wake-up you set at {}:\n{}",
            local(beat.created_ms, now),
            beat.prompt
        );
    };
    let mut facts = vec![match beat.max_runs {
        Some(max) => format!("run {run} of at most {max}"),
        None => format!("run {run}"),
    }];
    facts.push(repeat.text());
    if let Some(at) = beat.expires_ms {
        facts.push(format!("until {}", local(at, now)));
    }
    let remove_key = beat.name.as_deref().unwrap_or(&beat.id);
    chasm_model::envelope::wakeup_text(
        beat.name.as_deref(),
        remove_key,
        &facts.join(", "),
        &beat.prompt,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(anchor_ms: i64, every_ms: u64, after_ms: i64) -> i64 {
        next_slot(&Repeat::Every { every_ms }, anchor_ms, after_ms).unwrap()
    }

    fn shown(id: usize, prompt: &str, ended: bool) -> Wakeup {
        Wakeup {
            id: format!("b{id}"),
            prompt: prompt.to_owned(),
            ended: ended.then_some((WakeupEnd::Removed {}, 1)),
            ..beat(WakeupCadence::Every { every_ms: 60_000 })
        }
    }

    #[test]
    fn a_snapshot_caps_how_many_schedules_and_how_long_their_prompts() {
        let long = "é".repeat(MAX_PROMPT / 2);
        let beats: Vec<_> = (0..SNAPSHOT_LIVE + 30)
            .map(|n| shown(n, &long, false))
            .chain((0..SNAPSHOT_ENDED + 30).map(|n| shown(1000 + n, "short", true)))
            .collect();
        let kept = capped(beats);
        assert_eq!(kept.len(), SNAPSHOT_LIVE + SNAPSHOT_ENDED);
        assert_eq!(
            kept[SNAPSHOT_LIVE - 1].id,
            format!("b{}", SNAPSHOT_LIVE - 1)
        );
        // The ended ones are the first of those that are listed, the latest.
        assert_eq!(kept[SNAPSHOT_LIVE].id, "b1000");
        assert_eq!(kept[0].prompt.chars().count(), SNAPSHOT_PROMPT + 1);
        assert!(kept[0].prompt.ends_with(CUT));
        assert_eq!(kept.last().unwrap().prompt, "short");
        // A prompt that fits is left alone.
        assert_eq!(
            capped(vec![shown(1, "check CI", false)])[0].prompt,
            "check CI"
        );
    }

    /// A database with session `S` in a folder that exists.
    fn with_session() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::open(&dir.path().join(crate::db::DB_FILE)).unwrap();
        db.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, created_at) \
             VALUES (?1, 'default', ?2, 0)",
            params![S, dir.path().to_str().unwrap()],
        )
        .unwrap();
        (dir, db)
    }
    const S: &str = "01HZY3J9Q4K8M2N5P7R9T1V3W5";
    const MIN: i64 = 60_000;

    fn arm(db: &Connection, cadence: WakeupCadence, expires_in_ms: Option<u64>) -> String {
        let beat = NewWakeup {
            prompt: "p",
            name: None,
            cadence,
            expires_in_ms,
            max_runs: None,
        };
        add(db, S, beat, None, None, 0).unwrap().unwrap()
    }

    fn get(db: &Connection, id: &str) -> Wakeup {
        load(db, id).unwrap().unwrap()
    }

    #[test]
    fn a_restore_brings_back_what_the_archive_ended_and_only_that() {
        let (_dir, mut db) = with_session();
        let every = WakeupCadence::Every { every_ms: 600_000 };
        let removed = arm(&db, every.clone(), None);
        assert!(remove(&db, S, &removed, 1).unwrap());
        let soon = arm(&db, WakeupCadence::At { at_ms: 5 * MIN }, None);
        let later = arm(&db, WakeupCadence::At { at_ms: 90 * MIN }, None);
        let beat = arm(&db, every.clone(), None);
        let expiring = arm(&db, every, Some(20 * MIN as u64));

        assert_eq!(hold_session(&db, S, MIN).unwrap(), (2, 2));
        for id in [&soon, &later, &beat, &expiring] {
            let ended = get(&db, id).ended;
            assert_eq!(ended, Some((WakeupEnd::Archived {}, MIN)));
        }
        // Nothing fires meanwhile, nor is it pruned with what ended.
        assert!(fall_due(&mut db, 61 * MIN).unwrap().is_empty());
        assert_eq!(prune(&db, 62 * MIN).unwrap(), 1);

        let now = 63 * MIN;
        assert_eq!(restore_session(&db, S, false, now).unwrap(), 1);
        fall_due(&mut db, now).unwrap();
        // The wake-up that was due fires at once, the other in its time.
        assert_eq!(get(&db, &soon).pending_ms, Some(5 * MIN));
        let later = get(&db, &later);
        assert_eq!((later.pending_ms, later.next_ms), (None, Some(90 * MIN)));
        // The six slots missed leave nothing, and it keeps its times.
        let beat = get(&db, &beat);
        assert_eq!((beat.pending_ms, beat.next_ms), (None, Some(70 * MIN)));
        let expired = get(&db, &expiring).ended;
        assert_eq!(expired, Some((WakeupEnd::Expired {}, now)));

        // Brought back once: the next restore finds what the next archive
        // ended.
        assert!(remove(&db, S, &beat.id, now).unwrap());
        assert_eq!(hold_session(&db, S, now).unwrap(), (2, 0));
        restore_session(&db, S, false, now).unwrap();
        assert_eq!(get(&db, &beat.id).ended, Some((WakeupEnd::Removed {}, now)));
    }

    #[test]
    fn wakeups_end_with_the_reason_when_their_folder_is_gone() {
        let (_dir, mut db) = with_session();
        let id = arm(&db, WakeupCadence::At { at_ms: 5 * MIN }, None);
        hold_session(&db, S, MIN).unwrap();
        assert_eq!(restore_session(&db, S, true, 9 * MIN).unwrap(), 0);
        assert!(fall_due(&mut db, 9 * MIN).unwrap().is_empty());
        let gone = Some((WakeupEnd::FolderGone {}, 9 * MIN));
        assert_eq!(get(&db, &id).ended, gone);
        // It isn't tried again.
        restore_session(&db, S, false, 9 * MIN).unwrap();
        assert_eq!(get(&db, &id).ended, gone);
    }

    #[test]
    fn a_zone_change_moves_pending_cron_times_to_the_new_zone() {
        let new_york_tz = chrono::FixedOffset::west_opt(4 * 3600).unwrap();
        let helsinki_tz = chrono::FixedOffset::east_opt(3 * 3600).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut db = crate::db::open(&dir.path().join(crate::db::DB_FILE)).unwrap();
        let session = "01HZY3J9Q4K8M2N5P7R9T1V3W5";
        db.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, created_at) \
             VALUES (?1, 'default', '/w', 0)",
            [session],
        )
        .unwrap();
        let now = chrono::NaiveDateTime::parse_from_str("2026-06-01 12:00", "%Y-%m-%d %H:%M")
            .unwrap()
            .and_local_timezone(new_york_tz)
            .single()
            .unwrap()
            .timestamp_millis();
        let cron = Repeat::Cron {
            cron: "0 9 * * *".into(),
        };
        let new_york = cron.next_after(0, now, &new_york_tz).unwrap();
        let beat = |id: &str, cadence: &WakeupCadence, next: i64| {
            db.execute(
                "INSERT INTO schedules (id, kind, session_id, prompt, cadence, created_ms, \
                 anchor_ms, next_ms) VALUES (?1, 'heartbeat', ?2, 'p', ?3, 0, 0, ?4)",
                params![id, session, serde_json::to_string(cadence).unwrap(), next],
            )
            .unwrap();
        };
        let daily = WakeupCadence::Cron {
            cron: "0 9 * * *".into(),
        };
        beat("cron", &daily, new_york);
        beat("due", &daily, now - 1);
        beat(
            "every",
            &WakeupCadence::Every {
                every_ms: 3_600_000,
            },
            now + 5,
        );
        let spec = serde_json::json!({
            "profile": "default",
            "proposal": {
                "title": "Crash reports",
                "brief": "Only crashes on startup.",
                "matches": "new crash reports",
                "trigger": { "New": {} },
                "lifetime": { "Ongoing": {} },
                "cron": "0 9 * * *",
                "sources": [],
            },
        });
        let spec = serde_json::from_value(spec).unwrap();
        for (id, failures, at) in [
            ("w", 0, new_york),
            ("retrying", 1, now + MIN_EVERY_MS as i64),
            ("failed", 1, new_york),
        ] {
            crate::watches::store::add(&db, id, session, &spec, 0).unwrap();
            db.execute(
                "UPDATE watches SET next_ms = ?2, failures = ?3 WHERE id = ?1",
                params![id, at, failures],
            )
            .unwrap();
        }
        // The first look moves nothing while the zone stays.
        let mut zone = Zone::default();
        let mono = Instant::now();
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let source = ZoneSource {
            tz: Some("America/New_York".into()),
            target: None,
            replaced: None,
        };
        assert_eq!(
            zone.look(&source, mono, wall),
            ZoneLook::Settling(ZONE_SETTLE)
        );
        assert_eq!(
            zone.look(&source, mono + ZONE_SETTLE, wall + ZONE_SETTLE),
            ZoneLook::Move
        );
        assert_eq!(
            rezone_in(&mut db, now, &new_york_tz).unwrap(),
            Vec::<String>::new()
        );
        zone.applied(source.clone());
        assert_eq!(
            zone.look(&source, mono + ZONE_SETTLE, wall + ZONE_SETTLE),
            ZoneLook::Same
        );
        let next = |db: &Connection, table: &str, id: &str| -> Option<i64> {
            db.query_row(
                &format!("SELECT next_ms FROM {table} WHERE id = ?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(next(&db, "schedules", "cron"), Some(new_york));
        assert_eq!(next(&db, "watches", "w"), Some(new_york));

        // The zone changes: schedules move only once both monotonic and wall
        // clocks have cleared ZONE_SETTLE (a backward wall-clock step keeps
        // settling so chrono's SystemTime cache cannot still hold the old zone).
        let changed = ZoneSource {
            tz: Some("Europe/Helsinki".into()),
            target: None,
            replaced: None,
        };
        assert_ne!(changed, source);
        let m1 = mono + ZONE_SETTLE;
        let w1 = wall + ZONE_SETTLE;
        assert_eq!(zone.look(&changed, m1, w1), ZoneLook::Settling(ZONE_SETTLE));
        assert_eq!(
            zone.look(&changed, m1 + ZONE_SETTLE, w1 + Duration::from_millis(900)),
            ZoneLook::Settling(Duration::from_millis(200))
        );
        let w_back = w1 - Duration::from_millis(200);
        assert_eq!(
            zone.look(&changed, m1 + ZONE_SETTLE, w_back),
            ZoneLook::Settling(ZONE_SETTLE)
        );
        assert_eq!(
            zone.look(&changed, m1 + ZONE_SETTLE * 2, w_back + ZONE_SETTLE),
            ZoneLook::Move
        );
        assert_eq!(rezone_in(&mut db, now, &helsinki_tz).unwrap(), [session]);
        zone.applied(changed);
        let helsinki = cron.next_after(0, now, &helsinki_tz).unwrap();
        assert!(helsinki < new_york);
        assert_eq!(
            helsinki_tz
                .timestamp_millis_opt(helsinki)
                .single()
                .unwrap()
                .format("%H:%M")
                .to_string(),
            "09:00"
        );
        assert_eq!(next(&db, "schedules", "cron"), Some(helsinki));
        assert_eq!(next(&db, "watches", "w"), Some(helsinki));
        // A slot due already fires as it is, an interval keeps its elapsed
        // time, and a failed watch keeps a sooner retry but not a later slot.
        assert_eq!(next(&db, "schedules", "due"), Some(now - 1));
        assert_eq!(next(&db, "schedules", "every"), Some(now + 5));
        assert_eq!(
            next(&db, "watches", "retrying"),
            Some(now + MIN_EVERY_MS as i64)
        );
        assert_eq!(next(&db, "watches", "failed"), Some(helsinki));
    }

    #[test]
    fn slots_stay_on_the_anchor_and_skip_what_is_past() {
        let every = 600_000;
        assert_eq!(interval(1_000, every, 1_000), 601_000);
        assert_eq!(interval(1_000, every, 600_999), 601_000);
        assert_eq!(interval(1_000, every, 601_000), 1_201_000);
        // Asleep through three slots: the next one after now.
        assert_eq!(interval(1_000, every, 2_000_000), 2_401_000);
        // Never at or before the anchor.
        assert_eq!(interval(1_000, every, 0), 601_000);
    }

    #[test]
    fn a_wall_clock_jump_holds_firing_back_for_two_awake_minutes() {
        let t0 = Instant::now();
        let mut clock = Clock::new(1_000_000, t0);
        let s = Duration::from_secs;
        assert!(!clock.look(1_030_000, t0 + s(30)), "time passing");
        // The Mac slept an hour: the wall clock ran, the monotonic didn't.
        assert!(clock.look(1_030_000 + 3_600_000 + 5_000, t0 + s(35)));
        assert!(clock.look(1_030_000 + 3_600_000 + 65_000, t0 + s(95)));
        assert!(!clock.look(1_030_000 + 3_600_000 + 125_000, t0 + s(155)));
        assert!(!clock.look(1_030_000 + 3_600_000 + 155_000, t0 + s(185)));
    }

    #[test]
    fn the_thread_sleeps_until_the_sooner_look_and_survives_either_failing() {
        let s = Duration::from_secs;
        assert_eq!(soonest([Ok(s(20)), Ok(s(5))]), s(5));
        assert_eq!(soonest([Ok(s(90)), Ok(s(45))]), TICK);
        assert_eq!(soonest([Err("db".into()), Ok(s(5))]), s(5));
        assert_eq!(soonest([Ok(s(7)), Err("db".into())]), s(7));
        assert_eq!(soonest([Err("a".into()), Err("b".into())]), TICK);
    }

    #[test]
    fn wake_state_uses_session_index_and_resolves_without_db() {
        let (_dir, db) = with_session();
        let plan: Vec<String> = db
            .prepare(
                "EXPLAIN QUERY PLAN \
                 SELECT p.source, p.status, p.wait_turn, o.status FROM prompts p \
                 LEFT JOIN outbox o ON o.intent_id = p.intent_id \
                 WHERE p.session_id = ?1 AND p.source LIKE '%\"Heartbeat\":{\"id\":\"%' \
                 ORDER BY p.action_id DESC",
            )
            .unwrap()
            .query_map([S], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|l| l.contains("prompts_session_action")),
            "expected prompts_session_action index, got: {plan:?}"
        );
        assert!(
            !plan.iter().any(|l| l.contains("TEMP B-TREE")),
            "unexpected temp sort in plan: {plan:?}"
        );

        let add_beat = |id: &str, runs: u32| {
            db.execute(
                "INSERT INTO schedules (id, kind, session_id, prompt, cadence, created_ms, \
                 anchor_ms, runs) VALUES (?1, 'heartbeat', ?2, 'p', \
                 '{\"Every\":{\"every_ms\":60000}}', 1, 1, ?3)",
                params![id, S, runs],
            )
            .unwrap();
        };
        let mut req_seq = 1u32;
        let mut add_prompt = |act: &str,
                              beat: &str,
                              status: &str,
                              wait_turn: Option<&str>,
                              out: Option<&str>| {
            let intent = out.map(|_| format!("dispatch:{S}:1:{act}"));
            let src = format!(
                "{{\"Chasm\":{{\"reason\":{{\"Heartbeat\":{{\"id\":\"{beat}\",\"once\":false,\"run\":1}}}}}}}}"
            );
            db.execute(
                "INSERT INTO prompts (action_id, session_id, text, mode, status, run, \
                     intent_id, wait_turn, queued_at, source) \
                     VALUES (?1, ?2, 'p', 'queue', ?3, '1', ?4, ?5, 1, ?6)",
                params![act, S, status, intent, wait_turn, src],
            )
            .unwrap();
            if let (Some(intent), Some(out)) = (intent, out) {
                let mut req_id = [0u8; 16];
                req_id[0..4].copy_from_slice(&req_seq.to_le_bytes());
                db.execute(
                    "INSERT INTO outbox (intent_id, session_id, run_id, req_id, kind, \
                         payload, status, created_at, seq) \
                         VALUES (?1, ?2, '1', ?3, 'prompt', X'00', ?4, 1, ?5)",
                    params![intent, S, &req_id[..], out, req_seq as i64],
                )
                .unwrap();
                req_seq += 1;
            }
        };

        for id in ["queued", "waiting", "started", "steered", "failed", "multi"] {
            add_beat(id, 1);
        }
        add_prompt("01A1", "queued", "queued", None, None);
        add_prompt(
            "01A2",
            "waiting",
            "dispatched",
            Some("1.2"),
            Some("written"),
        );
        add_prompt(
            "01A3",
            "started",
            "dispatched",
            Some("1.1"),
            Some("written"),
        );
        add_prompt("01A4", "steered", "dispatched", None, Some("written"));
        add_prompt("01A5", "failed", "dispatched", Some("1.2"), Some("failed"));
        // Earlier written prompt superseded by a newer queued prompt for the same wake-up.
        add_prompt("01A6", "multi", "dispatched", Some("1.2"), Some("written"));
        add_prompt("01A7", "multi", "queued", None, None);

        let tracked = recent(&db, S).unwrap();
        let running = LiveState {
            run: RunState::Running {
                run: chasm_model::RunSeq(1),
            },
            last_turn: Some(TurnId {
                run: chasm_model::RunSeq(1),
                n: 2,
            }),
            ..LiveState::default()
        };
        let resolved: HashMap<String, Option<WakeState>> = started(&tracked, &running)
            .into_iter()
            .map(|b| (b.id, b.wake))
            .collect();
        assert_eq!(resolved["queued"], Some(WakeState::Queued {}));
        assert_eq!(resolved["waiting"], Some(WakeState::Sent {}));
        assert_eq!(resolved["started"], None);
        assert_eq!(resolved["steered"], None);
        assert_eq!(resolved["failed"], None);
        assert_eq!(resolved["multi"], Some(WakeState::Queued {}));

        // Once the run is no longer running, a waiting Sent wake is dropped too.
        let ended = LiveState {
            run: LiveState::default().run,
            ..running
        };
        let after_end: HashMap<String, Option<WakeState>> = started(&tracked, &ended)
            .into_iter()
            .map(|b| (b.id, b.wake))
            .collect();
        assert_eq!(after_end["waiting"], None);
        assert_eq!(after_end["queued"], Some(WakeState::Queued {}));
    }

    fn beat(cadence: WakeupCadence) -> Wakeup {
        Wakeup {
            id: "k3x9ab".into(),
            name: None,
            prompt: "Check CI.".into(),
            cadence,
            created_ms: 0,
            next_ms: None,
            pending_ms: None,
            runs: 0,
            max_runs: None,
            expires_ms: None,
            last_coalesced_ms: None,
            ended: None,
            wake: None,
        }
    }
}
