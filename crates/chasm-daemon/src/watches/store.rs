//! Persistence of watches, their item memory, runs and finding batches.
//!
//! A check is a **claim**: [`claim`] takes one due active watch in an
//! immediate transaction, opens its run and counts the attempt, snapshotting
//! the watch's generation. Everything after that happens without the
//! database until [`finish`], which in one transaction closes the run only
//! if it is still the watch's open claim at the same generation and the
//! watch is still active, then writes the item memory, at most one finding
//! batch, the outcome and the next slot. A caller whose `finish` failed
//! closes the claim with [`abandon`]. Pausing, resuming and ending bump the
//! generation and close any open claim ([`pause`], [`resume`], [`end`]), so
//! a check that outlives one commits nothing. [`recover`] closes the claims
//! a previous chasmd left open.
//!
//! A check that fails is tried again soon, then at the watch's slots
//! ([`backoff`]). One that failed as its service couldn't be reached never
//! pauses the watch, however long that lasts; others do once they last
//! ([`Trouble::lasting`]). A pause chasm makes is itself a batch without items
//! ([`Card::paused`]), so the watch's agent hears of it as it does of
//! findings.
//!
//! The stored spec is the JSON of a [`WatchSpec`]. Run results, pause and
//! end reasons are stored as the JSON of [`WatchRunOutcome`], [`WatchPause`]
//! and [`WatchEnd`]; a finding batch as a [`Card`], a
//! [`WatchFinding`](chasm_protocol::WatchFinding)
//! without its row fields. Item keys are stored as [`item_key`].
//!
//! Item memory lives for the life of the watch: ending one deletes it, but
//! for one its session's archive ended, which a restore brings back
//! ([`hold_session`], [`restore_session`]).
//! Beyond [`MAX_KEYS`] items a scan forgets those least recently seen, never
//! its own, so an item that returns after being forgotten is unknown to the
//! watch again: a new arrival, eligible to alert once more.
//! Finding batches stay with the session. A watch keeps its latest
//! [`KEEP_RUNS`] run summaries.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chasm_protocol::{
    FindingId, FindingItem, Repeat, WatchEnd, WatchKey, WatchPause, WatchRunOutcome, WatchSpec,
    WatchStage, WatchTrigger,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::rule::{self, Memory, Observation, Rule};
use crate::schedule::next_slot;

/// The most item keys a watch remembers, and the most distinct seeds it
/// starts with. A scan past it forgets the least recently seen keys.
pub(crate) const MAX_KEYS: u32 = 50_000;

/// How many run summaries a watch keeps.
const KEEP_RUNS: i64 = 20;

/// Faults with no complete scan between them, inconclusive scans in a row
/// (failed checks between them don't break the run) or crashes in a row
/// before a watch pauses; the first two only once [`Trouble::lasting`].
pub(crate) const PAUSE_AFTER: u32 = 3;

/// How long a watch that has worked puts up with faults or inconclusive
/// scans, so an outage that reads as neither network nor rate limit, such
/// as an error page, doesn't end a long watch.
const PATIENCE_MS: i64 = 24 * 60 * 60 * 1000;

/// An item's key as `watch_items` stores it and as seeds and ignored keys
/// are matched: JSON `[source, id]`.
pub(crate) fn item_key(key: &WatchKey) -> String {
    serde_json::to_string(&(&key.source, &key.id)).expect("strings encode")
}

/// Reads a stored `WatchSpec`.
pub(crate) fn parse_spec(text: &str) -> Result<WatchSpec, String> {
    serde_json::from_str(text).map_err(|e| format!("unreadable watch spec: {e}"))
}

/// The title in the stored spec `text`, which may not read as one.
fn title(text: &str) -> String {
    parse_spec(text).map_or_else(|_| "(unreadable watch)".into(), |s| s.proposal.title)
}

/// The next slot of `spec` after `after`, never past the watch's expiry,
/// so an expiring watch falls due to end. A cron expression with no slot
/// left leaves only the expiry, if any.
fn next(spec: &WatchSpec, anchor: i64, after: i64, expires: Option<i64>) -> i64 {
    next_in(spec, anchor, after, expires, &chrono::Local)
}

fn next_in<Tz: chrono::TimeZone>(
    spec: &WatchSpec,
    anchor: i64,
    after: i64,
    expires: Option<i64>,
    tz: &Tz,
) -> i64 {
    let slot = spec
        .proposal
        .repeat
        .next_after(anchor, after, tz)
        .unwrap_or(i64::MAX);
    expires.map_or(slot, |e| slot.min(e))
}

/// A finding batch as stored in `watch_findings.body`: a `WatchFinding`
/// without the fields its row holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Card {
    pub title: String,
    pub items: Vec<FindingItem>,
    /// Its items changed rather than newly matched.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
    /// The watch paused for this; there are no items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<WatchPause>,
}

/// One record of a complete, validated scan, in the order its sources gave
/// them. A scan holds each key once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Found {
    pub key: WatchKey,
    /// The checking agent's verdict, `None` for an explicit unknown.
    pub verdict: Option<bool>,
    pub summary: String,
    pub reason: String,
    /// Read from the record, HTTP(S) only.
    pub link: Option<String>,
    /// A hash of the record as judged ([`super::observations::content`]).
    pub content: i64,
}

/// What a check came to: what [`super::runner::check`] returns and
/// [`finish`] commits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A complete, validated scan.
    Scan(Vec<Found>),
    /// A source needs a sign-in or refused: pauses at once.
    Blocked(String),
    /// A fault: backs off, and pauses once it lasts ([`Trouble::lasting`]).
    Failed { stage: WatchStage, reason: String },
    /// Its service couldn't be reached or limits its rate: backs off,
    /// never pauses.
    Unreachable { stage: WatchStage, reason: String },
    /// Backs off, never pauses.
    TimedOut(WatchStage),
    /// A failure a retry won't fix, such as a model that isn't available:
    /// pauses at once for `pause`.
    Halt {
        stage: WatchStage,
        reason: String,
        pause: WatchPause,
    },
}

/// A claimed check: what it runs and what [`finish`] checks it against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    pub watch: String,
    pub run: i64,
    pub generation: i64,
    pub session: String,
    /// The watch's spec, which can't change while the claim holds.
    pub spec: Arc<WatchSpec>,
}

/// The result of [`claim`].
#[derive(Debug, Default)]
pub(crate) struct Claimed {
    pub claim: Option<Claim>,
    /// Sessions with a watch that ended or paused instead of being claimed:
    /// expired, out of runs or with an unreadable spec.
    pub changed: Vec<String>,
}

/// The result of [`finish`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Finished {
    /// The check committed. `batch_id` is its finding batch, if it found
    /// anything or paused the watch; publishing it is the caller's.
    Committed {
        session: String,
        batch_id: Option<i64>,
    },
    /// The claim was cancelled, finished already or its watch changed;
    /// nothing was written.
    Stale,
}

fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("watch rows encode")
}

/// Adds active watch `id` of `session`: its first check is due at once, its
/// expiry is fixed and its seeds are written, standing for the first scan
/// when they are complete. A spec with more than [`MAX_KEYS`] distinct
/// seeds is an error and adds nothing.
pub(crate) fn add(
    tx: &Connection,
    id: &str,
    session: &str,
    spec: &WatchSpec,
    now: i64,
) -> rusqlite::Result<()> {
    let p = &spec.proposal;
    let seeds: Vec<(String, Option<bool>)> = (p.seeds.iter())
        .map(|seed| (item_key(&seed.key), seed.last))
        .collect();
    let distinct: HashSet<&str> = seeds.iter().map(|(key, _)| key.as_str()).collect();
    if distinct.len() > MAX_KEYS as usize {
        return Err(rusqlite::Error::ToSqlConversionFailure(
            format!("more than the {MAX_KEYS} distinct seeds a watch remembers").into(),
        ));
    }
    let expires =
        (p.expires_in_ms).map(|ms| now.saturating_add(i64::try_from(ms).unwrap_or(i64::MAX)));
    tx.execute(
        "INSERT INTO watches (id, session, spec, state, generation, created_ms, state_ms, \
         anchor_ms, next_ms, expires_ms, baseline_done) \
         VALUES (?1, ?2, ?3, 'active', 1, ?4, ?4, ?4, ?4, ?5, ?6)",
        params![id, session, json(spec), now, expires, p.seeds_complete],
    )?;
    for (key, last) in &seeds {
        write_item(tx, id, key, rule::seed(*last))?;
    }
    Ok(())
}

/// Closes the open claim of watch `id`, if any, as `result`.
fn close_claim(
    tx: &Connection,
    id: &str,
    result: &WatchRunOutcome,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE watch_runs SET ended_ms = ?2, result = ?3 WHERE watch = ?1 AND ended_ms IS NULL",
        params![id, now, json(result)],
    )?;
    trim_runs(tx, id)
}

/// Pauses active watch `id` for `why`, cancelling its check. Whether it
/// was active. Its agent isn't told ([`tell_paused`]).
pub(crate) fn pause(
    tx: &Connection,
    id: &str,
    why: &WatchPause,
    now: i64,
) -> rusqlite::Result<bool> {
    let paused = tx.execute(
        "UPDATE watches SET state = 'paused', generation = generation + 1, state_ms = ?2, \
         reason = ?3, next_ms = NULL WHERE id = ?1 AND state = 'active'",
        params![id, now, json(why)],
    )? > 0;
    if paused {
        close_claim(tx, id, &WatchRunOutcome::Cancelled {}, now)?;
    }
    Ok(paused)
}

