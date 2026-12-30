//! Reads what was used into `usage.sqlite`, and counts chats' usage
//! ([`crate::spent`]) that nothing has counted yet.
//!
//! The first pass goes as far back as the logs do, which may take minutes:
//! the latest first, so that what was used of late is right early. Each log
//! is kept with how far it is read, so the next chasmd goes on from there.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use chasm_history::adapters::Stores;
use chasm_history::cursor::{self, Lines, Plan, Stat};
use chasm_history::usage::{self, Call, State};
use chasm_history::{Harness, Source};
use chasm_model::{PlanSpan, PlanWindow, RunSeq, parse_time};
use chasm_protocol::UsageReading;
use chasm_run::lines::{LineSplitter, Record};
use chasm_run::session_dir::{CHILD, ChildInfo};
use memchr::memmem;
use rusqlite::{Connection, Transaction};

use super::prices::Prices;
use super::{Flags, Msg, store, totals};
use crate::Shared;
use crate::source::RunSource;
use crate::spool::{self, OutStat};

/// How often it all is looked over while nobody asks: often enough that no
/// harness deletes a log unread.
const INTERVAL: Duration = Duration::from_secs(3600);
/// How long to wait for the history before looking whether it is ready.
const WAIT: Duration = Duration::from_secs(1);
/// The least time between two passes.
const MIN_GAP: Duration = Duration::from_secs(5);
/// How often what is read so far is named and totalled in a pass.
const STEP: Duration = Duration::from_secs(10);
/// How far back limit reports are read out of runs: this week's and the
/// last's.
const LIMITS_BACK_MS: i64 = 15 * 86_400_000;
/// The fact set once a pass went over everything.
const READ_ALL: &str = "read_all";
/// The fact set once the runs' earlier limit reports are read.
const READ_LIMITS: &str = "read_limits";
/// Minimum changed logs before enabling bulk SQLite pragmas.
const BULK_FILES: usize = 64;
/// Minimum changed logs before spawning parallel reader threads.
const PARALLEL_FILES: usize = 4;
/// Maximum files, calls, or elapsed time in one write transaction.
const BATCH_FILES: usize = 256;
const BATCH_CALLS: usize = 4_096;
const BATCH_INTERVAL: Duration = Duration::from_millis(250);

pub(super) struct Reader {
    pub shared: Weak<Shared>,
    pub flags: Arc<Flags>,
    pub inbox: Receiver<Msg>,
    pub db: Connection,
    pub prices: Arc<Mutex<Arc<Prices>>>,
    /// Ended chasm sessions already indexed through their `current_run`,
    /// keyed by `session_id -> current_run`.
    pub settled_chats: HashMap<String, String>,
}

/// Why a pass ended early.
pub(super) enum Halt {
    /// chasmd is going away.
    Stop,
    Failed(String),
}

