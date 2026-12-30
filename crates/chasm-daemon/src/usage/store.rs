//! `usage.sqlite`: what the harnesses' own logs say model calls used, and
//! how full the weekly limits were.
//!
//! It is a file of its own rather than part of `history.sqlite`, which is
//! built again from the logs that are there: harnesses delete their logs
//! after some weeks, and what was used then still counts. Nothing is ever
//! dropped from it.
//!
//! - `sessions`: the sessions logs tell of, with the title, directory and
//!   profile the history last gave them. `parent` is the harness's ID of the
//!   session that started one as a subagent.
//! - `files`: how far each log is read ([`Cursor`]), and what its lines so
//!   far say of the next ([`State`]).
//! - `calls`: each model call, once for each session whose logs have it: a
//!   fork's repeat its source's. A call stays when its log goes or shrinks.
//! - `totals`, `untotalled` and `sizes`: the calls added up
//!   ([`super::totals`]).
//! - `limits`: when each percent of a profile's weekly limit was first
//!   reported, by the week's end.
//! - `runs`: when chasm's runs started.
//! - `facts`: what else is to be remembered, by name.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use chasm_history::cursor::Cursor;
use chasm_history::usage::{Call, State};
use chasm_model::Harness;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

pub(crate) const FILE: &str = "usage.sqlite";