/// Records the pause of watch `id`, titled `title`, for `why` by run `run`
/// as a finding batch, so its agent hears of it once. The batch's ID.
fn tell_paused(
    tx: &Connection,
    id: &str,
    title: &str,
    why: WatchPause,
    run: i64,
    now: i64,
) -> rusqlite::Result<i64> {
    let card = Card {
        title: title.to_owned(),
        items: vec![],
        changed: false,
        ended: false,
        paused: Some(why),
    };
    insert_batch(tx, id, run, &card, now)
}

/// Writes finding batch `card` of run `run` of watch `id`; its ID.
fn insert_batch(
    tx: &Connection,
    id: &str,
    run: i64,
    card: &Card,
    now: i64,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO watch_findings (watch, run_id, at_ms, body) VALUES (?1, ?2, ?3, ?4)",
        params![id, run, now, json(card)],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Drops word of a pause of watch `id` no prompt has carried: it no longer
/// holds.
fn untell_paused(tx: &Connection, id: &str) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM watch_findings WHERE watch = ?1 AND carried_by IS NULL AND \
         CASE WHEN json_valid(body) THEN json_extract(body, '$.paused') IS NOT NULL ELSE 0 END",
        [id],
    )
    .map(drop)
}

/// Resumes paused watch `id` with its memory: it checks again at once,
/// then on a clock anchored now. Whether it was paused.
pub(crate) fn resume(tx: &Connection, id: &str, now: i64) -> rusqlite::Result<bool> {
    let resumed = tx.execute(
        "UPDATE watches SET state = 'active', generation = generation + 1, state_ms = ?2, \
         reason = NULL, failures = 0, inconclusive = 0, faults = 0, trouble_ms = NULL, \
         crashes = 0, anchor_ms = ?2, next_ms = ?2 WHERE id = ?1 AND state = 'paused'",
        params![id, now],
    )? > 0;
    if resumed {
        untell_paused(tx, id)?;
    }
    Ok(resumed)
}

/// Ends watch `id` for `why`, cancelling its check and forgetting its
/// items. Whether it hadn't ended.
pub(crate) fn end(tx: &Connection, id: &str, why: &WatchEnd, now: i64) -> rusqlite::Result<bool> {
    let ended = tx.execute(
        "UPDATE watches SET state = 'ended', generation = generation + 1, state_ms = ?2, \
         reason = ?3, next_ms = NULL WHERE id = ?1 AND state != 'ended'",
        params![id, now, json(why)],
    )? > 0;
    if ended {
        close_claim(tx, id, &WatchRunOutcome::Cancelled {}, now)?;
        untell_paused(tx, id)?;
        tx.execute("DELETE FROM watch_items WHERE watch = ?1", [id])?;
    }
    Ok(ended)
}

/// Ends every watch of `session`, whose folder is gone for good.
pub(crate) fn folder_gone(tx: &Connection, session: &str, now: i64) -> rusqlite::Result<()> {
    end_all(tx, session, &WatchEnd::FolderGone {}, now)
}

/// Ends every watch of `session`, whose agent the user stopped for good.
pub(crate) fn stop_all(tx: &Connection, session: &str, now: i64) -> rusqlite::Result<()> {
    end_all(tx, session, &WatchEnd::Stopped {}, now)
}

fn end_all(tx: &Connection, session: &str, why: &WatchEnd, now: i64) -> rusqlite::Result<()> {
    let watches: Vec<String> = tx
        .prepare("SELECT id FROM watches WHERE session = ?1 AND state != 'ended'")?
        .query_map([session], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in watches {
        end(tx, &id, why, now)?;
    }
    Ok(())
}

/// Ends every watch of `session`, which is archived, for
/// [`restore_session`] to bring back: each keeps its items and what it was.
/// How many were active.
pub(crate) fn hold_session(tx: &Connection, session: &str, now: i64) -> rusqlite::Result<u32> {
    let held: Vec<(String, bool)> = tx
        .prepare(
            "UPDATE watches SET held = json_object('state', state, 'reason', reason, \
             'state_ms', state_ms), state = 'ended', generation = generation + 1, \
             state_ms = ?2, reason = ?3, next_ms = NULL \
             WHERE session = ?1 AND state != 'ended' \
             RETURNING id, json_extract(held, '$.state') = 'active'",
        )?
        .query_map(params![session, now, json(&WatchEnd::Archived {})], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, _) in &held {
        close_claim(tx, id, &WatchRunOutcome::Cancelled {}, now)?;
    }
    Ok(held.iter().filter(|(_, active)| *active).count() as u32)
}

/// Brings back the watches the archive of `session` ended, as of `now`. One
/// that was paused is paused again, for the same reason. An active one goes
/// on from its next slot, or falls due to end if it expired meanwhile. Its
/// troubles before the archive are forgotten, and it counts as new since
/// the slot before: if what it checks is gone, it pauses after
/// [`PAUSE_AFTER`] faults. With the session's folder `gone`, they end for
/// that instead.
pub(crate) fn restore_session(
    tx: &Connection,
    session: &str,
    gone: bool,
    now: i64,
) -> rusqlite::Result<()> {
    type Held = (String, String, Option<i64>, Option<i64>, bool);
    let held: Vec<Held> = tx
        .prepare(
            "UPDATE watches SET state = json_extract(held, '$.state'), \
             reason = json_extract(held, '$.reason'), state_ms = json_extract(held, '$.state_ms'), \
             generation = generation + 1, held = NULL WHERE session = ?1 AND held IS NOT NULL \
             RETURNING id, spec, anchor_ms, expires_ms, state = 'active'",
        )?
        .query_map([session], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, spec, anchor, expires, active) in held {
        if gone {
            end(tx, &id, &WatchEnd::FolderGone {}, now)?;
            continue;
        }
        if !active {
            continue;
        }
        let anchor = anchor.unwrap_or(now);
        // One whose spec can't be read is due, for its claim to pause it.
        let (anchor, due) = match parse_spec(&spec) {
            Ok(spec) => {
                let anchor = match &spec.proposal.repeat {
                    Repeat::Every { every_ms } => next_slot(&spec.proposal.repeat, anchor, now)
                        .zip(i64::try_from(*every_ms).ok())
                        .map_or(anchor, |(slot, every)| slot - every),
                    Repeat::Cron { .. } => now,
                };
                (anchor, next(&spec, anchor, now, expires))
            }
            Err(_) => (anchor, now),
        };
        tx.execute(
            "UPDATE watches SET failures = 0, inconclusive = 0, faults = 0, trouble_ms = NULL, \
             crashes = 0, anchor_ms = ?2, next_ms = ?3 WHERE id = ?1",
            params![id, anchor, due],
        )?;
    }
    Ok(())
}

/// Deletes every watch of `session` with its items, runs and findings.
pub(crate) fn delete_session(tx: &Connection, session: &str) -> rusqlite::Result<()> {
    for table in ["watch_items", "watch_runs", "watch_findings"] {
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE watch IN (SELECT id FROM watches WHERE session = ?1)"
            ),
            [session],
        )?;
    }
    tx.execute("DELETE FROM watches WHERE session = ?1", [session])
        .map(drop)
}

/// Closes the open claims of runs `runs` as interrupted by a clean stop of
/// chasmd; how many. Without penalty: nothing counts as failed, the
/// check doesn't count toward `max_runs`, and the watch stays due.
pub(crate) fn interrupt(db: &mut Connection, runs: &[i64], now: i64) -> rusqlite::Result<usize> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let watches: Vec<String> = tx
        .prepare(
            "UPDATE watch_runs SET ended_ms = ?2, result = ?3 \
             WHERE id IN (SELECT value FROM json_each(?1)) AND ended_ms IS NULL RETURNING watch",
        )?
        .query_map(
            params![json(&runs), now, json(&WatchRunOutcome::Interrupted {})],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    for id in &watches {
        trim_runs(&tx, id)?;
    }
    tx.commit()?;
    Ok(watches.len())
}

/// Closes the claims a previous chasmd left open as interrupted; how many.
/// Call before claiming anything. A clean stop closes its claims
/// ([`interrupt`]), so these are a crash's: each counts as a failed check,
/// so a check that keeps taking chasmd down pauses its watch, calling
/// `found` as [`finish_with`] does.
pub(crate) fn recover(
    db: &mut Connection,
    now: i64,
    found: &dyn Fn(&Connection, &str),
) -> rusqlite::Result<usize> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let open: Vec<(String, String, String, u32, i64)> = tx
        .prepare(
            "UPDATE watches SET failures = failures + 1, crashes = crashes + 1 WHERE id IN \
             (SELECT watch FROM watch_runs WHERE ended_ms IS NULL) \
             RETURNING id, session, spec, crashes, (SELECT id FROM watch_runs r \
               WHERE r.watch = watches.id AND r.ended_ms IS NULL)",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, session, spec, count, run) in &open {
        close_claim(&tx, id, &WatchRunOutcome::Interrupted {}, now)?;
        if *count >= PAUSE_AFTER {
            let why = WatchPause::Failures {
                count: *count,
                last: "chasmd stopped during the check".into(),
            };
            if pause(&tx, id, &why, now)? {
                tell_paused(&tx, id, &title(spec), why, *run, now)?;
                found(&tx, session);
            }
        }
    }
    tx.commit()?;
    Ok(open.len())
}