impl From<rusqlite::Error> for Halt {
    fn from(e: rusqlite::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

impl Reader {
    pub fn run(mut self) {
        crate::history::lower_priority();
        let read_all = store::fact(&self.db, READ_ALL).ok().flatten().is_some();
        *self.flags.reading.lock().unwrap() = (!read_all).then(UsageReading::default);
        // Until the history is read, which has the same disk to itself, and
        // knows the sessions' titles and profiles then.
        while !self.shared.upgrade().is_some_and(|s| s.history.settled()) {
            if !self.wait(WAIT) || self.shared.strong_count() == 0 {
                return;
            }
        }
        loop {
            let started = Instant::now();
            match self.pass() {
                Ok(()) => {
                    if self.flags.reading.lock().unwrap().take().is_some() {
                        eprintln!("chasmd: read what agents used in {:.1?}", started.elapsed());
                    }
                }
                Err(Halt::Stop) => return,
                Err(Halt::Failed(e)) => eprintln!("chasmd: cannot read what agents used: {e}"),
            }
            let next = Instant::now() + INTERVAL;
            // A pass asked for before this one began is this one.
            while !self.flags.asked() && Instant::now() < next {
                if !self.wait(next.saturating_duration_since(Instant::now())) {
                    return;
                }
            }
            while started.elapsed() < MIN_GAP {
                if !self.wait(MIN_GAP.saturating_sub(started.elapsed())) {
                    return;
                }
            }
        }
    }

    /// Takes one message, waiting for it at most `timeout`; `false` once
    /// chasmd is going away.
    fn wait(&mut self, timeout: Duration) -> bool {
        match self.inbox.recv_timeout(timeout) {
            Ok(msg) => self.take(msg),
            Err(RecvTimeoutError::Timeout) => true,
            Err(RecvTimeoutError::Disconnected) => false,
        }
    }

    fn take(&mut self, msg: Msg) -> bool {
        take_on(&self.db, msg)
    }

    /// Takes what was sent meanwhile.
    fn attend(&mut self) -> Result<(), Halt> {
        while let Ok(msg) = self.inbox.try_recv() {
            if !self.take(msg) {
                return Err(Halt::Stop);
            }
        }
        Ok(())
    }

    fn limit(
        &self,
        profile: &str,
        harness: Harness,
        window: &PlanWindow,
        at_ms: i64,
    ) -> store::Result<()> {
        limit_on(&self.db, profile, harness, window, at_ms)
    }

    fn progress(&self, done: usize, total: usize) {
        if let Some(reading) = &mut *self.flags.reading.lock().unwrap() {
            *reading = UsageReading {
                done: done as u32,
                total: total as u32,
            };
        }
    }

    /// Reads all that was written since the last pass.
    fn pass(&mut self) -> Result<(), Halt> {
        let shared = self.shared.upgrade().ok_or(Halt::Stop)?;
        let source = shared.engine().source().clone();
        let chasm = shared.paths.data_dir.join(crate::db::DB_FILE);
        let history = shared.paths.data_dir.join(chasm_history::index::INDEX_FILE);
        let stores = shared.history.stores();
        drop(shared);
        self.read(&source, &chasm, &history, stores)
    }

    /// Reads the logs in `stores` and the runs in `source`; `chasm` and
    /// `history` are the databases.
    pub(super) fn read(
        &mut self,
        source: &RunSource,
        chasm: &Path,
        history: &Path,
        stores: Stores,
    ) -> Result<(), Halt> {
        let adapters = chasm_history::adapters_with(stores.clone());
        let read = store::files(&self.db)?;
        let logs = changed(usage::logs(&adapters, &stores), &read);
        let chasm = Connection::open(chasm)?;
        chasm.busy_timeout(Duration::from_secs(5))?;
        let need_limits = store::fact(&self.db, READ_LIMITS)?.is_none();
        let chats = chats(&chasm, source, &self.settled_chats, need_limits)?;

        let total = chats.iter().filter(|c| c.stale).count() + logs.len();
        let mut done = 0;
        self.progress(done, total);
        // The chats first, which show with or without their logs.
        record_runs(&mut self.db, source, &chats)?;
        for chat in &chats {
            let mut counted_ok = true;
            if chat.stale {
                self.attend()?;
                if let Err(e) = crate::spent::count(&chasm, source, &chat.session) {
                    eprintln!(
                        "chasmd: session {}: cannot count its usage: {e}",
                        chat.session
                    );
                    counted_ok = false;
                }
                done += 1;
                self.progress(done, total);
            }
            if counted_ok
                && chat.ended
                && let Some(cur) = &chat.current_run
            {
                self.settled_chats.insert(chat.session.clone(), cur.clone());
            }
        }
        if need_limits {
            self.limits(&chats, source)?;
            store::set_fact(&self.db, READ_LIMITS, 1)?;
        }
        for path in adapters.iter().filter_map(|a| a.database()) {
            self.database(path)?;
        }
        self.read_logs(&logs, &read, &chasm, history, &mut done, total)?;
        store::parents(&mut self.db, Harness::Agy, &agy_parents())?;
        describe(&self.db, history, None)?;
        self.total(&chasm, i64::MIN)?;
        store::set_fact(&self.db, READ_ALL, 1)?;
        Ok(())
    }

    fn read_logs(
        &mut self,
        logs: &[(Source, Stat)],
        read: &HashMap<String, (cursor::Cursor, State)>,
        chasm: &Connection,
        history: &Path,
        done: &mut usize,
        total: usize,
    ) -> Result<(), Halt> {
        if logs.is_empty() {
            return Ok(());
        }
        let bulk = logs.len() >= BULK_FILES;
        let _tune = store::BulkTune::enter(&self.db, bulk)?;
        if logs.len() < PARALLEL_FILES {
            let mut batch = store::Batch::default();
            let tx = self.db.unchecked_transaction()?;
            for (log_source, stat) in logs {
                while let Ok(msg) = self.inbox.try_recv() {
                    if !take_on(&tx, msg) {
                        batch.flush(&tx)?;
                        tx.commit()?;
                        return Err(Halt::Stop);
                    }
                }
                let prev = read.get(&*chasm_core::os::path_key(&log_source.path));
                if let Ok(parsed) = parse_log(log_source, stat, prev) {
                    apply_parsed(&tx, &mut batch, &parsed)?;
                }
                *done += 1;
                self.progress(*done, total);
            }
            batch.flush(&tx)?;
            tx.commit()?;
            return Ok(());
        }

        let workers = std::thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(1, 4)
            .min(logs.len());
        let next_idx = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let (done_tx, done_rx) = sync_channel::<(usize, std::io::Result<ParsedLog>)>(workers * 4);
        let db = &self.db;
        let inbox = &self.inbox;
        let flags = &self.flags;
        let prices = &self.prices;
        std::thread::scope(|scope| -> Result<(), Halt> {
            for _ in 0..workers {
                let done_tx = done_tx.clone();
                let next_idx = &next_idx;
                let stop = &stop;
                scope.spawn(move || {
                    crate::history::lower_priority();
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        let Some((source, stat)) = logs.get(idx) else {
                            return;
                        };
                        let prev = read.get(&*chasm_core::os::path_key(&source.path));
                        let res = parse_log(source, stat, prev);
                        if done_tx.send((idx, res)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(done_tx);

            let mut finished = vec![false; logs.len()];
            let mut min_unfinished = 0usize;
            let mut batch = store::Batch::default();
            let mut tx: Option<Transaction<'_>> = None;
            let mut batch_files = 0usize;
            let mut batch_calls = 0usize;
            let mut batch_start = Instant::now();
            let mut stepped = Instant::now();

            for (idx, res) in done_rx {
                while let Ok(msg) = inbox.try_recv() {
                    let conn: &Connection = match &tx {
                        Some(t) => t,
                        None => db,
                    };
                    if !take_on(conn, msg) {
                        stop.store(true, Ordering::Relaxed);
                        if let Some(t) = tx.take() {
                            batch.flush(&t)?;
                            t.commit()?;
                        }
                        return Err(Halt::Stop);
                    }
                }
                finished[idx] = true;
                while min_unfinished < logs.len() && finished[min_unfinished] {
                    min_unfinished += 1;
                }
                if let Ok(parsed) = res {
                    if tx.is_none() {
                        tx = Some(db.unchecked_transaction()?);
                        batch_start = Instant::now();
                    }
                    let t = tx.as_ref().expect("transaction open");
                    apply_parsed(t, &mut batch, &parsed)?;
                    batch_files += 1;
                    batch_calls += parsed.calls.len();
                }
                *done += 1;
                if let Some(reading) = &mut *flags.reading.lock().unwrap() {
                    *reading = UsageReading {
                        done: *done as u32,
                        total: total as u32,
                    };
                }

                let need_step = stepped.elapsed() > STEP;
                if need_step
                    || batch_files >= BATCH_FILES
                    || batch_calls >= BATCH_CALLS
                    || batch_start.elapsed() >= BATCH_INTERVAL
                {
                    if let Some(t) = tx.take() {
                        batch.flush(&t)?;
                        t.commit()?;
                    }
                    batch_files = 0;
                    batch_calls = 0;
                    if need_step {
                        describe(db, history, None)?;
                        // Every unfinished log has mtime <= logs[min_unfinished].
                        let after_ms = logs
                            .get(min_unfinished)
                            .map_or(i64::MIN, |(_, s)| s.mtime_ns / 1_000_000);
                        let prices = prices.lock().unwrap().clone();
                        totals::update(db, chasm, &prices, after_ms, crate::now_ms())?;
                        stepped = Instant::now();
                    }
                }
            }
            if let Some(t) = tx.take() {
                batch.flush(&t)?;
                t.commit()?;
            }
            Ok(())
        })
    }

    fn total(&self, chasm: &Connection, after_ms: i64) -> store::Result<()> {
        let prices = self.prices.lock().unwrap().clone();
        totals::update(&self.db, chasm, &prices, after_ms, crate::now_ms())
    }

    /// Reads the calls OpenCode's database at `path` got since the last pass.
    pub(super) fn database(&mut self, path: &Path) -> Result<(), Halt> {
        const READ_TO: &str = "opencode_ms";
        /// A message is written before its tokens are known.
        const AGAIN_MS: i64 = 86_400_000;
        if !path.exists() {
            return Ok(());
        }
        let from = store::fact(&self.db, READ_TO)?.map_or(0, |to| to - AGAIN_MS);
        // Read first: a deletion may be waiting to write.
        let mut found = Vec::new();
        let read = usage::opencode(path, from, &mut |session, call| {
            found.push((session.clone(), call));
        });
        let mut latest = from;
        let tx = self.db.transaction()?;
        let mut batch = store::Batch::default();
        for (session, call) in &found {
            latest = latest.max(call.at_ms);
            let of = store::Of {
                harness: Harness::OpenCode,
                native_id: &session.native_id,
                parent: session.parent.as_deref(),
                cwd: Some(&session.cwd),
                born_ms: session.created_ms,
            };
            let id = batch.session(&tx, &of)?;
            batch.add(&tx, id, call)?;
        }
        batch.flush(&tx)?;
        // A database that is busy or of another version is left for later.
        if read.is_ok() {
            store::set_fact(&tx, READ_TO, latest)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Reads how full Claude's weekly limit was when its runs of late
    /// reported it.
    fn limits(&mut self, chats: &[Chat], source: &RunSource) -> Result<(), Halt> {
        let since = crate::now_ms() - LIMITS_BACK_MS;
        for chat in chats.iter().filter(|c| c.harness == Harness::Claude) {
            self.attend()?;
            for run in &chat.runs {
                let out = spool::out_stat(&source.dir(&chat.session, *run));
                if out.map_or(i64::MIN, |out| written_ms(&out)) < since {
                    continue;
                }
                let mut found = Vec::new();
                let mut lines = LineSplitter::at(0);
                let _ = source.read_out(&chat.session, *run, 0, None, &mut |_, chunk| {
                    lines.push(chunk, |_, record| {
                        if let Record::Line(line) = record
                            && memmem::find(line, b"\"rate_limit_event\"").is_some()
                        {
                            found.extend(limit_report(line));
                        }
                    });
                    Ok(())
                });
                for (at_ms, windows) in found {
                    for w in windows.iter().filter(|_| at_ms >= since) {
                        self.limit(&chat.profile, Harness::Claude, w, at_ms)?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn take_on(db: &Connection, msg: Msg) -> bool {
    let done: store::Result<()> = match msg {
        Msg::Stop => return false,
        Msg::Look => Ok(()),
        Msg::Limit {
            profile,
            harness,
            usage,
        } => (|| {
            for w in &usage.windows {
                limit_on(db, &profile, harness, w, usage.at_ms)?;
            }
            Ok(())
        })(),
    };
    if let Err(e) = done {
        eprintln!("chasmd: cannot keep what agents used: {e}");
    }
    true
}

fn limit_on(
    db: &Connection,
    profile: &str,
    harness: Harness,
    window: &PlanWindow,
    at_ms: i64,
) -> store::Result<()> {
    match (window.span, &window.group, window.resets_at_ms) {
        (PlanSpan::SevenDays, None, Some(resets)) => {
            store::limit(db, profile, harness, resets, window.used_pct, at_ms)
        }
        _ => Ok(()),
    }
}

struct ParsedLog {
    path: String,
    harness: Harness,
    native: String,
    cwd: Option<String>,
    born_ms: i64,
    calls: HashMap<i64, Call>,
    cursor: cursor::Cursor,
    state: State,
}

fn parse_log(
    source: &Source,
    stat: &Stat,
    prev: Option<&(cursor::Cursor, State)>,
) -> std::io::Result<ParsedLog> {
    let path = chasm_core::os::path_key(&source.path).into_owned();
    let lines = Lines {
        path: &source.path,
        compressed: source.compressed,
        // Reading one again counts nothing twice.
        rewrites_in_place: false,
    };
    let prev_cursor = prev.map(|(c, _)| c);
    let plan = cursor::plan_lines(&lines, stat, prev_cursor)?;
    let mut state = match (plan, prev) {
        (Plan::Append, Some((_, state))) => state.clone(),
        _ => State::default(),
    };
    let mut calls: HashMap<i64, Call> = HashMap::new();
    let cursor = cursor::read_lines(&lines, stat, plan, prev_cursor, &mut |line, _| {
        if let Some(call) = usage::line(source, line, &mut state) {
            // The parts of one reply are lines after each other.
            match calls.entry(call.key) {
                Entry::Vacant(e) => drop(e.insert(call)),
                Entry::Occupied(mut e) => {
                    let first = call.at_ms.min(e.get().at_ms);
                    if call.tokens.output >= e.get().tokens.output {
                        e.insert(call);
                    }
                    e.get_mut().at_ms = first;
                }
            }
        }
    })?;
    let (cwd, born_ms) = if calls.is_empty() {
        (None, i64::MAX)
    } else {
        (
            state.cwd.as_deref().map(chasm_history::canonical_dir),
            born_ms(&source.path),
        )
    };
    Ok(ParsedLog {
        path,
        harness: source.harness,
        native: source.native_id.clone().unwrap_or_default(),
        cwd,
        born_ms,
        calls,
        cursor,
        state,
    })
}

fn apply_parsed(
    tx: &Transaction,
    batch: &mut store::Batch,
    parsed: &ParsedLog,
) -> store::Result<()> {
    if !parsed.calls.is_empty() {
        let session = batch.session(
            tx,
            &store::Of {
                harness: parsed.harness,
                native_id: &parsed.native,
                parent: parsed.state.parent.as_deref(),
                cwd: parsed.cwd.as_deref(),
                born_ms: parsed.born_ms,
            },
        )?;
        for call in parsed.calls.values() {
            batch.add(tx, session, call)?;
        }
    }
    store::save_file(tx, &parsed.path, &parsed.cursor, &parsed.state)
}

/// Reads on in one log. The inner error is the log's.
pub(super) fn log(
    db: &mut Connection,
    source: &Source,
    stat: &Stat,
    read: &HashMap<String, (cursor::Cursor, State)>,
) -> store::Result<std::io::Result<()>> {
    let prev = read.get(&*chasm_core::os::path_key(&source.path));
    let parsed = match parse_log(source, stat, prev) {
        Ok(parsed) => parsed,
        Err(e) => return Ok(Err(e)),
    };
    let tx = db.transaction()?;
    let mut batch = store::Batch::default();
    apply_parsed(&tx, &mut batch, &parsed)?;
    batch.flush(&tx)?;
    tx.commit()?;
    Ok(Ok(()))
}

/// The conversation that started each of Antigravity's subagents.
fn agy_parents() -> HashMap<String, String> {
    chasm_history::agy::root().map_or_else(HashMap::new, |root| usage::agy_parents(&root))
}

/// Notes when `chats`' runs started, in a single transaction.
fn record_runs(db: &mut Connection, source: &RunSource, chats: &[Chat]) -> store::Result<()> {
    if chats.is_empty() {
        return Ok(());
    }
    let mut to_insert: Vec<(&str, u32, i64)> = Vec::new();
    if chats.len() >= 16 {
        let known: HashSet<(String, u32)> = db
            .prepare_cached("SELECT session_id, run FROM runs")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<store::Result<_>>()?;
        for chat in chats {
            for run in &chat.runs {
                if !known.contains(&(chat.session.clone(), run.0)) {
                    let dir = source.dir(&chat.session, *run);
                    if let Ok(Some(child)) =
                        chasm_run::session_dir::read_json::<ChildInfo>(&dir, CHILD)
                        && child.start_us > 0
                    {
                        to_insert.push((&chat.session, run.0, (child.start_us / 1000) as i64));
                    }
                }
            }
        }
    } else {
        for chat in chats {
            let known: HashSet<u32> = db
                .prepare_cached("SELECT run FROM runs WHERE session_id = ?1")?
                .query_map([&chat.session], |r| r.get(0))?
                .collect::<store::Result<_>>()?;
            for run in chat.runs.iter().filter(|r| !known.contains(&r.0)) {
                let dir = source.dir(&chat.session, *run);
                if let Ok(Some(child)) = chasm_run::session_dir::read_json::<ChildInfo>(&dir, CHILD)
                    && child.start_us > 0
                {
                    to_insert.push((&chat.session, run.0, (child.start_us / 1000) as i64));
                }
            }
        }
    }
    if to_insert.is_empty() {
        return Ok(());
    }
    let tx = db.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO runs (session_id, run, started_ms) VALUES (?1, ?2, ?3)",
        )?;
        for (session, run, started_ms) in to_insert {
            stmt.execute(rusqlite::params![session, run, started_ms])?;
        }
    }
    tx.commit()
}

/// Notes when `session`'s `runs` started.
fn runs(
    db: &mut Connection,
    source: &RunSource,
    session: &str,
    runs: &[RunSeq],
) -> store::Result<()> {
    let known: HashSet<u32> = (db.prepare_cached("SELECT run FROM runs WHERE session_id = ?1")?)
        .query_map([session], |r| r.get(0))?
        .collect::<store::Result<_>>()?;
    let mut to_insert = Vec::new();
    for run in runs.iter().filter(|r| !known.contains(&r.0)) {
        let dir = source.dir(session, *run);
        let child = chasm_run::session_dir::read_json::<ChildInfo>(&dir, CHILD);
        if let Ok(Some(child)) = child
            && child.start_us > 0
        {
            to_insert.push((run.0, (child.start_us / 1000) as i64));
        }
    }
    if to_insert.is_empty() {
        return Ok(());
    }
    let tx = db.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO runs (session_id, run, started_ms) VALUES (?1, ?2, ?3)",
        )?;
        for (run, started_ms) in to_insert {
            stmt.execute(rusqlite::params![session, run, started_ms])?;
        }
    }
    tx.commit()
}

/// Takes sessions' titles, directories and profiles from the history, and
/// whether it has them: all sessions', or those called `only`. One it no
/// longer has keeps its last, and a deleted one stays without a title.
pub(super) fn describe(db: &Connection, history: &Path, only: Option<&str>) -> store::Result<()> {
    let index = Connection::open_with_flags(
        history,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    index.busy_timeout(Duration::from_secs(1))?;
    let mut hist: HashMap<(String, String), (String, String, Option<String>)> = HashMap::new();
    {
        let mut stmt = match only {
            Some(_) => index.prepare(
                "SELECT harness, native_id, title, cwd, profile_id FROM sessions \
                 WHERE native_id = ?1",
            )?,
            None => {
                index.prepare("SELECT harness, native_id, title, cwd, profile_id FROM sessions")?
            }
        };
        let mut rows = match only {
            Some(native) => stmt.query([native])?,
            None => stmt.query([])?,
        };
        while let Some(r) = rows.next()? {
            hist.insert((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?, r.get(4)?));
        }
    }
    drop(index);

    let mut to_update: Vec<(i64, String, String, Option<String>)> = Vec::new();
    let mut to_unlist: Vec<i64> = Vec::new();
    {
        let mut stmt = db.prepare_cached(
            "SELECT id, harness, native_id, title, cwd, profile_id, deleted, listed \
             FROM sessions WHERE ?1 IS NULL OR native_id = ?1",
        )?;
        let mut rows = stmt.query([only])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let harness: String = r.get(1)?;
            let native: String = r.get(2)?;
            let title: String = r.get(3)?;
            let cwd: String = r.get(4)?;
            let profile_id: Option<String> = r.get(5)?;
            let deleted: bool = r.get(6)?;
            let listed: bool = r.get(7)?;
            match hist.get(&(harness, native)) {
                Some((h_title, h_cwd, h_profile)) => {
                    let changed = !listed
                        || (!deleted && title != *h_title)
                        || (!h_cwd.is_empty() && cwd != *h_cwd)
                        || (h_profile.is_some() && profile_id != *h_profile);
                    if changed {
                        to_update.push((id, h_title.clone(), h_cwd.clone(), h_profile.clone()));
                    }
                }
                None if listed => to_unlist.push(id),
                None => {}
            }
        }
    }
    if to_update.is_empty() && to_unlist.is_empty() {
        return Ok(());
    }
    let tx = db.unchecked_transaction()?;
    {
        if !to_update.is_empty() {
            let mut update = tx.prepare_cached(
                "UPDATE sessions SET title = iif(deleted, '', ?2), \
                 cwd = CASE ?3 WHEN '' THEN cwd ELSE ?3 END, \
                 profile_id = coalesce(?4, profile_id), listed = 1 \
                 WHERE id = ?1",
            )?;
            for (id, title, cwd, profile) in to_update {
                update.execute(rusqlite::params![id, title, cwd, profile])?;
            }
        }
        if !to_unlist.is_empty() {
            let mut missing = tx.prepare_cached("UPDATE sessions SET listed = 0 WHERE id = ?1")?;
            for id in to_unlist {
                missing.execute([id])?;
            }
        }
    }
    tx.commit()
}

/// Reads all there is to know of what `sessions` of chasm and the harnesses'
/// `natives` used, before they are deleted.
pub(super) fn keep(shared: &Shared, natives: &[String], sessions: &[String]) -> Result<(), String> {
    let text = |e: rusqlite::Error| e.to_string();
    let dir = &shared.paths.data_dir;
    let chasm = Connection::open(dir.join(crate::db::DB_FILE)).map_err(text)?;
    chasm.busy_timeout(Duration::from_secs(5)).map_err(text)?;
    let mut db = store::open(&dir.join(store::FILE))?;
    let source = shared.engine().source().clone();
    let mut natives: HashSet<String> = natives.iter().cloned().collect();
    for session in sessions {
        let ran = source.runs(session).unwrap_or_default();
        if ran.is_empty() {
            continue;
        }
        // The logs are kept even so.
        if let Err(e) = crate::spent::count(&chasm, &source, session) {
            eprintln!("chasmd: session {session}: cannot count its usage: {e}");
        }
        runs(&mut db, &source, session, &ran).map_err(text)?;
        natives.extend(crate::history_delete::natives(&chasm, session).map_err(text)?);
    }
    // Their directories, which go with them, alone say which subagents they
    // started.
    let parents = agy_parents();
    while let Some((child, _)) = (parents.iter())
        .find(|(child, parent)| natives.contains(*parent) && !natives.contains(*child))
    {
        natives.insert(child.clone());
    }
    let stores = shared.history.stores();
    let read = store::files(&db).map_err(text)?;
    let logs = usage::logs(&chasm_history::adapters_with(stores.clone()), &stores);
    for source in
        (logs.iter()).filter(|s| s.native_id.as_ref().is_some_and(|id| natives.contains(id)))
    {
        if let Ok(stat) = Stat::of(&source.path) {
            let _ = log(&mut db, source, &stat, &read).map_err(text)?;
        }
    }
    store::parents(&mut db, Harness::Agy, &parents).map_err(text)?;
    let history = dir.join(chasm_history::index::INDEX_FILE);
    for native in &natives {
        describe(&db, &history, Some(native)).map_err(text)?;
    }
    Ok(())
}

/// When the file at `path` was made. One put back from elsewhere may be older
/// than that.
fn born_ms(path: &Path) -> i64 {
    let ms = |at: std::time::SystemTime| {
        let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
        i64::try_from(since.as_millis()).ok()
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return i64::MAX;
    };
    [meta.created(), meta.modified()]
        .into_iter()
        .filter_map(|at| ms(at.ok()?))
        .min()
        .unwrap_or(i64::MAX)
}

/// When a line reporting limits was written, and what it reports.
fn limit_report(line: &[u8]) -> Option<(i64, Vec<PlanWindow>)> {
    let line: serde_json::Value = serde_json::from_slice(line).ok()?;
    if line["type"] != "rate_limit_event" {
        return None;
    }
    let at = parse_time(line["written_at"].as_str()?)?;
    Some((at, chasm_claude::plan_windows(&line["rate_limit_info"])))
}

fn written_ms(out: &OutStat) -> i64 {
    let since = out.modified.duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |t| t.as_millis() as i64)
}

/// Those of `logs` that aren't as they were `read`, latest first.
fn changed(
    logs: Vec<Source>,
    read: &HashMap<String, (cursor::Cursor, State)>,
) -> Vec<(Source, Stat)> {
    let mut out: Vec<(Source, Stat)> = (logs.into_iter())
        .filter_map(|source| {
            let stat = Stat::of(&source.path).ok()?;
            let now = (stat.dev, stat.ino, stat.size, stat.mtime_ns);
            let same = read
                .get(&*chasm_core::os::path_key(&source.path))
                .is_some_and(|(c, _)| (c.dev, c.ino, c.size, c.mtime_ns) == now);
            (!same).then_some((source, stat))
        })
        .collect();
    out.sort_by_key(|(_, stat)| std::cmp::Reverse(stat.mtime_ns));
    out
}

/// A chasm session with something written.
struct Chat {
    session: String,
    profile: String,
    harness: Harness,
    runs: Vec<RunSeq>,
    current_run: Option<String>,
    ended: bool,
    /// Its usage isn't counted to its end.
    stale: bool,
    written_ms: i64,
}

/// The chasm sessions whose runs wrote something, latest first.
fn chats(
    chasm: &Connection,
    source: &RunSource,
    settled: &HashMap<String, String>,
    include_settled: bool,
) -> Result<Vec<Chat>, Halt> {
    let mut stmt = chasm.prepare(
        "SELECT s.session_id, s.profile_id, s.harness, r.run, r.out_offset, s.current_run, \
         EXISTS (SELECT 1 FROM runs e WHERE e.session_id = s.session_id AND e.run_id = s.current_run) \
         FROM sessions s LEFT JOIN chat_usage_read r USING (session_id)",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let (session, harness): (String, String) = (r.get(0)?, r.get(2)?);
        let Some(harness) = Harness::parse(&harness) else {
            continue;
        };
        let current_run: Option<String> = r.get(5)?;
        let ended: bool = r.get(6)?;
        if !include_settled
            && ended
            && current_run
                .as_deref()
                .is_some_and(|cur| settled.get(&session).map(String::as_str) == Some(cur))
        {
            continue;
        }
        let runs = source.runs(&session).unwrap_or_default();
        let Some(last) = runs.last() else {
            continue;
        };
        let Ok(out_stat) = spool::out_stat(&source.dir(&session, *last)) else {
            continue;
        };
        let written_ms = written_ms(&out_stat);
        let counted: Option<(u32, i64)> = (r.get::<_, Option<u32>>(3)?).zip(r.get(4)?);
        out.push(Chat {
            stale: counted != Some((last.0, out_stat.len as i64)),
            profile: r.get(1)?,
            session,
            harness,
            runs,
            current_run,
            ended,
            written_ms,
        });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.written_ms));
    Ok(out)
}