/// Each takes the schema one version further.
const MIGRATIONS: &[&str] = &["
CREATE TABLE sessions (
  id         INTEGER PRIMARY KEY,
  harness    TEXT NOT NULL,
  native_id  TEXT NOT NULL,
  parent     TEXT,
  cwd        TEXT NOT NULL DEFAULT '',
  title      TEXT NOT NULL DEFAULT '',
  profile_id TEXT,
  -- When the first of its logs was made: a copy's is later than its source's.
  born_ms    INTEGER NOT NULL,
  -- The calls it has a copy of were made from the one to the other.
  first_ms   INTEGER NOT NULL DEFAULT 9223372036854775807,
  last_ms    INTEGER NOT NULL DEFAULT 0,
  -- The user deleted it: it has no title again.
  deleted    INTEGER NOT NULL DEFAULT 0,
  -- The history has it, so it can be opened.
  listed     INTEGER NOT NULL DEFAULT 1,
  -- When chasm ran it, as `totals` takes it.
  ran        TEXT NOT NULL DEFAULT '{}',
  UNIQUE (harness, native_id)
);
CREATE TABLE files (
  path   TEXT PRIMARY KEY,
  cursor TEXT NOT NULL,
  state  TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE calls (
  key            INTEGER NOT NULL,
  session        INTEGER NOT NULL,
  at_ms          INTEGER NOT NULL,
  model          TEXT NOT NULL,
  input          INTEGER NOT NULL,
  cache_read     INTEGER NOT NULL,
  cache_write    INTEGER NOT NULL,
  -- What of cache_write was written to be kept for an hour.
  cache_write_1h INTEGER NOT NULL,
  output         INTEGER NOT NULL,
  -- Whether it was served faster; NULL if at a speed of unknown price.
  fast           INTEGER,
  cost_usd       REAL,
  PRIMARY KEY (key, session)
) WITHOUT ROWID;
CREATE INDEX calls_at ON calls (at_ms);
CREATE TABLE totals (
  at_ms          INTEGER NOT NULL,
  session        INTEGER NOT NULL,
  -- The chasm session whose run made the calls, or ''.
  owner          TEXT NOT NULL,
  model          TEXT NOT NULL,
  -- As in calls, with 2 for NULL.
  fast           INTEGER NOT NULL,
  -- The highest of `sizes` that each call's input was over, or 0.
  over           INTEGER NOT NULL,
  -- The agent said what they cost.
  stated         INTEGER NOT NULL,
  -- 1 if each read from the cache, and 2 more if each wrote to it.
  cached         INTEGER NOT NULL,
  -- When the first and the last of them were made.
  first_ms       INTEGER NOT NULL,
  last_ms        INTEGER NOT NULL,
  calls          INTEGER NOT NULL,
  input          INTEGER NOT NULL,
  cache_read     INTEGER NOT NULL,
  cache_write    INTEGER NOT NULL,
  cache_write_1h INTEGER NOT NULL,
  output         INTEGER NOT NULL,
  cost_usd       REAL,
  PRIMARY KEY (at_ms, session, owner, model, fast, over, stated, cached)
) WITHOUT ROWID;
-- The days, counted from the epoch in UTC, whose calls `totals` doesn't have
-- as they are now.
CREATE TABLE untotalled (day INTEGER PRIMARY KEY);
CREATE TABLE sizes (size INTEGER PRIMARY KEY);
CREATE TABLE limits (
  profile_id TEXT NOT NULL,
  harness    TEXT NOT NULL,
  resets_ms  INTEGER NOT NULL,
  used_pct   INTEGER NOT NULL,
  at_ms      INTEGER NOT NULL,
  PRIMARY KEY (profile_id, harness, resets_ms, used_pct)
) WITHOUT ROWID;
CREATE TABLE runs (
  session_id  TEXT NOT NULL,
  run         INTEGER NOT NULL,
  started_ms  INTEGER NOT NULL,
  PRIMARY KEY (session_id, run)
) WITHOUT ROWID;
CREATE TABLE facts (
  name  TEXT PRIMARY KEY,
  value INTEGER NOT NULL
) WITHOUT ROWID;
"];

pub(crate) const DAY_MS: i64 = 86_400_000;

const BULK_CACHE_KB: i64 = 65_536;
const DEFAULT_CACHE_KB: i64 = 2_000;
const DEFAULT_WAL_AUTOCHECKPOINT: i64 = 1_000;

pub(crate) type Result<T> = rusqlite::Result<T>;

/// Raises page cache and defers WAL checkpoints while a bulk scan runs,
/// restoring defaults and shrinking memory on drop.
pub(crate) struct BulkTune<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> BulkTune<'a> {
    pub(crate) fn enter(conn: &'a Connection, bulk: bool) -> Result<Self> {
        let mut guard = Self {
            conn,
            active: false,
        };
        if !bulk {
            return Ok(guard);
        }
        guard.active = true;
        conn.pragma_update(None, "cache_size", -BULK_CACHE_KB)?;
        conn.pragma_update(None, "wal_autocheckpoint", 0)?;
        Ok(guard)
    }
}

impl Drop for BulkTune<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let _ = self
            .conn
            .pragma_update(None, "wal_autocheckpoint", DEFAULT_WAL_AUTOCHECKPOINT);
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let _ = self
            .conn
            .pragma_update(None, "cache_size", -DEFAULT_CACHE_KB);
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }
}

/// Opens the store at `path`, brought up to this build's schema.
pub(crate) fn open(path: &Path) -> std::result::Result<Connection, String> {
    let text = |e: rusqlite::Error| e.to_string();
    let mut db = Connection::open(path).map_err(text)?;
    // Several threads write: each waits for the others from the start.
    db.set_transaction_behavior(TransactionBehavior::Immediate);
    db.busy_timeout(Duration::from_secs(5)).map_err(text)?;
    let version: usize = db
        .pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
        .map_err(text)? as usize;
    if version > MIGRATIONS.len() {
        return Err(format!("a newer chasm wrote it (version {version})"));
    }
    db.pragma_update(None, "journal_mode", "WAL")
        .map_err(text)?;
    db.pragma_update(None, "synchronous", "NORMAL")
        .map_err(text)?;
    let tx = db.transaction().map_err(text)?;
    for migration in &MIGRATIONS[version..] {
        tx.execute_batch(migration).map_err(text)?;
    }
    tx.pragma_update(None, "user_version", MIGRATIONS.len() as u32)
        .map_err(text)?;
    tx.commit().map_err(text)?;
    Ok(db)
}