/// Whether run `run` still holds its watch's claim: open, its watch
/// active and of the run's generation.
pub(crate) fn holds(db: &Connection, run: i64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT 1 FROM watch_runs r JOIN watches w ON w.id = r.watch \
         WHERE r.id = ?1 AND r.ended_ms IS NULL AND w.state = 'active' \
           AND w.generation = r.generation",
        [run],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
}

/// When the earliest active watch without an open claim, and not in
/// `busy`, falls due.
pub(crate) fn next_due(db: &Connection, busy: &[String]) -> rusqlite::Result<Option<i64>> {
    db.query_row(
        "SELECT min(next_ms) FROM watches w WHERE state = 'active' AND next_ms IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM watch_runs r WHERE r.watch = w.id AND r.ended_ms IS NULL) \
         AND w.id NOT IN (SELECT value FROM json_each(?1))",
        [json(&busy)],
        |r| r.get(0),
    )
}

/// Claims the earliest due active watch without an open claim, as of
/// `now`, skipping those in `busy`: watches whose cancelled check hasn't
/// stopped yet. A due watch past its expiry or out of runs ends instead,
/// and one whose spec can't be read pauses, calling `found` as
/// [`finish_with`] does.
pub(crate) fn claim(
    db: &mut Connection,
    now: i64,
    busy: &[String],
    found: &dyn Fn(&Connection, &str),
) -> rusqlite::Result<Claimed> {
    let busy = json(&busy);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut out = Claimed::default();
    loop {
        let Some((id, session, text, generation, attempts, expires)) = tx
            .query_row(
                "SELECT id, session, spec, generation, attempts, expires_ms FROM watches w \
                 WHERE state = 'active' AND next_ms IS NOT NULL AND next_ms <= ?1 \
                 AND NOT EXISTS (SELECT 1 FROM watch_runs r \
                   WHERE r.watch = w.id AND r.ended_ms IS NULL) \
                 AND w.id NOT IN (SELECT value FROM json_each(?2)) \
                 ORDER BY next_ms, id LIMIT 1",
                params![now, busy],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, u32>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                    ))
                },
            )
            .optional()?
        else {
            break;
        };
        let spec = match parse_spec(&text) {
            Ok(spec) => spec,
            Err(detail) => {
                // The pause's batch belongs to a run, as every batch does.
                let failed = WatchRunOutcome::Failed {
                    stage: WatchStage::Lookup {},
                    reason: detail.clone(),
                };
                tx.execute(
                    "INSERT INTO watch_runs (watch, generation, started_ms, ended_ms, result) \
                     VALUES (?1, ?2, ?3, ?3, ?4)",
                    params![id, generation, now, json(&failed)],
                )?;
                let run = tx.last_insert_rowid();
                let why = WatchPause::Other { detail };
                pause(&tx, &id, &why, now)?;
                tell_paused(&tx, &id, &title(&text), why, run, now)?;
                found(&tx, &session);
                out.changed.push(session);
                continue;
            }
        };
        if expires.is_some_and(|e| e <= now) {
            end(&tx, &id, &WatchEnd::Expired {}, now)?;
            out.changed.push(session);
            continue;
        }
        if spec.proposal.max_runs.is_some_and(|max| attempts >= max) {
            end(&tx, &id, &WatchEnd::MaxRuns {}, now)?;
            out.changed.push(session);
            continue;
        }
        tx.execute(
            "INSERT INTO watch_runs (watch, generation, started_ms) VALUES (?1, ?2, ?3)",
            params![id, generation, now],
        )?;
        let run = tx.last_insert_rowid();
        out.claim = Some(Claim {
            watch: id,
            run,
            generation,
            session,
            spec: Arc::new(spec),
        });
        break;
    }
    tx.commit()?;
    out.changed.sort();
    out.changed.dedup();
    Ok(out)
}

fn write_item(tx: &Connection, watch: &str, key: &str, m: Memory) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO watch_items (watch, item_key, last_yes, reported, pending_new, content) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (watch, item_key) DO UPDATE SET \
         last_yes = excluded.last_yes, reported = excluded.reported, \
         pending_new = excluded.pending_new, content = excluded.content",
    )?
    .execute(params![
        watch,
        key,
        m.last,
        m.reported,
        m.pending_new,
        m.content
    ])
    .map(drop)
}

fn read_item(tx: &Connection, watch: &str, key: &str) -> rusqlite::Result<Option<Memory>> {
    tx.prepare_cached(
        "SELECT last_yes, reported, pending_new, content FROM watch_items \
         WHERE watch = ?1 AND item_key = ?2",
    )?
    .query_row([watch, key], |r| {
        Ok(Memory {
            last: r.get(0)?,
            reported: r.get(1)?,
            pending_new: r.get(2)?,
            content: r.get(3)?,
        })
    })
    .optional()
}

/// What a scan commits once its claim holds.
struct Applied {
    writes: Vec<(String, Memory)>,
    /// The keys of the scan's watched records, marked seen by its run.
    seen: Vec<String>,
    /// The scan adds keys to the watch's memory.
    adds: bool,
    /// Every item the scan reported, in scan order.
    items: Vec<FindingItem>,
    /// The watch's lifetime is satisfied.
    matched: bool,
}

/// What the watch's row becomes after a check, unless it ends.
enum Next {
    /// Stays active, next due at the slot.
    Slot(i64),
    Pause(WatchPause),
}

/// Commits claim `claim` with `outcome` at `now`: closes its run, writes
/// item memory and at most one finding batch, schedules the next check or
/// pauses, and ends a satisfied once-watch or one out of runs, all in one
/// transaction and only if the claim still holds.
pub(crate) fn finish(
    db: &mut Connection,
    claim: &Claim,
    outcome: Outcome,
    now: i64,
) -> rusqlite::Result<Finished> {
    finish_with(db, claim, outcome, now, &|_, _| {})
}

/// [`finish`], calling `found` with the transaction and the watch's
/// session when it writes a finding batch, a pause's included, before it
/// commits.
pub(crate) fn finish_with(
    db: &mut Connection,
    claim: &Claim,
    outcome: Outcome,
    now: i64,
    found: &dyn Fn(&Connection, &str),
) -> rusqlite::Result<Finished> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some((anchor, expires, attempts, failures, inconclusive, baseline_done, trouble)) = tx
        .query_row(
            "SELECT w.anchor_ms, w.expires_ms, w.attempts, w.failures, \
               w.inconclusive, w.baseline_done, w.faults, w.trouble_ms, w.last_ok_ms \
             FROM watches w \
             JOIN watch_runs r ON r.watch = w.id \
             WHERE w.id = ?1 AND r.id = ?2 AND r.generation = ?3 AND r.ended_ms IS NULL \
               AND w.state = 'active' AND w.generation = r.generation",
            params![claim.watch, claim.run, claim.generation],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, u32>(2)?,
                    r.get::<_, u32>(3)?,
                    r.get::<_, u32>(4)?,
                    r.get::<_, bool>(5)?,
                    Trouble {
                        faults: r.get(6)?,
                        since: r.get(7)?,
                        last_ok: r.get(8)?,
                    },
                ))
            },
        )
        .optional()?
    else {
        return Ok(Finished::Stale);
    };
    let spec = &*claim.spec;
    let anchor = anchor.unwrap_or(now);
    let slot = next(spec, anchor, now, expires);
    let retry = Next::Slot(backoff(slot, now, failures + 1));

    let mut applied = None;
    let mut fault = false;
    let (mut result, next) = match outcome {
        Outcome::Scan(found) => match scan(&tx, claim, baseline_done, &found)? {
            (a, c) if c.records > 0 && c.yes == 0 && c.no == 0 => {
                applied = Some(a);
                let count = inconclusive + 1;
                (
                    WatchRunOutcome::Inconclusive {
                        records: c.records,
                        unknown: c.unknown,
                    },
                    if trouble.lasting(count, anchor, now) {
                        Next::Pause(WatchPause::Inconclusive { count })
                    } else {
                        Next::Slot(slot)
                    },
                )
            }
            (a, c) => {
                let result = WatchRunOutcome::Ok {
                    records: c.records,
                    yes: c.yes,
                    no: c.no,
                    unknown: c.unknown,
                    alerts: a.items.len() as u32,
                    finding: None,
                    baseline: c.baseline,
                };
                applied = Some(a);
                (result, Next::Slot(slot))
            }
        },
        Outcome::Blocked(reason) => (
            WatchRunOutcome::Blocked {
                reason: reason.clone(),
            },
            Next::Pause(WatchPause::Blocked { detail: reason }),
        ),
        Outcome::Failed { stage, reason } => {
            fault = true;
            let count = trouble.faults + 1;
            let next = if trouble.lasting(count, anchor, now) {
                Next::Pause(WatchPause::Failures {
                    count,
                    last: reason.clone(),
                })
            } else {
                retry
            };
            (WatchRunOutcome::Failed { stage, reason }, next)
        }
        Outcome::Unreachable { stage, reason } => {
            (WatchRunOutcome::Failed { stage, reason }, retry)
        }
        Outcome::TimedOut(stage) => (WatchRunOutcome::TimedOut { stage }, retry),
        Outcome::Halt {
            stage,
            reason,
            pause,
        } => (
            WatchRunOutcome::Failed { stage, reason },
            Next::Pause(pause),
        ),
    };
    let ok = matches!(result, WatchRunOutcome::Ok { .. });
    // A complete scan uses up a run and clears the failures; only a
    // conclusive one clears the inconclusive scans. A failed check uses up
    // no run.
    let (attempts, failures, inconclusive) = match result {
        WatchRunOutcome::Ok { .. } => (attempts + 1, 0, 0),
        WatchRunOutcome::Inconclusive { .. } => (attempts + 1, 0, inconclusive + 1),
        WatchRunOutcome::Blocked { .. }
        | WatchRunOutcome::Failed { .. }
        | WatchRunOutcome::TimedOut { .. }
        | WatchRunOutcome::Cancelled {}
        | WatchRunOutcome::Interrupted {} => (attempts, failures + 1, inconclusive),
    };
    let complete = applied.is_some();
    let faults = if complete {
        0
    } else {
        trouble.faults + u32::from(fault)
    };
    let troubled = fault || matches!(result, WatchRunOutcome::Inconclusive { .. });
    let trouble_ms = match trouble.since {
        _ if ok => None,
        None if troubled => Some(now),
        since => since,
    };
    let matched = applied.as_ref().is_some_and(|a| a.matched);
    // The last run allowed ends the watch, whatever it found.
    let out_of_runs = spec.proposal.max_runs.is_some_and(|max| attempts >= max);

    let closed = tx.execute(
        "UPDATE watch_runs SET ended_ms = ?2, result = ?3 WHERE id = ?1 AND ended_ms IS NULL",
        params![claim.run, now, json(&result)],
    )?;
    debug_assert_eq!(closed, 1, "the claim held when read");

    let mut batch_id = None;
    if let Some(a) = applied {
        for (key, m) in &a.writes {
            write_item(&tx, &claim.watch, key, *m)?;
        }
        tx.execute(
            "UPDATE watch_items SET seen_run = ?3 \
             WHERE watch = ?1 AND item_key IN (SELECT value FROM json_each(?2))",
            params![claim.watch, json(&a.seen), claim.run],
        )?;
        if a.adds {
            forget(&tx, &claim.watch, claim.run)?;
        }
        tx.execute(
            "UPDATE watches SET baseline_done = 1 WHERE id = ?1",
            [&claim.watch],
        )?;
        if !a.items.is_empty() {
            let card = Card {
                title: spec.proposal.title.clone(),
                items: a.items,
                changed: spec.proposal.trigger == (WatchTrigger::Changed {}),
                ended: matched || out_of_runs,
                paused: None,
            };
            let id = insert_batch(&tx, &claim.watch, claim.run, &card, now)?;
            batch_id = Some(id);
            if let WatchRunOutcome::Ok { finding, .. } = &mut result {
                *finding = Some(FindingId(id));
            }
            tx.execute(
                "UPDATE watch_runs SET result = ?2 WHERE id = ?1",
                params![claim.run, json(&result)],
            )?;
        }
    }
    tx.execute(
        "UPDATE watches SET failures = ?2, inconclusive = ?3, attempts = ?6, \
         last_ok_ms = CASE WHEN ?4 THEN ?5 ELSE last_ok_ms END, \
         faults = ?7, trouble_ms = ?8, crashes = 0 WHERE id = ?1",
        params![
            claim.watch,
            failures,
            inconclusive,
            ok,
            now,
            attempts,
            faults,
            trouble_ms
        ],
    )?;
    if let Some(finding) = batch_id.filter(|_| matched) {
        end(
            &tx,
            &claim.watch,
            &WatchEnd::Matched {
                finding: FindingId(finding),
            },
            now,
        )?;
    } else if out_of_runs {
        end(&tx, &claim.watch, &WatchEnd::MaxRuns {}, now)?;
    } else {
        match next {
            Next::Pause(why) => {
                pause(&tx, &claim.watch, &why, now)?;
                let title = &spec.proposal.title;
                batch_id = Some(tell_paused(&tx, &claim.watch, title, why, claim.run, now)?);
            }
            Next::Slot(at) => {
                tx.execute(
                    "UPDATE watches SET next_ms = ?2 WHERE id = ?1",
                    params![claim.watch, at],
                )?;
            }
        }
    }
    trim_runs(&tx, &claim.watch)?;
    if batch_id.is_some() {
        found(&tx, &claim.session);
    }
    tx.commit()?;
    Ok(Finished::Committed {
        session: claim.session.clone(),
        batch_id,
    })
}

/// Closes claim `claim` as a check that failed to commit, for `reason`,
/// after [`finish`] returned an error: it counts as a failed check and
/// backs off, so the watch runs again without a restart. Writes nothing if
/// the claim no longer holds. It reads what `finish` reads, so a failure
/// there fails it too, and then only [`recover`] releases the claim.
pub(crate) fn abandon(
    db: &mut Connection,
    claim: &Claim,
    reason: String,
    now: i64,
) -> rusqlite::Result<Finished> {
    let outcome = Outcome::Failed {
        stage: WatchStage::Commit {},
        reason,
    };
    finish(db, claim, outcome, now)
}

/// Deletes the closed runs of `watch` beyond its latest [`KEEP_RUNS`].
fn trim_runs(tx: &Connection, watch: &str) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM watch_runs WHERE watch = ?1 AND ended_ms IS NOT NULL AND id NOT IN \
         (SELECT id FROM watch_runs WHERE watch = ?1 AND ended_ms IS NOT NULL \
          ORDER BY id DESC LIMIT ?2)",
        params![watch, KEEP_RUNS],
    )
    .map(drop)
}

/// How long a watch waits to retry after each of its first failures in a
/// row. After those it waits for its slots.
const RETRY_MS: [i64; 2] = [60_000, 5 * 60_000];

/// When to check again after the `count`th failure in a row: after
/// [`RETRY_MS`], never later than `slot`, the next slot, so a daily or
/// weekly watch loses minutes to a short failure rather than days. Slots
/// stay on the anchor or the clock times, so a retry that succeeds leaves
/// the schedule as it was.
fn backoff(slot: i64, now: i64, count: u32) -> i64 {
    RETRY_MS
        .get(count.saturating_sub(1) as usize)
        .map_or(slot, |wait| slot.min(now + wait))
}

/// How a watch has done since its last conclusive scan.
struct Trouble {
    faults: u32,
    /// When its first fault or inconclusive scan was.
    since: Option<i64>,
    last_ok: Option<i64>,
}

impl Trouble {
    /// Whether the `count`th fault or inconclusive scan pauses the watch:
    /// the [`PAUSE_AFTER`]th of one that never worked since `anchor`, when
    /// it was added or resumed, as it needs fixing; else only once they
    /// have gone on for [`PATIENCE_MS`].
    fn lasting(&self, count: u32, anchor: i64, now: i64) -> bool {
        let worked = self.last_ok.is_some_and(|ok| ok >= anchor);
        count >= PAUSE_AFTER
            && (!worked || self.since.is_some_and(|since| now - since >= PATIENCE_MS))
    }
}

/// Recomputes, as of `now`, when each active cron watch next checks, for
/// the local time zone in force: a zone change moves its clock times. A
/// watch due already is left due, and one retrying a failure keeps its
/// retry unless its next slot now comes sooner. The sessions of the
/// watches that moved.
pub(crate) fn rezone<Tz: chrono::TimeZone>(
    db: &mut Connection,
    now: i64,
    tz: &Tz,
) -> rusqlite::Result<Vec<String>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Each cron watch whose next check moves: its ID, session and new time.
    let moves: Vec<(String, String, i64)> = tx
        .prepare(
            "SELECT id, session, spec, anchor_ms, expires_ms, next_ms, failures FROM watches \
             WHERE state = 'active' AND next_ms > ?1",
        )?
        .query_map([now], |r| {
            let Ok(spec) = parse_spec(&r.get::<_, String>(2)?) else {
                return Ok(None);
            };
            if !matches!(spec.proposal.repeat, Repeat::Cron { .. }) {
                return Ok(None);
            }
            let (anchor, expires): (Option<i64>, Option<i64>) = (r.get(3)?, r.get(4)?);
            let (at, failures): (i64, u32) = (r.get(5)?, r.get(6)?);
            let slot = next_in(&spec, anchor.unwrap_or(now), now, expires, tz);
            let new = if failures > 0 { slot.min(at) } else { slot };
            Ok((new != at).then_some((r.get(0)?, r.get(1)?, new)))
        })?
        .filter_map(Result::transpose)
        .collect::<rusqlite::Result<_>>()?;
    let mut moved = Vec::new();
    for (id, session, new) in moves {
        tx.execute(
            "UPDATE watches SET next_ms = ?2 WHERE id = ?1",
            params![id, new],
        )?;
        moved.push(session);
    }
    tx.commit()?;
    Ok(moved)
}

/// A scan's verdicts over its distinct, not ignored keys.
struct Counts {
    records: u32,
    yes: u32,
    no: u32,
    unknown: u32,
    /// The scan records its keys without alerting.
    baseline: bool,
}

/// Forgets the keys of `watch` beyond [`MAX_KEYS`] that run `run` didn't
/// see, least recently seen first, then oldest first.
fn forget(tx: &Connection, watch: &str, run: i64) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "DELETE FROM watch_items WHERE rowid IN (\
           SELECT rowid FROM watch_items WHERE watch = ?1 AND seen_run < ?2 \
           ORDER BY seen_run, rowid \
           LIMIT max(0, (SELECT count(*) FROM watch_items WHERE watch = ?1) - ?3))",
    )?
    .execute(params![watch, run, MAX_KEYS])
    .map(drop)
}