/// Every log read, with how far.
pub(crate) fn files(db: &Connection) -> Result<HashMap<String, (Cursor, State)>> {
    let mut stmt = db.prepare("SELECT path, cursor, state FROM files")?;
    let mut rows = stmt.query([])?;
    let mut out = HashMap::new();
    while let Some(r) = rows.next()? {
        let (cursor, state): (String, String) = (r.get(1)?, r.get(2)?);
        // One that doesn't read has its log read again.
        if let (Ok(cursor), Ok(state)) =
            (serde_json::from_str(&cursor), serde_json::from_str(&state))
        {
            out.insert(r.get(0)?, (cursor, state));
        }
    }
    Ok(out)
}

pub(crate) fn save_file(
    tx: &Transaction,
    path: &str,
    cursor: &Cursor,
    state: &State,
) -> Result<()> {
    let cursor = serde_json::to_string(cursor).expect("a cursor serializes");
    let state = serde_json::to_string(state).expect("a state serializes");
    tx.prepare_cached("INSERT OR REPLACE INTO files (path, cursor, state) VALUES (?1, ?2, ?3)")?
        .execute(params![path, cursor, state])
        .map(drop)
}

/// What a log says of the session it is of.
#[derive(Clone, Copy)]
pub(crate) struct Of<'a> {
    pub harness: Harness,
    pub native_id: &'a str,
    pub parent: Option<&'a str>,
    pub cwd: Option<&'a str>,
    /// When the log was made.
    pub born_ms: i64,
}

/// Accumulates per-batch `untotalled` days and `sessions` time bounds so
/// inserting calls runs 2 SQL statements per call and flushes `untotalled`
/// and `sessions` updates once per transaction.
#[derive(Default)]
pub(crate) struct Batch {
    untotalled: HashSet<i64>,
    bounds: HashMap<i64, (i64, i64)>,
}

impl Batch {
    fn bound(&mut self, session: i64, at_ms: i64) {
        self.bounds
            .entry(session)
            .and_modify(|(first, last)| {
                *first = (*first).min(at_ms);
                *last = (*last).max(at_ms);
            })
            .or_insert((at_ms, at_ms));
    }

    fn untotal_day(&mut self, at_ms: i64) {
        self.untotalled.insert(at_ms.div_euclid(DAY_MS));
    }

    fn untotal_span(&mut self, from_ms: i64, to_ms: i64) {
        if from_ms <= to_ms {
            for day in from_ms.div_euclid(DAY_MS)..=to_ms.div_euclid(DAY_MS) {
                self.untotalled.insert(day);
            }
        }
    }

    /// The row of the session `of` tells of, made if there is none.
    pub(crate) fn session(&mut self, tx: &Transaction, of: &Of) -> Result<i64> {
        let stood: Option<(i64, i64, i64, i64)> = tx
            .prepare_cached(
                "SELECT id, born_ms, first_ms, last_ms FROM sessions \
                 WHERE harness = ?1 AND native_id = ?2",
            )?
            .query_row([of.harness.as_str(), of.native_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        // Which copy of a call is the original goes by when their logs were made.
        if let Some((id, born, mut first, mut last)) = stood
            && of.born_ms < born
        {
            if let Some(&(b_first, b_last)) = self.bounds.get(&id) {
                first = first.min(b_first);
                last = last.max(b_last);
            }
            self.untotal_span(first, last);
        }
        tx.prepare_cached(
            "INSERT INTO sessions (harness, native_id, parent, cwd, born_ms) \
             VALUES (?1, ?2, ?3, coalesce(?4, ''), ?5) \
             ON CONFLICT (harness, native_id) DO UPDATE SET \
               parent = coalesce(parent, excluded.parent), \
               cwd = CASE cwd WHEN '' THEN excluded.cwd ELSE cwd END, \
               born_ms = min(born_ms, excluded.born_ms) \
             RETURNING id",
        )?
        .query_row(
            params![
                of.harness.as_str(),
                of.native_id,
                of.parent,
                of.cwd,
                of.born_ms
            ],
            |r| r.get(0),
        )
    }

    /// Keeps `call` of `session`. A log may tell of one several times, each with
    /// its tokens so far.
    pub(crate) fn add(&mut self, tx: &Transaction, session: i64, call: &Call) -> Result<()> {
        let t = &call.tokens;
        // All copies of `call.key` across sessions are contiguous in the
        // PRIMARY KEY (key, session) B-tree.
        let mut existing: Vec<(i64, i64)> = Vec::new();
        {
            let mut stmt = tx.prepare_cached("SELECT session, at_ms FROM calls WHERE key = ?1")?;
            let mut rows = stmt.query([call.key])?;
            while let Some(r) = rows.next()? {
                existing.push((r.get(0)?, r.get(1)?));
            }
        }
        if existing.is_empty() {
            tx.prepare_cached(
                "INSERT INTO calls (key, session, at_ms, model, input, cache_read, cache_write, \
                 cache_write_1h, output, fast, cost_usd) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                call.key,
                session,
                call.at_ms,
                call.model,
                t.input as i64,
                t.cache_read as i64,
                t.cache_write as i64,
                t.cache_write_1h as i64,
                t.output as i64,
                call.fast,
                call.cost_usd,
            ])?;
            self.untotal_day(call.at_ms);
            self.bound(session, call.at_ms);
            return Ok(());
        }
        let stood = existing
            .iter()
            .find_map(|&(s, at)| (s == session).then_some(at));
        let changed = tx
            .prepare_cached(
                "INSERT INTO calls (key, session, at_ms, model, input, cache_read, cache_write, \
                 cache_write_1h, output, fast, cost_usd) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
                 ON CONFLICT (key, session) DO UPDATE SET \
                   at_ms = min(at_ms, excluded.at_ms), \
                   input = max(input, excluded.input), \
                   cache_read = max(cache_read, excluded.cache_read), \
                   cache_write = max(cache_write, excluded.cache_write), \
                   cache_write_1h = max(cache_write_1h, excluded.cache_write_1h), \
                   output = max(output, excluded.output), \
                   cost_usd = coalesce(excluded.cost_usd, cost_usd) \
                 WHERE excluded.at_ms < at_ms OR excluded.input > input \
                   OR excluded.cache_read > cache_read OR excluded.cache_write > cache_write \
                   OR excluded.cache_write_1h > cache_write_1h OR excluded.output > output \
                   OR (excluded.cost_usd IS NOT NULL AND excluded.cost_usd IS NOT cost_usd)",
            )?
            .execute(params![
                call.key,
                session,
                call.at_ms,
                call.model,
                t.input as i64,
                t.cache_read as i64,
                t.cache_write as i64,
                t.cache_write_1h as i64,
                t.output as i64,
                call.fast,
                call.cost_usd,
            ])?;
        if changed == 0 {
            return Ok(());
        }
        // It counts on the day of its first copy, which may be another now.
        if let Some(at) = stood {
            self.untotal_day(at);
        }
        let new_at = stood.map_or(call.at_ms, |at| at.min(call.at_ms));
        let (mut first, mut last) = (new_at, new_at);
        for &(s, at) in &existing {
            if s != session {
                first = first.min(at);
                last = last.max(at);
            }
        }
        self.untotal_day(first);
        if first != last {
            self.untotal_day(new_at);
            for &(s, at) in &existing {
                if s != session {
                    self.untotal_day(at);
                }
            }
        }
        self.bound(session, first);
        for &(s, _) in &existing {
            if s != session {
                self.bound(s, first);
            }
        }
        Ok(())
    }

    /// Writes accumulated `untotalled` days and `sessions` bounds to `tx` and
    /// clears the batch.
    pub(crate) fn flush(&mut self, tx: &Transaction) -> Result<()> {
        if !self.untotalled.is_empty() {
            let mut add =
                tx.prepare_cached("INSERT OR IGNORE INTO untotalled (day) VALUES (?1)")?;
            for day in self.untotalled.drain() {
                add.execute([day])?;
            }
        }
        if !self.bounds.is_empty() {
            let mut update = tx.prepare_cached(
                "UPDATE sessions SET first_ms = min(first_ms, ?2), last_ms = max(last_ms, ?3) \
                 WHERE id = ?1 AND (first_ms > ?2 OR last_ms < ?3)",
            )?;
            for (session, (first, last)) in self.bounds.drain() {
                update.execute([session, first, last])?;
            }
        }
        Ok(())
    }
}

/// The row of the session `of` tells of, made if there is none.
#[cfg(test)]
pub(crate) fn session(tx: &Transaction, of: &Of) -> Result<i64> {
    let mut batch = Batch::default();
    let id = batch.session(tx, of)?;
    batch.flush(tx)?;
    Ok(id)
}

/// Has the days from `from_ms` to `to_ms` totalled again.
pub(crate) fn untotal(db: &Connection, from_ms: i64, to_ms: i64) -> Result<()> {
    let mut add = db.prepare_cached("INSERT OR IGNORE INTO untotalled (day) VALUES (?1)")?;
    for day in from_ms.div_euclid(DAY_MS)..=to_ms.div_euclid(DAY_MS) {
        add.execute([day])?;
    }
    Ok(())
}

/// Notes the session that started each of `harness`'s subagents, by the
/// subagent's ID.
pub(crate) fn parents(
    db: &mut Connection,
    harness: Harness,
    parents: &HashMap<String, String>,
) -> Result<()> {
    if parents.is_empty() {
        return Ok(());
    }
    let tx = db.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE sessions SET parent = ?3 \
             WHERE harness = ?1 AND native_id = ?2 AND parent IS NOT ?3",
        )?;
        for (child, parent) in parents {
            stmt.execute([harness.as_str(), child, parent])?;
        }
    }
    tx.commit()
}