/// Reconciles a complete scan against the watch's memory of its keys.
fn scan(
    tx: &Connection,
    claim: &Claim,
    baseline_done: bool,
    found: &[Found],
) -> rusqlite::Result<(Applied, Counts)> {
    let spec = &claim.spec.proposal;
    let keys: Vec<String> = found.iter().map(|f| item_key(&f.key)).collect();
    debug_assert_eq!(
        keys.iter().collect::<HashSet<_>>().len(),
        keys.len(),
        "a validated scan holds each key once"
    );
    let ignored: HashSet<String> = spec.ignore.iter().map(item_key).collect();
    let watched: Vec<usize> = (0..found.len())
        .filter(|&i| !ignored.contains(&keys[i]))
        .collect();
    let mut previous = HashMap::new();
    for &i in &watched {
        if let Some(m) = read_item(tx, &claim.watch, &keys[i])? {
            previous.insert(keys[i].clone(), m);
        }
    }
    let observations: Vec<Observation<'_>> = keys
        .iter()
        .zip(found)
        .map(|(key, f)| Observation {
            key,
            verdict: f.verdict,
            content: f.content,
        })
        .collect();
    let rule = Rule::from(spec);
    let reconciled = rule::reconcile(rule, baseline_done, &ignored, &previous, &observations);
    let adds = watched.len() > previous.len();
    let items = reconciled
        .hits
        .iter()
        .map(|&i| {
            let f = &found[i];
            FindingItem {
                key: f.key.clone(),
                summary: f.summary.clone(),
                reason: f.reason.clone(),
                link: f.link.clone(),
            }
        })
        .collect();
    let count = |want: Option<bool>| {
        (watched.iter())
            .filter(|&&i| found[i].verdict == want)
            .count() as u32
    };
    let counts = Counts {
        records: watched.len() as u32,
        yes: count(Some(true)),
        no: count(Some(false)),
        unknown: count(None),
        baseline: !baseline_done && rule.silent_init(),
    };
    let applied = Applied {
        writes: reconciled
            .writes
            .into_iter()
            .map(|(i, m)| (keys[i].clone(), m))
            .collect(),
        seen: watched.iter().map(|&i| keys[i].clone()).collect(),
        adds,
        items,
        matched: reconciled.ended,
    };
    Ok((applied, counts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const S: &str = "01JEB6Q8Z3M4N5P6Q7R8S9T001";
    const MIN: i64 = 60_000;
    const T0: i64 = 1_000_000;

    fn open() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db = reopen(&dir);
        db.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, created_at) \
             VALUES (?1, 'default', '/w', 0)",
            [S],
        )
        .unwrap();
        (dir, db)
    }

    fn reopen(dir: &tempfile::TempDir) -> Connection {
        crate::db::open(&dir.path().join(crate::db::DB_FILE)).unwrap()
    }

    fn spec(trigger: &str, lifetime: &str, extra: serde_json::Value) -> String {
        let mut proposal = json!({
            "title": "Crash reports",
            "brief": "Only crashes on startup.",
            "matches": "new crash reports",
            "trigger": { trigger: {} },
            "lifetime": { lifetime: {} },
            "every_ms": MIN,
            "sources": [],
        });
        proposal
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({ "profile": "default", "proposal": proposal }).to_string()
    }

    fn start(db: &Connection, id: &str, spec: &str, now: i64) {
        add(db, id, S, &parse_spec(spec).unwrap(), now).unwrap();
    }

    fn claim(db: &mut Connection, now: i64, busy: &[String]) -> rusqlite::Result<Claimed> {
        super::claim(db, now, busy, &|_, _| {})
    }

    fn recover(db: &mut Connection, now: i64) -> rusqlite::Result<usize> {
        super::recover(db, now, &|_, _| {})
    }

    fn fail() -> Outcome {
        Outcome::Failed {
            stage: WatchStage::Lookup {},
            reason: "exit 1".into(),
        }
    }

    fn offline() -> Outcome {
        Outcome::Unreachable {
            stage: WatchStage::Lookup {},
            reason: "couldn't connect".into(),
        }
    }

    /// Checks watch `w` with `outcome` when it next falls due; when that
    /// was.
    fn next_check(db: &mut Connection, outcome: Outcome) -> i64 {
        let at = state(db, "w").2.expect("an active watch");
        let c = take(db, at);
        committed(finish(db, &c, outcome, at).unwrap());
        at
    }

    fn pause_reason(db: &Connection, id: &str) -> Option<WatchPause> {
        let (state, reason, _) = state(db, id);
        (state == "paused").then(|| serde_json::from_str(&reason.unwrap()).unwrap())
    }

    fn found(id: &str, verdict: Option<bool>) -> Found {
        Found {
            content: 0,
            key: WatchKey {
                source: "issues".into(),
                id: id.into(),
            },
            verdict,
            summary: format!("issue {id}"),
            reason: "a panic".into(),
            link: Some(format!("https://example.com/{id}")),
        }
    }

    fn scan(items: &[(&str, Option<bool>)]) -> Outcome {
        Outcome::Scan(items.iter().map(|&(id, v)| found(id, v)).collect())
    }

    fn take(db: &mut Connection, now: i64) -> Claim {
        claim(db, now, &[]).unwrap().claim.expect("a due watch")
    }

    fn state(db: &Connection, id: &str) -> (String, Option<String>, Option<i64>) {
        db.query_row(
            "SELECT state, reason, next_ms FROM watches WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    fn count(db: &Connection, sql: &str) -> i64 {
        db.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn results(db: &Connection, id: &str) -> Vec<WatchRunOutcome> {
        db.prepare("SELECT result FROM watch_runs WHERE watch = ?1 ORDER BY id")
            .unwrap()
            .query_map([id], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|t| serde_json::from_str(&t.unwrap()).unwrap())
            .collect()
    }

    fn cards(db: &Connection, id: &str) -> Vec<Card> {
        db.prepare("SELECT body FROM watch_findings WHERE watch = ?1 ORDER BY id")
            .unwrap()
            .query_map([id], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|t| serde_json::from_str(&t.unwrap()).unwrap())
            .collect()
    }

    fn committed(f: Finished) -> Option<i64> {
        match f {
            Finished::Committed { session, batch_id } => {
                assert_eq!(session, S);
                batch_id
            }
            Finished::Stale => panic!("stale"),
        }
    }

    const YES: Option<bool> = Some(true);
    const NO: Option<bool> = Some(false);

    #[test]
    fn a_claim_takes_a_due_watch_once() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        assert_eq!(next_due(&db, &[]).unwrap(), Some(T0));
        let c = take(&mut db, T0);
        assert_eq!((c.watch.as_str(), c.session.as_str()), ("w", S));
        assert_eq!(c.generation, 1);
        assert!(claim(&mut db, T0 + 10 * MIN, &[]).unwrap().claim.is_none());
        assert_eq!(next_due(&db, &[]).unwrap(), None);
        // Only a complete check counts toward `max_runs`, once it finishes.
        assert_eq!(count(&db, "SELECT attempts FROM watches"), 0);
        // The open run keeps a second claim out even at the database.
        assert!(
            db.execute(
                "INSERT INTO watch_runs (watch, generation, started_ms) VALUES ('w', 1, 0)",
                []
            )
            .is_err()
        );
    }

    #[test]
    fn a_finish_commits_the_baseline_then_one_batch_per_run() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        let c = take(&mut db, T0);
        assert_eq!(
            committed(finish(&mut db, &c, scan(&[("a", YES), ("b", NO)]), T0 + 5).unwrap()),
            None
        );
        assert_eq!(state(&db, "w"), ("active".into(), None, Some(T0 + MIN)));
        assert!(matches!(
            results(&db, "w")[0],
            WatchRunOutcome::Ok {
                records: 2,
                baseline: true,
                ..
            }
        ));

        let c = take(&mut db, T0 + MIN);
        let batch = committed(
            finish(
                &mut db,
                &c,
                scan(&[("c", YES), ("a", YES), ("d", YES), ("e", NO)]),
                T0 + MIN + 5,
            )
            .unwrap(),
        )
        .expect("a batch");
        let card = &cards(&db, "w")[0];
        assert_eq!(card.title, "Crash reports");
        let ids: Vec<_> = card.items.iter().map(|i| i.key.id.as_str()).collect();
        assert_eq!(ids, ["c", "d"]);
        assert_eq!(card.items[0].link.as_deref(), Some("https://example.com/c"));
        assert!(!card.ended);
        assert_eq!(
            results(&db, "w")[1],
            WatchRunOutcome::Ok {
                records: 4,
                yes: 3,
                no: 1,
                unknown: 0,
                alerts: 2,
                finding: Some(FindingId(batch)),
                baseline: false,
            }
        );
        assert_eq!(count(&db, "SELECT last_ok_ms FROM watches"), T0 + MIN + 5);

        // Unchanged, silent.
        let c = take(&mut db, T0 + 2 * MIN);
        assert_eq!(
            committed(finish(&mut db, &c, scan(&[("c", YES), ("d", YES)]), T0 + 2 * MIN).unwrap()),
            None
        );
        assert_eq!(cards(&db, "w").len(), 1);
    }

    #[test]
    fn changed_keeps_each_item_s_content_and_marks_its_cards() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("Changed", "Ongoing", json!({})), T0);
        let mut at = T0;
        let mut check = |db: &mut Connection, items: &[(&str, i64)]| {
            let c = take(db, at);
            let found = items
                .iter()
                .map(|&(id, content)| Found {
                    content,
                    ..found(id, YES)
                })
                .collect();
            at += MIN;
            committed(finish(db, &c, Outcome::Scan(found), at - MIN + 5).unwrap())
        };
        assert_eq!(
            check(&mut db, &[("a", 1)]),
            None,
            "the first scan is silent"
        );
        assert_eq!(
            count(
                &db,
                "SELECT content FROM watch_items WHERE item_key = '[\"issues\",\"a\"]'"
            ),
            1
        );
        assert_eq!(check(&mut db, &[("a", 1), ("b", 7)]), None);
        assert!(check(&mut db, &[("a", 2), ("b", 7)]).is_some());
        assert_eq!(check(&mut db, &[("a", 2), ("b", 7)]), None);
        let cards = cards(&db, "w");
        assert_eq!(cards.len(), 1);
        assert!(cards[0].changed);
        let ids: Vec<_> = cards[0].items.iter().map(|i| i.key.id.as_str()).collect();
        assert_eq!(ids, ["a"]);
    }

    #[test]
    fn a_late_worker_after_pause_and_resume_is_ignored() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("FirstQualifying", "Ongoing", json!({})), T0);
        let late = take(&mut db, T0);
        assert!(pause(&db, "w", &WatchPause::User {}, T0 + 1).unwrap());
        assert_eq!(results(&db, "w"), [WatchRunOutcome::Cancelled {}]);
        assert!(claim(&mut db, T0 + 10 * MIN, &[]).unwrap().claim.is_none());
        assert!(resume(&db, "w", T0 + 2).unwrap());
        assert_eq!(
            finish(&mut db, &late, scan(&[("a", YES)]), T0 + 3).unwrap(),
            Finished::Stale
        );
        assert_eq!(count(&db, "SELECT count(*) FROM watch_items"), 0);
        assert!(cards(&db, "w").is_empty());
        // Resumed, it checks at once and its new claim commits.
        let c = take(&mut db, T0 + 2);
        assert_eq!(c.generation, late.generation + 2);
        assert!(committed(finish(&mut db, &c, scan(&[("a", YES)]), T0 + 4).unwrap()).is_some());
        assert_eq!(count(&db, "SELECT attempts FROM watches"), 1);
    }

    #[test]
    fn a_stop_during_lookup_cancels_the_check_and_forgets_the_items() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        let c = take(&mut db, T0);
        finish(&mut db, &c, scan(&[("a", YES)]), T0).unwrap();
        let c = take(&mut db, T0 + MIN);
        assert!(end(&db, "w", &WatchEnd::Stopped {}, T0 + MIN + 1).unwrap());
        assert!(!end(&db, "w", &WatchEnd::Stopped {}, T0 + MIN + 2).unwrap());
        assert_eq!(
            finish(&mut db, &c, scan(&[("b", YES)]), T0 + MIN + 3).unwrap(),
            Finished::Stale
        );
        let (st, reason, next) = state(&db, "w");
        assert_eq!((st.as_str(), next), ("ended", None));
        assert_eq!(
            serde_json::from_str::<WatchEnd>(&reason.unwrap()).unwrap(),
            WatchEnd::Stopped {}
        );
        assert_eq!(results(&db, "w")[1], WatchRunOutcome::Cancelled {});
        assert_eq!(count(&db, "SELECT count(*) FROM watch_items"), 0);
        assert!(claim(&mut db, T0 + 10 * MIN, &[]).unwrap().claim.is_none());
        assert!(!resume(&db, "w", T0 + 10 * MIN).unwrap());
    }

    #[test]
    fn a_crash_before_commit_interrupts_the_run_and_one_after_keeps_it() {
        let (dir, mut db) = open();
        start(&db, "w", &spec("FirstQualifying", "Ongoing", json!({})), T0);
        let lost = take(&mut db, T0);
        // chasmd dies with the claim open.
        drop(db);
        let mut db = reopen(&dir);
        assert_eq!(recover(&mut db, T0 + 5).unwrap(), 1);
        assert_eq!(results(&db, "w"), [WatchRunOutcome::Interrupted {}]);
        assert_eq!(
            finish(&mut db, &lost, scan(&[("a", YES)]), T0 + 6).unwrap(),
            Finished::Stale
        );
        // The missed slot runs once; the lost check used up no run.
        let c = take(&mut db, T0 + 5);
        assert_eq!(count(&db, "SELECT attempts FROM watches"), 0);
        let batch = committed(finish(&mut db, &c, scan(&[("a", YES)]), T0 + 6).unwrap());
        // chasmd dies right after the commit.
        drop(db);
        let mut db = reopen(&dir);
        assert_eq!(recover(&mut db, T0 + 7).unwrap(), 0);
        assert_eq!(
            finish(&mut db, &c, scan(&[("a", YES)]), T0 + 8).unwrap(),
            Finished::Stale
        );
        assert_eq!(cards(&db, "w").len(), 1);
        assert_eq!(
            results(&db, "w")[1],
            WatchRunOutcome::Ok {
                records: 1,
                yes: 1,
                no: 0,
                unknown: 0,
                alerts: 1,
                finding: batch.map(FindingId),
                baseline: false
            }
        );
    }

    #[test]
    fn a_once_watch_ends_with_its_first_batch() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("FirstQualifying", "Once", json!({})), T0);
        let c = take(&mut db, T0);
        assert_eq!(
            committed(finish(&mut db, &c, scan(&[("a", NO)]), T0).unwrap()),
            None
        );
        let c = take(&mut db, T0 + MIN);
        let batch =
            committed(finish(&mut db, &c, scan(&[("a", YES), ("b", YES)]), T0 + MIN).unwrap())
                .unwrap();
        let (st, reason, next) = state(&db, "w");
        assert_eq!((st.as_str(), next), ("ended", None));
        assert_eq!(
            serde_json::from_str::<WatchEnd>(&reason.unwrap()).unwrap(),
            WatchEnd::Matched {
                finding: FindingId(batch)
            }
        );
        let card = &cards(&db, "w")[0];
        assert!(card.ended && card.items.len() == 2);
        assert_eq!(count(&db, "SELECT count(*) FROM watch_items"), 0);
        // The run that ended it keeps its result.
        assert!(matches!(
            results(&db, "w")[1],
            WatchRunOutcome::Ok { alerts: 2, .. }
        ));
    }

    #[test]
    fn ignored_and_seeded_keys() {
        let (_dir, mut db) = open();
        let spec = spec(
            "New",
            "Ongoing",
            json!({
                "ignore": [{ "source": "issues", "id": "fixed" }],
                "seeds": [{ "key": { "source": "issues", "id": "discussed" } }],
            }),
        );
        start(&db, "w", &spec, T0);
        let c = take(&mut db, T0);
        finish(&mut db, &c, scan(&[]), T0).unwrap();
        let c = take(&mut db, T0 + MIN);
        committed(
            finish(
                &mut db,
                &c,
                scan(&[("fixed", YES), ("discussed", YES), ("fresh", YES)]),
                T0 + MIN,
            )
            .unwrap(),
        );
        let ids: Vec<_> = cards(&db, "w")[0]
            .items
            .iter()
            .map(|i| i.key.id.clone())
            .collect();
        assert_eq!(ids, ["fresh"]);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM watch_items WHERE item_key LIKE '%fixed%'"
            ),
            0
        );
    }

    #[test]
    fn a_failed_daily_check_retries_within_minutes_and_keeps_its_schedule() {
        const DAY: i64 = 24 * 60 * MIN;
        let (_dir, mut db) = open();
        start(
            &db,
            "w",
            &spec("New", "Ongoing", json!({ "every_ms": DAY })),
            T0,
        );
        let c = take(&mut db, T0);
        finish(&mut db, &c, scan(&[]), T0 + 5).unwrap();
        assert_eq!(state(&db, "w").2, Some(T0 + DAY));

        // Fails at its slot, retries a minute later, and recovers: the
        // following check is still on the daily anchor.
        let c = take(&mut db, T0 + DAY);
        finish(&mut db, &c, fail(), T0 + DAY + 5).unwrap();
        assert_eq!(state(&db, "w").2, Some(T0 + DAY + 5 + MIN));
        let c = take(&mut db, T0 + DAY + 5 + MIN);
        finish(&mut db, &c, scan(&[]), T0 + DAY + 10 + MIN).unwrap();
        assert_eq!(count(&db, "SELECT failures FROM watches"), 0);
        assert_eq!(state(&db, "w").2, Some(T0 + 2 * DAY));

        // Failing on: a minute, then five, then its slots, without a pause.
        let at = T0 + 2 * DAY;
        assert_eq!(next_check(&mut db, fail()), at);
        let timeout = Outcome::TimedOut(WatchStage::Model {});
        assert_eq!(next_check(&mut db, timeout), at + MIN);
        assert_eq!(next_check(&mut db, fail()), at + 6 * MIN);
        assert_eq!(state(&db, "w"), ("active".into(), None, Some(at + DAY)));
        // Only the two complete checks count as runs.
        assert_eq!(count(&db, "SELECT attempts FROM watches"), 2);
    }

    #[test]
    fn being_offline_never_pauses() {
        let (_dir, mut db) = open();
        // Neither a watch that hasn't worked yet, nor one that has.
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        for scanned in [false, true] {
            if scanned {
                next_check(&mut db, scan(&[("a", YES)]));
            }
            for _ in 0..100 {
                next_check(&mut db, offline());
                next_check(&mut db, Outcome::TimedOut(WatchStage::Lookup {}));
            }
            assert_eq!(state(&db, "w").0, "active");
        }
        assert_eq!(count(&db, "SELECT failures FROM watches"), 200);
        // Back online, it goes on where it was.
        next_check(&mut db, scan(&[("a", YES), ("b", YES)]));
        assert_eq!(count(&db, "SELECT failures FROM watches"), 0);
        let cards = cards(&db, "w");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].items[0].key.id, "b");
    }

    #[test]
    fn a_watch_that_never_worked_pauses_after_three_failures() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        next_check(&mut db, fail());
        // Being offline between them neither counts nor starts over.
        next_check(&mut db, offline());
        next_check(&mut db, fail());
        assert_eq!(pause_reason(&db, "w"), None);
        next_check(&mut db, fail());
        let why = WatchPause::Failures {
            count: 3,
            last: "exit 1".into(),
        };
        assert_eq!(pause_reason(&db, "w"), Some(why));

        // Resumed after having worked, it is on trial again.
        let at = T0 + 100 * MIN;
        assert!(resume(&db, "w", at).unwrap());
        assert_eq!(next_check(&mut db, scan(&[])), at);
        assert!(pause(&db, "w", &WatchPause::User {}, at + 1).unwrap());
        assert!(resume(&db, "w", at + 2).unwrap());
        for _ in 0..3 {
            assert_eq!(pause_reason(&db, "w"), None);
            next_check(&mut db, fail());
        }
        assert!(pause_reason(&db, "w").is_some());
    }

    #[test]
    fn a_watch_that_worked_pauses_once_it_has_failed_for_a_day() {
        let (_dir, mut db) = open();
        let every = json!({ "every_ms": 10 * MIN });
        start(&db, "w", &spec("New", "Ongoing", every), T0);
        next_check(&mut db, scan(&[]));
        let first = next_check(&mut db, fail());
        let last = loop {
            let at = next_check(&mut db, fail());
            if pause_reason(&db, "w").is_some() {
                break at;
            }
        };
        assert!((PATIENCE_MS..PATIENCE_MS + 10 * MIN).contains(&(last - first)));

        // One good check in between starts the day over.
        assert!(resume(&db, "w", last).unwrap());
        next_check(&mut db, scan(&[]));
        for _ in 0..100 {
            next_check(&mut db, fail());
        }
        next_check(&mut db, scan(&[]));
        for _ in 0..100 {
            next_check(&mut db, fail());
        }
        assert_eq!(pause_reason(&db, "w"), None);
    }

    #[test]
    fn a_pause_is_told_once_and_not_after_it_is_over() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        let told = std::cell::Cell::new(0);
        let block = |db: &mut Connection, now| {
            let c = take(db, now);
            let out = Outcome::Blocked("sign in".into());
            finish_with(db, &c, out, now, &|_, _| told.set(told.get() + 1)).unwrap();
        };
        block(&mut db, T0);
        assert_eq!(told.get(), 1);
        let card = &cards(&db, "w")[0];
        assert!(card.items.is_empty() && !card.ended);
        assert_eq!(card.paused, pause_reason(&db, "w"));
        assert!(claim(&mut db, T0 + MIN, &[]).unwrap().claim.is_none());

        // Resumed before any prompt carried it, there is nothing to tell.
        assert!(resume(&db, "w", T0 + MIN).unwrap());
        assert!(cards(&db, "w").is_empty());
        // One a prompt carried stays, as does what was found.
        block(&mut db, T0 + MIN);
        db.execute("UPDATE watch_findings SET carried_by = 'a'", [])
            .unwrap();
        assert!(resume(&db, "w", T0 + 2 * MIN).unwrap());
        assert_eq!(cards(&db, "w").len(), 1);

        // The user's own pause isn't told, nor is one of an ended watch.
        assert!(pause(&db, "w", &WatchPause::User {}, T0 + 3 * MIN).unwrap());
        assert_eq!(cards(&db, "w").len(), 1);
        assert!(resume(&db, "w", T0 + 4 * MIN).unwrap());
        block(&mut db, T0 + 4 * MIN);
        assert_eq!(cards(&db, "w").len(), 2);
        assert!(end(&db, "w", &WatchEnd::Stopped {}, T0 + 5 * MIN).unwrap());
        assert_eq!(cards(&db, "w").len(), 1);
    }

    #[test]
    fn a_blocked_source_or_a_halt_pauses_at_once() {
        let (_dir, mut db) = open();
        start(&db, "w1", &spec("New", "Ongoing", json!({})), T0);
        start(&db, "w2", &spec("New", "Ongoing", json!({})), T0);
        let c = take(&mut db, T0);
        finish(&mut db, &c, Outcome::Blocked("sign in".into()), T0).unwrap();
        let c = take(&mut db, T0);
        let why = WatchPause::ModelUnavailable {
            detail: "signed out".into(),
        };
        finish(
            &mut db,
            &c,
            Outcome::Halt {
                stage: WatchStage::Lookup {},
                reason: "signed out".into(),
                pause: why.clone(),
            },
            T0,
        )
        .unwrap();
        let reason = |id| serde_json::from_str::<WatchPause>(&state(&db, id).1.unwrap()).unwrap();
        assert_eq!(
            reason("w1"),
            WatchPause::Blocked {
                detail: "sign in".into()
            }
        );
        assert_eq!(reason("w2"), why);
        assert_eq!(
            results(&db, "w1"),
            [WatchRunOutcome::Blocked {
                reason: "sign in".into()
            }]
        );
    }

    #[test]
    fn only_complete_checks_use_up_runs() {
        let (_dir, mut db) = open();
        start(
            &db,
            "w",
            &spec("New", "Ongoing", json!({ "max_runs": 2 })),
            T0,
        );
        let runs = |db: &Connection| count(db, "SELECT attempts FROM watches");
        // Clean stops, failures and timeouts don't count.
        for n in 0..3 {
            let c = take(&mut db, T0 + n);
            assert_eq!(interrupt(&mut db, &[c.run], T0 + n).unwrap(), 1);
        }
        let c = take(&mut db, T0);
        finish(&mut db, &c, fail(), T0).unwrap();
        let c = take(&mut db, T0 + MIN);
        finish(
            &mut db,
            &c,
            Outcome::TimedOut(WatchStage::Model {}),
            T0 + MIN,
        )
        .unwrap();
        assert_eq!(runs(&db), 0);
        // An inconclusive scan is complete, and counts.
        let c = take(&mut db, T0 + 2 * MIN);
        finish(&mut db, &c, scan(&[("a", None)]), T0 + 2 * MIN).unwrap();
        assert_eq!(runs(&db), 1);
        assert_eq!(state(&db, "w").0, "active");
        let c = take(&mut db, T0 + 3 * MIN);
        finish(&mut db, &c, scan(&[]), T0 + 3 * MIN).unwrap();
        assert_eq!(runs(&db), 2);
        let (st, reason, _) = state(&db, "w");
        assert_eq!(st, "ended");
        assert_eq!(
            serde_json::from_str::<WatchEnd>(&reason.unwrap()).unwrap(),
            WatchEnd::MaxRuns {}
        );
    }

    #[test]
    fn past_the_key_cap_a_scan_forgets_the_least_recently_seen() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        let c = take(&mut db, T0);
        committed(finish(&mut db, &c, scan(&[("a", NO)]), T0).unwrap());
        // Older keys, none seen by a scan, fill the memory to its cap.
        db.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
             INSERT INTO watch_items (watch, item_key) \
             SELECT 'w', json_array('issues', 'k' || i) FROM n",
            [MAX_KEYS - 1],
        )
        .unwrap();
        let has = |db: &Connection, id: &str| {
            count(
                db,
                &format!(
                    "SELECT count(*) FROM watch_items WHERE item_key = '{}'",
                    item_key(&found(id, None).key)
                ),
            ) == 1
        };
        let c = take(&mut db, T0 + MIN);
        let batch = finish(
            &mut db,
            &c,
            scan(&[("a", NO), ("b", YES), ("c", YES)]),
            T0 + MIN,
        )
        .unwrap();
        assert!(committed(batch).is_some());
        assert_eq!(state(&db, "w").0, "active");
        assert_eq!(
            count(&db, "SELECT count(*) FROM watch_items"),
            i64::from(MAX_KEYS)
        );
        // `a` is older than the filler but was seen since.
        assert!(has(&db, "a") && has(&db, "b") && has(&db, "c"));
        assert!(!has(&db, "k1") && !has(&db, "k2") && has(&db, "k3"));

        // A forgotten key that returns is a new arrival again.
        let c = take(&mut db, T0 + 2 * MIN);
        let batch = finish(&mut db, &c, scan(&[("k1", YES)]), T0 + 2 * MIN).unwrap();
        assert!(committed(batch).is_some());
        let card = cards(&db, "w").pop().unwrap();
        let ids: Vec<&str> = card.items.iter().map(|i| &*i.key.id).collect();
        assert_eq!(ids, ["k1"]);
        assert_eq!(
            count(&db, "SELECT count(*) FROM watch_items"),
            i64::from(MAX_KEYS)
        );
        assert!(has(&db, "b") && !has(&db, "k3"));
    }

    #[test]
    fn an_unreadable_spec_pauses_instead_of_running() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        db.execute("UPDATE watches SET spec = '{}'", []).unwrap();
        let got = claim(&mut db, T0, &[]).unwrap();
        assert!(got.claim.is_none());
        assert_eq!(got.changed, [S]);
        assert!(matches!(
            pause_reason(&db, "w"),
            Some(WatchPause::Other { .. })
        ));
        // Its agent hears of it, by the title that can still be read.
        assert_eq!(cards(&db, "w")[0].paused, pause_reason(&db, "w"));
    }

    #[test]
    fn archive_ends_the_session_s_watches() {
        let (_dir, mut db) = open();
        start(&db, "w1", &spec("New", "Ongoing", json!({})), T0);
        start(&db, "w2", &spec("New", "Ongoing", json!({})), T0);
        let c = take(&mut db, T0);
        crate::disposition::archive(&db, S, chasm_model::ActionId(ulid::Ulid(1)), T0 + 1).unwrap();
        assert_eq!(
            finish(&mut db, &c, scan(&[]), T0 + 2).unwrap(),
            Finished::Stale
        );
        for id in ["w1", "w2"] {
            let (st, reason, _) = state(&db, id);
            assert_eq!(st, "ended");
            assert_eq!(
                serde_json::from_str::<WatchEnd>(&reason.unwrap()).unwrap(),
                WatchEnd::Archived {}
            );
        }
        // Archived, neither is checked.
        assert!(claim(&mut db, T0 + 10 * MIN, &[]).unwrap().claim.is_none());
    }

    #[test]
    fn a_restored_watch_goes_on_with_its_memory_from_its_next_slot() {
        let (_dir, mut db) = open();
        for id in ["w", "paused", "stopped", "expiring"] {
            let extra = match id {
                "expiring" => json!({ "expires_in_ms": 5 * MIN }),
                _ => json!({}),
            };
            start(&db, id, &spec("New", "Ongoing", extra), T0);
            let c = take(&mut db, T0);
            finish(&mut db, &c, scan(&[("a", YES)]), T0).unwrap();
        }
        let why = WatchPause::Other {
            detail: "why".into(),
        };
        pause(&db, "paused", &why, T0 + 1).unwrap();
        end(&db, "stopped", &WatchEnd::Stopped {}, T0 + 1).unwrap();
        // A check that runs as the session is archived commits nothing.
        let c = take(&mut db, T0 + MIN);
        assert_eq!(hold_session(&db, S, T0 + MIN + 1).unwrap(), 2);
        let late = finish(&mut db, &c, scan(&[("b", YES)]), T0 + MIN + 2).unwrap();
        assert_eq!(late, Finished::Stale);

        let now = T0 + 10 * MIN + 5;
        restore_session(&db, S, false, now).unwrap();
        assert_eq!(
            state(&db, "w"),
            ("active".into(), None, Some(T0 + 11 * MIN))
        );
        assert_eq!(pause_reason(&db, "paused"), Some(why));
        assert_eq!(state(&db, "paused").2, None);
        assert_eq!(
            state(&db, "stopped").1,
            Some(json_of(&WatchEnd::Stopped {}))
        );
        // Only the expired one is due, to end.
        assert!(claim(&mut db, now, &[]).unwrap().claim.is_none());
        assert_eq!(
            state(&db, "expiring").1,
            Some(json_of(&WatchEnd::Expired {}))
        );
        // It still knows the item it reported or saw.
        let c = take(&mut db, T0 + 11 * MIN);
        let found = finish(&mut db, &c, scan(&[("a", YES), ("n", YES)]), T0 + 11 * MIN).unwrap();
        committed(found).expect("the new item");
        let last = cards(&db, "w").pop().unwrap();
        assert_eq!(last.items.len(), 1);
        assert_eq!(last.items[0].key.id, "n");
    }

    #[test]
    fn watches_end_with_the_reason_when_their_folder_is_gone() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        let c = take(&mut db, T0);
        finish(&mut db, &c, scan(&[("a", YES)]), T0).unwrap();
        hold_session(&db, S, T0 + 1).unwrap();
        assert_eq!(count(&db, "SELECT count(*) FROM watch_items"), 1);
        restore_session(&db, S, true, T0 + 2).unwrap();
        assert_eq!(
            state(&db, "w"),
            (
                "ended".into(),
                Some(json_of(&WatchEnd::FolderGone {})),
                None
            )
        );
        assert_eq!(count(&db, "SELECT count(*) FROM watch_items"), 0);
    }

    fn json_of(end: &WatchEnd) -> String {
        serde_json::to_string(end).unwrap()
    }

    #[test]
    fn deleting_the_session_deletes_its_watch_data() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("FirstQualifying", "Ongoing", json!({})), T0);
        let c = take(&mut db, T0);
        finish(&mut db, &c, scan(&[("a", YES)]), T0).unwrap();
        take(&mut db, T0 + MIN);
        delete_session(&db, S).unwrap();
        for table in ["watches", "watch_items", "watch_runs", "watch_findings"] {
            assert_eq!(
                count(&db, &format!("SELECT count(*) FROM {table}")),
                0,
                "{table}"
            );
        }
    }

    #[test]
    fn cancelled_and_interrupted_runs_are_trimmed_too() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        for n in 0..25 {
            take(&mut db, T0 + n);
            assert!(pause(&db, "w", &WatchPause::User {}, T0 + n).unwrap());
            assert!(resume(&db, "w", T0 + n).unwrap());
        }
        take(&mut db, T0 + 30);
        recover(&mut db, T0 + 31).unwrap();
        assert_eq!(count(&db, "SELECT count(*) FROM watch_runs"), KEEP_RUNS);
        assert_eq!(
            results(&db, "w").last(),
            Some(&WatchRunOutcome::Interrupted {})
        );
    }

    #[test]
    fn a_check_that_keeps_taking_chasmd_down_pauses() {
        let (dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        for n in 0..3 {
            take(&mut db, T0 + n);
            drop(db);
            db = reopen(&dir);
            assert_eq!(recover(&mut db, T0 + n).unwrap(), 1);
        }
        let (st, reason, _) = state(&db, "w");
        assert_eq!(st, "paused");
        assert!(matches!(
            serde_json::from_str::<WatchPause>(&reason.unwrap()).unwrap(),
            WatchPause::Failures { count: 3, .. }
        ));
    }

    #[test]
    fn complete_seeds_stand_for_the_first_scan() {
        let (_dir, mut db) = open();
        let seeds = json!({
            "seeds": [{ "key": { "source": "issues", "id": "a" } }],
            "seeds_complete": true,
        });
        start(&db, "w", &spec("New", "Ongoing", seeds), T0);
        let c = take(&mut db, T0);
        finish(&mut db, &c, scan(&[("a", YES), ("b", YES)]), T0).unwrap();
        let ids: Vec<_> = cards(&db, "w")[0]
            .items
            .iter()
            .map(|i| i.key.id.clone())
            .collect();
        assert_eq!(ids, ["b"]);
    }

    #[test]
    fn a_failed_finish_leaves_the_claim_for_abandon() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("FirstQualifying", "Ongoing", json!({})), T0);
        db.execute_batch(
            "CREATE TEMP TRIGGER reject_finding BEFORE INSERT ON watch_findings \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
        let c = take(&mut db, T0);
        let err = finish(&mut db, &c, scan(&[("a", YES)]), T0).unwrap_err();
        assert_eq!(count(&db, "SELECT count(*) FROM watch_items"), 0);
        assert_eq!(count(&db, "SELECT baseline_done FROM watches"), 0);
        assert_eq!(next_due(&db, &[]).unwrap(), None, "the claim is still open");
        committed(abandon(&mut db, &c, err.to_string(), T0 + 5).unwrap());
        assert_eq!(
            results(&db, "w"),
            [WatchRunOutcome::Failed {
                stage: WatchStage::Commit {},
                reason: err.to_string(),
            }]
        );
        assert_eq!(count(&db, "SELECT failures FROM watches"), 1);
        assert_eq!(state(&db, "w"), ("active".into(), None, Some(T0 + MIN)));
        assert_eq!(
            abandon(&mut db, &c, "again".into(), T0 + 6).unwrap(),
            Finished::Stale
        );
        assert_eq!(next_due(&db, &[]).unwrap(), Some(T0 + MIN));
        // It runs again without a restart.
        db.execute_batch("DROP TRIGGER reject_finding").unwrap();
        let c = take(&mut db, T0 + 2 * MIN);
        committed(finish(&mut db, &c, scan(&[]), T0 + 2 * MIN).unwrap());
        assert_eq!(count(&db, "SELECT failures FROM watches"), 0);
    }

    #[test]
    fn failures_and_inconclusive_scans_count_apart() {
        let (_dir, mut db) = open();
        start(&db, "w", &spec("New", "Ongoing", json!({})), T0);
        // Inconclusive, failed, inconclusive: neither streak reaches three.
        let c = take(&mut db, T0);
        finish(&mut db, &c, scan(&[("a", None)]), T0).unwrap();
        // An inconclusive scan doesn't back off.
        assert_eq!(state(&db, "w").2, Some(T0 + MIN));
        let c = take(&mut db, T0 + MIN);
        finish(&mut db, &c, fail(), T0 + MIN).unwrap();
        let counters = |db: &Connection| {
            db.query_row("SELECT failures, inconclusive FROM watches", [], |r| {
                Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?))
            })
            .unwrap()
        };
        assert_eq!(counters(&db), (1, 1));
        let c = take(&mut db, T0 + 3 * MIN);
        finish(&mut db, &c, scan(&[("a", None)]), T0 + 3 * MIN).unwrap();
        assert_eq!(counters(&db), (0, 2));
        assert_eq!(state(&db, "w").0, "active");
        let c = take(&mut db, T0 + 4 * MIN);
        finish(&mut db, &c, scan(&[("a", None)]), T0 + 4 * MIN).unwrap();
        assert_eq!(
            serde_json::from_str::<WatchPause>(&state(&db, "w").1.unwrap()).unwrap(),
            WatchPause::Inconclusive { count: 3 }
        );
        assert!(resume(&db, "w", T0 + 5 * MIN).unwrap());
        assert_eq!(counters(&db), (0, 0));
    }
}