/// Keeps `call` of `session`. A log may tell of one several times, each with
/// its tokens so far.
#[cfg(test)]
pub(crate) fn add(tx: &Transaction, session: i64, call: &Call) -> Result<()> {
    let mut batch = Batch::default();
    batch.add(tx, session, call)?;
    batch.flush(tx)
}

/// Erases what `harness`'s session `native_id` was called, for good. Its
/// directory and what it used stay.
pub(crate) fn forget(db: &Connection, harness: Harness, native_id: &str) -> Result<()> {
    db.execute(
        "INSERT INTO sessions (harness, native_id, born_ms, deleted, listed) \
         VALUES (?1, ?2, ?3, 1, 0) \
         ON CONFLICT (harness, native_id) DO UPDATE SET title = '', deleted = 1, listed = 0",
        params![harness.as_str(), native_id, i64::MAX],
    )
    .map(drop)
}

/// Notes that `used_pct` of the week ending at `resets_ms` was reported used
/// at `at_ms`.
pub(crate) fn limit(
    db: &Connection,
    profile: &str,
    harness: Harness,
    resets_ms: i64,
    used_pct: u16,
    at_ms: i64,
) -> Result<()> {
    const MINUTE: i64 = 60_000;
    // Reports of one reset differ by a moment.
    let resets_ms = (resets_ms + MINUTE / 2).div_euclid(MINUTE) * MINUTE;
    db.prepare_cached(
        "INSERT INTO limits (profile_id, harness, resets_ms, used_pct, at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT DO UPDATE SET at_ms = min(at_ms, excluded.at_ms) \
         WHERE excluded.at_ms < at_ms",
    )?
    .execute(params![
        profile,
        harness.as_str(),
        resets_ms,
        used_pct,
        at_ms
    ])
    .map(drop)
}

pub(crate) fn fact(db: &Connection, name: &str) -> Result<Option<i64>> {
    db.query_row("SELECT value FROM facts WHERE name = ?1", [name], |r| {
        r.get(0)
    })
    .optional()
}

pub(crate) fn set_fact(db: &Connection, name: &str, value: i64) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO facts (name, value) VALUES (?1, ?2)",
        params![name, value],
    )
    .map(drop)
}
