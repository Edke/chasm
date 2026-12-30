//! The full-text index: `history.sqlite`, rebuilt from the transcripts
//! whenever its schema changes, so it holds nothing that can't be read
//! again.
//!
//! - `sessions`: one row per (harness, native session ID), with its title
//!   (the name the harness gave it, else its first prompt), directory, the
//!   file it continues from and when it was last active.
//! - `files`: every transcript read, with its [`Cursor`].
//! - `items`: the user prompts, assistant replies and tool calls of each
//!   file. An
//!   item's rowid is its time in milliseconds shifted left by
//!   [`TIME_SHIFT`] bits, plus a counter, so FTS5 hands matches out newest
//!   first without sorting them.
//! - `items_fts`, `sessions_fts`: external-content FTS5 tables over the
//!   `items.text` of prompts and replies, and over `sessions.title` and the last two components
//!   of its directory.
//! - `hidden`, `hidden_logs`, `kept`, `side_chats`: sessions other tools
//!   started, as their logs name them, the sessions chasm runs, which are
//!   never hidden, and those its side chats run, which always are
//!   ([`hidden`]).
//! - `sessions_text`: a contentless FTS5 table with one document per
//!   session, its title, place and messages, which a browse matches: a
//!   word in most messages matches each session once rather than once per
//!   message.
//! - `text_owed`: the sessions whose document there lacks their latest
//!   messages. FTS5 can only write a document whole, so one of a session
//!   being written is written again less often the longer it is
//!   ([`Texts`]).
//!
//! [`Index::sync`] brings it up to date with the harnesses' files, newest
//! first; a file is committed with its items and cursor together, so a
//! reader never sees half a file and a restart reads on from the last
//! commit. [`Searcher`] answers queries on its own connection.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};

use crate::adapters::{Adapter, Changes};
use crate::cursor::{self, Cursor, Plan, Stat};
use crate::snippet::{self, Term, Word};
use crate::{Harness, Parsed, Role, Source};

pub const INDEX_FILE: &str = "history.sqlite";

/// Bumped whenever the schema or what adapters read changes; an index of
/// another version is deleted and built again.
const VERSION: i64 = 17;

/// How long a session's document in `sessions_text` stands before it is
/// written again for more messages, for each KiB of it, and at most.
const TEXT_STANDS_PER_KIB: Duration = Duration::from_millis(50);
const TEXT_STANDS_MAX: Duration = Duration::from_secs(60);

/// Created also in an index that lacks it.
const TEXT_OWED: &str = "
CREATE TABLE IF NOT EXISTS text_owed (
  session_id INTEGER PRIMARY KEY
);
";

/// `PRAGMA application_id` of an index: only a database carrying it is
/// ever deleted to be built again.
const APPLICATION_ID: i64 = 0x6761_686e; // "gahn"

/// Bits of an item's rowid below its time.
pub const TIME_SHIFT: u32 = 16;
/// The latest time an item's rowid holds.
const MAX_MS: i64 = (i64::MAX >> TIME_SHIFT) - 1;

const SCHEMA: &str = "
CREATE TABLE sessions (
  id        INTEGER PRIMARY KEY,
  harness   TEXT NOT NULL,
  native_id TEXT NOT NULL,
  title     TEXT NOT NULL DEFAULT '',
  -- 1 when the harness named it; else the title is its first prompt.
  named     INTEGER NOT NULL DEFAULT 0,
  cwd       TEXT NOT NULL DEFAULT '',
  -- The last two components of cwd, which titles are searched with.
  place     TEXT NOT NULL DEFAULT '',
  path      TEXT NOT NULL,
  last_ms   INTEGER NOT NULL DEFAULT 0,
  -- The profile whose session it is; NULL until known.
  profile_id TEXT,
  UNIQUE (harness, native_id)
);
CREATE INDEX sessions_recent ON sessions (last_ms DESC, id DESC);
CREATE TABLE files (
  id         INTEGER PRIMARY KEY,
  path       TEXT NOT NULL UNIQUE,
  harness    TEXT NOT NULL,
  session_id INTEGER NOT NULL,
  cursor     TEXT NOT NULL
);
CREATE INDEX files_session ON files (session_id);
CREATE TABLE items (
  id         INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL,
  file_id    INTEGER NOT NULL,
  role       INTEGER NOT NULL,
  text       TEXT NOT NULL
);
CREATE INDEX items_file ON items (file_id);
CREATE INDEX items_session ON items (session_id, role, id);
-- A session's messages in order, by their rowid.
CREATE INDEX items_timeline ON items (session_id);
CREATE VIRTUAL TABLE items_fts USING fts5(
  text, content = 'items', content_rowid = 'id',
  tokenize = 'unicode61 remove_diacritics 2', prefix = '1 2 3'
);
-- Only prompts and replies (roles 0 and 1) are searched.
CREATE TRIGGER items_ai AFTER INSERT ON items WHEN new.role IN (0, 1) BEGIN
  INSERT INTO items_fts (rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER items_ad AFTER DELETE ON items WHEN old.role IN (0, 1) BEGIN
  INSERT INTO items_fts (items_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE VIRTUAL TABLE sessions_fts USING fts5(
  title, place, content = 'sessions', content_rowid = 'id',
  tokenize = 'unicode61 remove_diacritics 2', prefix = '1 2 3'
);
CREATE TRIGGER sessions_ai AFTER INSERT ON sessions BEGIN
  INSERT INTO sessions_fts (rowid, title, place) VALUES (new.id, new.title, new.place);
END;
CREATE TRIGGER sessions_ad AFTER DELETE ON sessions BEGIN
  INSERT INTO sessions_fts (sessions_fts, rowid, title, place)
    VALUES ('delete', old.id, old.title, old.place);
END;
CREATE VIRTUAL TABLE sessions_text USING fts5(
  text, content = '', contentless_delete = 1,
  tokenize = 'unicode61 remove_diacritics 2', prefix = '1 2 3'
);
-- Sessions a hidden-session log names, by the log they came from; a row
-- may name a session not indexed (yet).
CREATE TABLE hidden (
  harness   TEXT NOT NULL,
  native_id TEXT NOT NULL,
  log       TEXT NOT NULL,
  PRIMARY KEY (harness, native_id, log)
) WITHOUT ROWID;
CREATE INDEX hidden_log ON hidden (log);
-- How far each hidden-session log was read.
CREATE TABLE hidden_logs (
  log    TEXT PRIMARY KEY,
  cursor TEXT NOT NULL
);
-- Sessions chasm runs: never hidden.
CREATE TABLE kept (
  harness   TEXT NOT NULL,
  native_id TEXT NOT NULL,
  PRIMARY KEY (harness, native_id)
) WITHOUT ROWID;
-- Sessions chasm side chats run: always hidden.
CREATE TABLE side_chats (
  harness   TEXT NOT NULL,
  native_id TEXT NOT NULL,
  PRIMARY KEY (harness, native_id)
) WITHOUT ROWID;
CREATE TRIGGER sessions_au AFTER UPDATE OF title, place ON sessions BEGIN
  INSERT INTO sessions_fts (sessions_fts, rowid, title, place)
    VALUES ('delete', old.id, old.title, old.place);
  INSERT INTO sessions_fts (rowid, title, place) VALUES (new.id, new.title, new.place);
END;
";

pub type Result<T> = std::result::Result<T, rusqlite::Error>;

fn open_conn(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

fn use_wal(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // Keep SQLite statement journals (opened for every `INSERT OR IGNORE`
    // on `items` because of its FTS5 trigger) and temp B-trees in memory.
    conn.pragma_update(None, "temp_store", "MEMORY")
}

/// Minimum changed files before [`Index::read`] switches to bulk-write
/// SQLite settings. Small incremental syncs leave defaults untouched.
const BULK_SYNC_FILES: usize = 64;
const BULK_CACHE_KB: i64 = 65_536;
const DEFAULT_CACHE_KB: i64 = 2_000;
const DEFAULT_WAL_AUTOCHECKPOINT: i64 = 1_000;
const DEFAULT_FTS_AUTOMERGE: i64 = 4;
const DEFAULT_FTS_CRISISMERGE: i64 = 16;
const BULK_FTS_AUTOMERGE: i64 = 16;
const BULK_FTS_CRISISMERGE: i64 = 64;
const NORMAL_BATCH_INTERVAL: Duration = Duration::from_millis(200);
const BULK_BATCH_INTERVAL: Duration = Duration::from_secs(5);
const FTS_TABLES: &[&str] = &["items_fts", "sessions_fts", "sessions_text"];

/// Raises page cache, defers WAL checkpoints, and relaxes FTS5 merging
/// while a bulk sync runs, restoring defaults and shrinking memory on drop.
struct BulkTune<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> BulkTune<'a> {
    fn enter(conn: &'a Connection, bulk: bool) -> Result<Self> {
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
        set_fts_merge(conn, BULK_FTS_AUTOMERGE, BULK_FTS_CRISISMERGE)?;
        Ok(guard)
    }
}

impl Drop for BulkTune<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let _ = set_fts_merge(self.conn, DEFAULT_FTS_AUTOMERGE, DEFAULT_FTS_CRISISMERGE);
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

fn set_fts_merge(conn: &Connection, automerge: i64, crisismerge: i64) -> Result<()> {
    for tbl in FTS_TABLES {
        conn.execute(
            &format!("INSERT INTO {tbl}({tbl}, rank) VALUES('automerge', {automerge})"),
            [],
        )?;
        conn.execute(
            &format!("INSERT INTO {tbl}({tbl}, rank) VALUES('crisismerge', {crisismerge})"),
            [],
        )?;
    }
    Ok(())
}

/// The writer: one per index file.
pub struct Index {
    conn: Connection,
    adapters: Vec<Box<dyn Adapter>>,
    texts: Texts,
}

/// What one [`Index::sync`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub files: usize,
    pub unchanged: usize,
    pub appended: usize,
    pub replaced: usize,
    pub removed: usize,
    pub failed: usize,
    pub items: usize,
    /// Bytes read from transcripts.
    pub bytes: u64,
    /// Sessions whose title or directory the harness's own records
    /// changed.
    pub described: usize,
}

impl SyncStats {
    /// Whether the sync changed what the index holds.
    pub fn changed(&self) -> bool {
        self.appended + self.replaced + self.removed + self.described > 0
    }
}

/// How a sync runs.
pub struct SyncOptions<'a> {
    /// Threads reading files while one writes; at least 1.
    pub readers: usize,
    /// Set to stop between files, committing what was read.
    pub stop: &'a AtomicBool,
    /// Called after each commit, with the files done so far and the
    /// number to do.
    pub progress: &'a mut dyn FnMut(usize, usize),
}

struct Known {
    harness: String,
    file_id: i64,
    session_id: i64,
    cursor: Cursor,
}

/// One file to read and what was found reading it.
struct Job {
    source: Source,
    stat: Stat,
}

struct Done {
    source: Source,
    stat: Stat,
    result: std::io::Result<(Plan, Option<(Parsed, Cursor)>)>,
}

/// When each session's document in `sessions_text` may be written again.
/// One not here may be at once.
#[derive(Default)]
struct Texts(RefCell<HashMap<i64, Standing>>);

struct Standing {
    until: Instant,
    /// The session has messages the document lacks.
    owed: bool,
}

impl Texts {
    /// Whether the document of `session`, which has more messages now, is
    /// left as it is, to be written once it stood long enough.
    fn leave(&self, session: i64) -> bool {
        match self.0.borrow_mut().get_mut(&session) {
            Some(standing) if Instant::now() < standing.until => {
                standing.owed = true;
                true
            }
            _ => false,
        }
    }

    /// The document of `session` was written, `bytes` long.
    fn wrote(&self, session: i64, bytes: usize) {
        let kib = u32::try_from(bytes >> 10).unwrap_or(u32::MAX);
        let stands = TEXT_STANDS_PER_KIB.saturating_mul(kib).min(TEXT_STANDS_MAX);
        let standing = Standing {
            until: Instant::now() + stands,
            owed: false,
        };
        self.0.borrow_mut().insert(session, standing);
    }

    fn owed(&self) -> Vec<(i64, Instant)> {
        let all = self.0.borrow();
        let owed = all.iter().filter(|(_, s)| s.owed);
        owed.map(|(id, s)| (*id, s.until)).collect()
    }
}

impl Index {
    /// Opens the index at `path`, deleting it first if it was written by
    /// another version, and reads the harnesses' files with `adapters`.
    /// A database at `path` that isn't an index is left alone, and an
    /// error.
    pub fn open(path: &Path, adapters: Vec<Box<dyn Adapter>>) -> Result<Self> {
        let mut conn = open_conn(path)?;
        let empty: bool =
            conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM sqlite_master)", [], |r| {
                r.get(0)
            })?;
        let id: i64 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
        // One with no ID and an index's tables is an index too.
        let tables: bool = conn.query_row(
            "SELECT COUNT(*) = 2 FROM sqlite_master \
             WHERE type = 'table' AND name IN ('files', 'items_fts')",
            [],
            |r| r.get(0),
        )?;
        if !empty && id != APPLICATION_ID && !(id == 0 && tables) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
                Some(format!("{} is not a history index", path.display())),
            ));
        }
        use_wal(&conn)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != VERSION {
            if !empty {
                drop(conn);
                for suffix in ["", "-wal", "-shm"] {
                    let mut p = path.as_os_str().to_owned();
                    p.push(suffix);
                    let _ = std::fs::remove_file(PathBuf::from(p));
                }
                conn = open_conn(path)?;
                use_wal(&conn)?;
            }
            let tx = conn.transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", VERSION)?;
            tx.commit()?;
        }
        conn.execute_batch(TEXT_OWED)?;
        let texts = Texts::default();
        {
            let now = Instant::now();
            let mut stmt = conn.prepare("SELECT session_id FROM text_owed")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let owed = Standing {
                    until: now,
                    owed: true,
                };
                texts.0.borrow_mut().insert(r.get(0)?, owed);
            }
        }
        Ok(Self {
            conn,
            adapters,
            texts,
        })
    }

    /// When the first of the documents owed is due
    /// ([`Index::write_owed`]).
    pub fn owed_at(&self) -> Option<Instant> {
        self.texts.owed().into_iter().map(|(_, at)| at).min()
    }

    /// Writes the documents that are owed and due. One that can't be
    /// written is due again later.
    pub fn write_owed(&mut self) -> Result<()> {
        let now = Instant::now();
        for (session, at) in self.texts.owed() {
            if at <= now {
                let again = Standing {
                    until: now + TEXT_STANDS_MAX,
                    owed: true,
                };
                self.texts.0.borrow_mut().insert(session, again);
                let tx = self.conn.transaction()?;
                refresh_text(&tx, &self.texts, session)?;
                tx.commit()?;
            }
        }
        Ok(())
    }

    /// What reads the harnesses' files.
    pub fn adapters(&self) -> &[Box<dyn Adapter>] {
        &self.adapters
    }

    fn adapter(&self, harness: Harness) -> Option<&dyn Adapter> {
        self.adapters
            .iter()
            .find(|a| a.harness() == harness)
            .map(|a| &**a)
    }

    /// Brings the index up to date: reads every new or changed transcript,
    /// newest first, and forgets those that are gone.
    pub fn sync(&mut self, opts: SyncOptions<'_>) -> Result<SyncStats> {
        let mut stats = SyncStats::default();
        self.sync_opencode(&mut stats, opts.stop)?;
        let mut sources = Vec::new();
        for a in &self.adapters {
            a.discover(&mut sources);
        }
        let known = self.known()?;
        let mut seen = HashSet::new();
        let mut jobs = Vec::new();
        for source in sources {
            let key = chasm_core::os::path_key(&source.path).into_owned();
            let Ok(stat) = Stat::of(&source.path) else {
                continue;
            };
            seen.insert(key.clone());
            stats.files += 1;
            if known.get(&key).is_some_and(|k| {
                (k.cursor.dev, k.cursor.ino, k.cursor.size, k.cursor.mtime_ns)
                    == (stat.dev, stat.ino, stat.size, stat.mtime_ns)
            }) {
                stats.unchanged += 1;
                continue;
            }
            jobs.push(Job { source, stat });
        }
        for (path, k) in &known {
            if k.harness == Harness::OpenCode.as_str() {
                continue;
            }
            let gone = || match Harness::parse(&k.harness).and_then(|h| self.adapter(h)) {
                Some(adapter) => adapter.gone(Path::new(path)),
                None => !Path::new(path).exists(),
            };
            if !seen.contains(path) && gone() {
                let tx = self.conn.transaction()?;
                remove_file(&tx, &self.texts, k.file_id, k.session_id)?;
                tx.commit()?;
                stats.removed += 1;
            }
        }
        let cursors: HashMap<String, Cursor> =
            known.into_iter().map(|(p, k)| (p, k.cursor)).collect();
        let all_meta = self.collect_metadata();
        let meta_map = metadata_map(&all_meta);
        self.read(jobs, &cursors, Some(&meta_map), opts, &mut stats)?;
        stats.described = self.apply_metadata(all_meta)?.len();
        Ok(stats)
    }

    /// The directories under which the harnesses' files change
    /// ([`Adapter::watched`]).
    pub fn watched(&self) -> Vec<crate::adapters::Watched> {
        (self.adapters.iter()).flat_map(|a| a.watched()).collect()
    }

    /// Notes in `changes` what a change at `path` asks of the index
    /// ([`Adapter::changed`]).
    pub fn note(&self, path: &Path, changes: &mut Changes) {
        for a in &self.adapters {
            a.changed(path, changes);
        }
    }

    /// Brings the index up to date with `changes`: reads each transcript
    /// named that is new or changed, forgets those gone, and, for a
    /// rescan, [`Index::sync`]s. Also returns the sessions whose files it
    /// read or forgot, unless it rescanned.
    pub fn sync_changes(
        &mut self,
        changes: &Changes,
        opts: SyncOptions<'_>,
    ) -> Result<(SyncStats, Option<Vec<i64>>)> {
        if changes.rescan {
            return Ok((self.sync(opts)?, None));
        }
        let mut stats = SyncStats::default();
        if changes.opencode {
            self.sync_opencode(&mut stats, opts.stop)?;
        }
        let mut sessions = Vec::new();
        let mut cursors = HashMap::new();
        let mut jobs = Vec::new();
        for source in changes.sources.values() {
            let key = chasm_core::os::path_key(&source.path);
            let known = self.known_one(&key)?;
            sessions.extend(known.as_ref().map(|k| k.session_id));
            let gone = match self.adapter(source.harness) {
                Some(adapter) => adapter.gone(&source.path),
                None => !source.path.exists(),
            };
            if gone {
                if let Some(k) = known {
                    let tx = self.conn.transaction()?;
                    remove_file(&tx, &self.texts, k.file_id, k.session_id)?;
                    tx.commit()?;
                    stats.removed += 1;
                }
                continue;
            }
            let Ok(stat) = Stat::of(&source.path) else {
                continue;
            };
            stats.files += 1;
            if let Some(k) = known {
                if (k.cursor.dev, k.cursor.ino, k.cursor.size, k.cursor.mtime_ns)
                    == (stat.dev, stat.ino, stat.size, stat.mtime_ns)
                {
                    stats.unchanged += 1;
                    continue;
                }
                cursors.insert(key.into_owned(), k.cursor);
            }
            jobs.push(Job {
                source: source.clone(),
                stat,
            });
        }
        let read: Vec<PathBuf> = jobs.iter().map(|j| j.source.path.clone()).collect();
        let all_meta = if changes.metadata {
            self.collect_metadata()
        } else {
            Vec::new()
        };
        let meta_map = (!all_meta.is_empty()).then(|| metadata_map(&all_meta));
        self.read(jobs, &cursors, meta_map.as_ref(), opts, &mut stats)?;
        for path in read {
            sessions.extend(
                self.known_one(&chasm_core::os::path_key(&path))?
                    .map(|k| k.session_id),
            );
        }
        if changes.metadata {
            let described = self.apply_metadata(all_meta)?;
            stats.described = described.len();
            sessions.extend(described);
        }
        sessions.sort_unstable();
        sessions.dedup();
        Ok((stats, (!changes.opencode).then_some(sessions)))
    }

    /// Reads `jobs`, newest first, the files known before read on from
    /// `cursors`, committing as it goes.
    fn read(
        &mut self,
        mut jobs: Vec<Job>,
        cursors: &HashMap<String, Cursor>,
        metadata: Option<&MetadataMap>,
        opts: SyncOptions<'_>,
        stats: &mut SyncStats,
    ) -> Result<()> {
        jobs.sort_by_key(|j| std::cmp::Reverse(j.stat.mtime_ns));
        let total = jobs.len();
        if total == 0 {
            return Ok(());
        }
        let readers = opts.readers.max(1);
        // Readers take the next job themselves, so none waits on a writer
        // that has stopped: they end when the jobs do, or when the writer
        // hangs up.
        let jobs = std::sync::Mutex::new(jobs.into_iter());
        // A result holds a whole transcript. Hand it straight to the
        // writer so each reader holds at most one while SQLite catches up.
        let (done_tx, done_rx) = mpsc::sync_channel::<Done>(0);
        let adapters = &self.adapters;
        let stop = opts.stop;
        let progress = opts.progress;
        std::thread::scope(|scope| -> Result<()> {
            for _ in 0..readers {
                let done_tx = done_tx.clone();
                let jobs = &jobs;
                scope.spawn(move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let job = jobs.lock().ok().and_then(|mut jobs| jobs.next());
                        let Some(Job { source, stat }) = job else {
                            return;
                        };
                        let adapter = adapters
                            .iter()
                            .find(|a| a.harness() == source.harness)
                            .expect("an adapter found it");
                        let prev = cursors.get(&*chasm_core::os::path_key(&source.path));
                        let result = cursor::plan_and_read(&source, &**adapter, &stat, prev).map(
                            |(plan, out)| {
                                (
                                    plan,
                                    out.map(|(mut parsed, cursor)| {
                                        parsed.cwd =
                                            parsed.cwd.as_deref().map(crate::canonical_dir);
                                        (parsed, cursor)
                                    }),
                                )
                            },
                        );
                        if done_tx
                            .send(Done {
                                source,
                                stat,
                                result,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
            drop(done_tx);
            let (conn, texts) = (&self.conn, &self.texts);
            let bulk = total >= BULK_SYNC_FILES;
            let _bulk_tune = BulkTune::enter(conn, bulk)?;
            let mut tx = Some(conn.unchecked_transaction()?);
            let mut batch_start = Instant::now();
            // Commit the first batch at 200 ms even on a bulk sync so the
            // newest sessions become searchable immediately, then widen.
            let mut batch_interval = NORMAL_BATCH_INTERVAL;
            let mut done = 0;
            for d in done_rx {
                done += 1;
                let t = tx.as_ref().expect("open");
                match d.result {
                    Err(_) => stats.failed += 1,
                    Ok((Plan::Unchanged, _)) => {
                        // Touched but not changed: remember its new time.
                        let prev = cursors.get(&*chasm_core::os::path_key(&d.source.path));
                        if let Some(prev) = prev {
                            let mut c = prev.clone();
                            c.size = d.stat.size;
                            c.mtime_ns = d.stat.mtime_ns;
                            save_cursor(t, &d.source.path, &c)?;
                        }
                        stats.unchanged += 1;
                    }
                    Ok((plan, Some((parsed, cursor)))) => {
                        stats.bytes += cursor.offset.saturating_sub(match plan {
                            Plan::Append => cursors
                                .get(&*chasm_core::os::path_key(&d.source.path))
                                .map_or(0, |c| c.offset),
                            _ => 0,
                        });
                        stats.items += parsed.items.len();
                        if plan == Plan::Append {
                            stats.appended += 1;
                        } else {
                            stats.replaced += 1;
                        }
                        apply(
                            t, texts, &d.source, &d.stat, plan, parsed, &cursor, metadata,
                        )?;
                    }
                    Ok((_, None)) => {}
                }
                let stopped = stop.load(Ordering::Relaxed);
                if stopped || batch_start.elapsed() > batch_interval || done == total {
                    tx.take().expect("open").commit()?;
                    progress(done, total);
                    if stopped {
                        break;
                    }
                    if bulk {
                        batch_interval = BULK_BATCH_INTERVAL;
                    }
                    tx = Some(conn.unchecked_transaction()?);
                    batch_start = Instant::now();
                }
            }
            if let Some(t) = tx {
                t.commit()?;
            }
            Ok(())
        })
    }

    /// The file at `path`, if indexed with a cursor that reads.
    fn known_one(&self, path: &str) -> Result<Option<Known>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, session_id, cursor, harness FROM files WHERE path = ?1")?;
        let row = stmt
            .query_row([path], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .optional()?;
        Ok(row.and_then(|(file_id, session_id, cursor, harness)| {
            Some(Known {
                harness,
                file_id,
                session_id,
                cursor: serde_json::from_str(&cursor).ok()?,
            })
        }))
    }

    fn known(&self) -> Result<HashMap<String, Known>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, id, session_id, cursor, harness FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (path, file_id, session_id, cursor, harness) = row?;
            // A cursor that doesn't read leaves the file to be read again.
            if let Ok(cursor) = serde_json::from_str(&cursor) {
                out.insert(
                    path,
                    Known {
                        harness,
                        file_id,
                        session_id,
                        cursor,
                    },
                );
            }
        }
        Ok(out)
    }

    fn collect_metadata(&self) -> Vec<(Harness, crate::adapters::Metadata)> {
        let mut all = Vec::new();
        for a in &self.adapters {
            let h = a.harness();
            all.extend(a.metadata().into_iter().map(|m| (h, m)));
        }
        all
    }

    /// Applies what harnesses keep outside their transcripts: names given
    /// replace derived titles, and directories fill in missing ones. The
    /// sessions changed.
    fn apply_metadata(
        &mut self,
        all: Vec<(Harness, crate::adapters::Metadata)>,
    ) -> Result<Vec<i64>> {
        if all.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.transaction()?;
        let mut described = Vec::new();
        for (
            h,
            crate::adapters::Metadata {
                native_id: id,
                title,
                cwd,
            },
        ) in all
        {
            let mut changed = 0;
            if let Some(title) = title {
                changed += tx.execute(
                    "UPDATE sessions SET title = ?3, named = 1 \
                     WHERE harness = ?1 AND native_id = ?2 AND title IS NOT ?3",
                    params![h.as_str(), id, title],
                )?;
            }
            if let Some(cwd) = cwd.as_deref().map(crate::canonical_dir) {
                changed += tx.execute(
                    "UPDATE sessions SET cwd = ?3, place = ?4 \
                     WHERE harness = ?1 AND native_id = ?2 AND cwd = ''",
                    params![h.as_str(), id, cwd, place(&cwd)],
                )?;
            }
            if changed > 0 {
                let session = tx.query_row(
                    "SELECT id FROM sessions WHERE harness = ?1 AND native_id = ?2",
                    params![h.as_str(), id],
                    |r| r.get(0),
                )?;
                refresh_text(&tx, &self.texts, session)?;
                described.push(session);
            }
        }
        tx.commit()?;
        Ok(described)
    }

    /// Lists each of `sessions`, a harness's session by ID, in the directory
    /// it is given, where it goes on whatever its files say. To be called
    /// again after a sync, which may have read a file anew.
    pub fn place(&mut self, sessions: &[(Harness, String, String)]) -> Result<()> {
        let mut moved = Vec::new();
        for (harness, native_id, cwd) in sessions {
            let id: Option<i64> = (self.conn)
                .prepare_cached(
                    "SELECT id FROM sessions \
                     WHERE harness = ?1 AND native_id = ?2 AND cwd != ?3",
                )?
                .query_row(params![harness.as_str(), native_id, cwd], |r| r.get(0))
                .optional()?;
            moved.extend(id.map(|id| (id, cwd)));
        }
        if moved.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for (id, cwd) in moved {
            tx.execute(
                "UPDATE sessions SET cwd = ?2, place = ?3 WHERE id = ?1",
                params![id, cwd, place(cwd)],
            )?;
            refresh_text(&tx, &self.texts, id)?;
        }
        tx.commit()
    }

    /// Forgets `harness`'s session `native_id`, its files and messages;
    /// whether the index held it. Read again only if a sync finds its
    /// files again.
    pub fn forget(&mut self, harness: Harness, native_id: &str) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let id: Option<i64> = tx
            .query_row(
                "SELECT id FROM sessions WHERE harness = ?1 AND native_id = ?2",
                params![harness.as_str(), native_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(false);
        };
        tx.execute("DELETE FROM items WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM files WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
        refresh_text(&tx, &self.texts, id)?;
        tx.commit()?;
        Ok(true)
    }

    /// Gives each session the profile `owner` names for it, `None` for
    /// none known; how many changed.
    pub fn attribute(&mut self, owner: impl Fn(&Owned<'_>) -> Option<String>) -> Result<usize> {
        self.attribute_in(None, owner)
    }

    /// [`Index::attribute`] for sessions `ids` alone.
    pub fn attribute_sessions(
        &mut self,
        ids: &[i64],
        owner: impl Fn(&Owned<'_>) -> Option<String>,
    ) -> Result<usize> {
        self.attribute_in(Some(ids), owner)
    }

    fn attribute_in(
        &mut self,
        ids: Option<&[i64]>,
        owner: impl Fn(&Owned<'_>) -> Option<String>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut changed = Vec::new();
        {
            let select = "SELECT id, harness, native_id, path, cwd, profile_id FROM sessions";
            let mut stmt = match ids {
                Some(_) => tx.prepare(&format!("{select} WHERE id = ?1"))?,
                None => tx.prepare(select)?,
            };
            // One query per session, or one for all of them.
            let ids: Vec<Option<i64>> = match ids {
                Some(ids) => ids.iter().copied().map(Some).collect(),
                None => vec![None],
            };
            for id in ids {
                let mut rows = stmt.query(rusqlite::params_from_iter(id))?;
                while let Some(r) = rows.next()? {
                    let harness: String = r.get(1)?;
                    let Some(harness) = Harness::parse(&harness) else {
                        continue;
                    };
                    let (native_id, path, cwd): (String, String, String) =
                        (r.get(2)?, r.get(3)?, r.get(4)?);
                    let profile = owner(&Owned {
                        harness,
                        native_id: &native_id,
                        path: Path::new(&path),
                        cwd: &cwd,
                    });
                    if profile != r.get::<_, Option<String>>(5)? {
                        changed.push((r.get::<_, i64>(0)?, profile));
                    }
                }
            }
        }
        {
            let mut update = tx.prepare("UPDATE sessions SET profile_id = ?2 WHERE id = ?1")?;
            for (id, profile) in &changed {
                update.execute(params![id, profile])?;
            }
        }
        tx.commit()?;
        Ok(changed.len())
    }
}

/// A session [`Index::attribute`] asks the profile of.
#[derive(Clone, Copy, Debug)]
pub struct Owned<'a> {
    pub harness: Harness,
    pub native_id: &'a str,
    /// The transcript it continues from.
    pub path: &'a Path,
    /// Empty when unknown.
    pub cwd: &'a str,
}

/// The last two components of `cwd`.
fn place(cwd: &str) -> String {
    let parts: Vec<&str> = cwd.trim_end_matches('/').rsplit('/').take(2).collect();
    parts.into_iter().rev().collect::<Vec<_>>().join("/")
}

fn save_cursor(tx: &Transaction, path: &Path, cursor: &Cursor) -> Result<()> {
    let json = serde_json::to_string(cursor).expect("a cursor serializes");
    tx.execute(
        "UPDATE files SET cursor = ?2 WHERE path = ?1",
        params![chasm_core::os::path_key(path), json],
    )
    .map(drop)
}

/// Forgets a file, and its session once it has no file left.
fn remove_file(tx: &Transaction, texts: &Texts, file_id: i64, session_id: i64) -> Result<()> {
    tx.execute("DELETE FROM files WHERE id = ?1", [file_id])?;
    after_file_detached(tx, texts, file_id, session_id)
}

/// Drops the old items once a file is removed or belongs to another session.
fn after_file_detached(
    tx: &Transaction,
    texts: &Texts,
    file_id: i64,
    session_id: i64,
) -> Result<()> {
    let left: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM files WHERE session_id = ?1)",
        [session_id],
        |r| r.get(0),
    )?;
    let refresh = !left
        || tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM items WHERE file_id = ?1 AND role IN (?2, ?3))",
            params![file_id, Role::User.as_i64(), Role::Assistant.as_i64()],
            |r| r.get::<_, bool>(0),
        )?;
    tx.execute("DELETE FROM items WHERE file_id = ?1", [file_id])?;
    if !left {
        tx.execute("DELETE FROM sessions WHERE id = ?1", [session_id])?;
    } else {
        if refresh {
            retitle(tx, session_id)?;
        }
        // It continues from a file still there.
        tx.execute(
            "UPDATE sessions SET path = (SELECT path FROM files WHERE session_id = ?1 \
             ORDER BY id DESC LIMIT 1) \
             WHERE id = ?1 AND path NOT IN (SELECT path FROM files WHERE session_id = ?1)",
            [session_id],
        )?;
    }
    if refresh {
        refresh_text(tx, texts, session_id)?;
    }
    Ok(())
}

/// Writes session `session_id`'s document in `sessions_text` again from
/// its title, place and messages, or drops it with the session.
fn refresh_text(tx: &Transaction, texts: &Texts, session_id: i64) -> Result<()> {
    #[cfg(test)]
    tests::TEXT_REFRESHES.set(tests::TEXT_REFRESHES.get() + 1);
    tx.execute("DELETE FROM sessions_text WHERE rowid = ?1", [session_id])?;
    let text: Option<String> = tx
        .query_row(
            "SELECT title || char(10) || place || char(10) || coalesce( \
               (SELECT group_concat(text, char(10)) FROM items \
                WHERE session_id = ?1 AND role IN (?2, ?3)), '') \
             FROM sessions WHERE id = ?1",
            params![session_id, Role::User.as_i64(), Role::Assistant.as_i64()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(text) = &text {
        tx.execute(
            "INSERT INTO sessions_text (rowid, text) VALUES (?1, ?2)",
            params![session_id, text],
        )?;
    }
    tx.execute("DELETE FROM text_owed WHERE session_id = ?1", [session_id])?;
    texts.wrote(session_id, text.map_or(0, |t| t.len()));
    Ok(())
}

type MetadataMap = HashMap<(Harness, String), (Option<String>, Option<String>)>;

fn metadata_map(all: &[(Harness, crate::adapters::Metadata)]) -> MetadataMap {
    let mut map = HashMap::with_capacity(all.len());
    for (h, m) in all {
        map.insert(
            (*h, m.native_id.clone()),
            (m.title.clone(), m.cwd.as_deref().map(crate::canonical_dir)),
        );
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn apply(
    tx: &Transaction,
    texts: &Texts,
    source: &Source,
    stat: &Stat,
    plan: Plan,
    parsed: Parsed,
    cursor: &Cursor,
    metadata: Option<&MetadataMap>,
) -> Result<()> {
    let path = chasm_core::os::path_key(&source.path);
    let file: Option<(i64, i64)> = tx
        .query_row(
            "SELECT id, session_id FROM files WHERE path = ?1",
            [&*path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let file_ms = stat.mtime_ns / 1_000_000;
    // A file read whole names its session; one appended to keeps it.
    // One that can't be resumed safely is as good as none.
    let native = parsed
        .native_id
        .clone()
        .or_else(|| source.native_id.clone())
        .filter(|id| crate::native_id_ok(id));
    let meta = native
        .as_ref()
        .and_then(|id| metadata.and_then(|m| m.get(&(source.harness, id.clone()))));
    let session_id = match (plan, file, native) {
        (Plan::Append, Some((_, s)), _) => s,
        (_, _, Some(native)) => {
            tx.execute(
                "INSERT INTO sessions (harness, native_id, path) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (harness, native_id) DO NOTHING",
                params![source.harness.as_str(), native, path],
            )?;
            tx.query_row(
                "SELECT id FROM sessions WHERE harness = ?1 AND native_id = ?2",
                params![source.harness.as_str(), native],
                |r| r.get(0),
            )?
        }
        // No session ID anywhere: nothing to continue, so nothing kept.
        (_, file, None) => {
            if let Some((f, s)) = file {
                remove_file(tx, texts, f, s)?;
            }
            return Ok(());
        }
    };
    let cursor_json = serde_json::to_string(cursor).expect("a cursor serializes");
    let file_id: i64 = match file {
        Some((f, old_session)) => {
            tx.execute(
                "UPDATE files SET session_id = ?2, cursor = ?3 WHERE id = ?1",
                params![f, session_id, cursor_json],
            )?;
            if old_session != session_id {
                after_file_detached(tx, texts, f, old_session)?;
            } else if plan == Plan::Replace {
                tx.execute("DELETE FROM items WHERE file_id = ?1", [f])?;
            }
            f
        }
        None => {
            tx.execute(
                "INSERT INTO files (path, harness, session_id, cursor) VALUES (?1, ?2, ?3, ?4)",
                params![path, source.harness.as_str(), session_id, cursor_json],
            )?;
            tx.last_insert_rowid()
        }
    };
    let mut insert = tx.prepare_cached(
        "INSERT OR IGNORE INTO items (id, session_id, file_id, role, text) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut at = parsed
        .items
        .first()
        .and_then(|i| i.at_ms)
        .unwrap_or(file_ms);
    // A replacement may remove searchable messages even if it adds none.
    let mut text_changed = plan == Plan::Replace || file.is_none();
    let mut has_prompt = false;
    // The last ID taken: items of one time go on from it, not from the
    // first ID of their time.
    let mut last_id = -1;
    for item in &parsed.items {
        at = item.at_ms.unwrap_or(at).clamp(0, MAX_MS);
        has_prompt |= item.role == Role::User;
        text_changed |= matches!(item.role, Role::User | Role::Assistant);
        let mut id = at << TIME_SHIFT;
        if last_id >= id && last_id >> TIME_SHIFT == at {
            id = last_id + 1;
        }
        while insert.execute(params![
            id,
            session_id,
            file_id,
            item.role.as_i64(),
            item.text
        ])? == 0
        {
            id += 1;
        }
        last_id = id;
    }
    drop(insert);
    let last = parsed.last_ms.unwrap_or(file_ms);
    tx.execute(
        "UPDATE sessions SET last_ms = MAX(last_ms, ?2), cwd = coalesce(?4, cwd), \
         named = named OR ?5, \
         path = CASE WHEN ?2 >= last_ms THEN ?3 ELSE path END WHERE id = ?1",
        params![session_id, last, path, parsed.cwd, parsed.title.is_some()],
    )?;
    let mut renamed = false;
    if let Some(cwd) = &parsed.cwd {
        renamed |= tx.execute(
            "UPDATE sessions SET place = ?2 WHERE id = ?1 AND place IS NOT ?2",
            params![session_id, place(cwd)],
        )? > 0;
    } else if let Some(cwd) = meta.and_then(|(_, cwd)| cwd.as_deref()) {
        renamed |= tx.execute(
            "UPDATE sessions SET cwd = ?2, place = ?3 WHERE id = ?1 AND cwd = ''",
            params![session_id, cwd, place(cwd)],
        )? > 0;
    }
    if let Some(title) = meta.and_then(|(title, _)| title.as_deref()) {
        renamed |= tx.execute(
            "UPDATE sessions SET title = ?2, named = 1 WHERE id = ?1 AND title IS NOT ?2",
            params![session_id, title],
        )? > 0;
    } else if let Some(title) = &parsed.title {
        renamed |= tx.execute(
            "UPDATE sessions SET title = ?2 WHERE id = ?1 AND title IS NOT ?2",
            params![session_id, title],
        )? > 0;
    } else if has_prompt || plan == Plan::Replace {
        retitle(tx, session_id)?;
    }
    // Only more messages can wait: what the document has is still so.
    if renamed || (text_changed && !(plan == Plan::Append && texts.leave(session_id))) {
        refresh_text(tx, texts, session_id)?;
    } else if text_changed {
        tx.execute(
            "INSERT OR IGNORE INTO text_owed (session_id) VALUES (?1)",
            [session_id],
        )?;
    }
    Ok(())
}

/// Titles a session the harness didn't name by its earliest prompt still
/// indexed, whichever of its files that came from.
fn retitle(tx: &Transaction, session_id: i64) -> Result<()> {
    let prompt: Option<String> = tx
        .query_row(
            "SELECT text FROM items WHERE session_id = ?1 AND role = ?2 ORDER BY id LIMIT 1",
            params![session_id, Role::User.as_i64()],
            |r| r.get(0),
        )
        .optional()?;
    let title = prompt
        .as_deref()
        .and_then(chasm_model::prompt_title)
        .unwrap_or_default();
    tx.execute(
        "UPDATE sessions SET title = ?2 WHERE id = ?1 AND named = 0 AND title IS NOT ?2",
        params![session_id, title],
    )
    .map(drop)
}

/// One session a query found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub harness: Harness,
    pub native_id: String,
    pub title: String,
    /// Byte ranges of `title` the query matches.
    pub title_matches: Vec<(usize, usize)>,
    /// Empty when unknown.
    pub cwd: String,
    /// The transcript it continues from.
    pub path: PathBuf,
    pub last_ms: i64,
    /// The profile whose session it is, when known.
    pub profile: Option<String>,
    /// The newest message that matched, when one did rather than only the
    /// title or directory.
    pub snippet: Option<Snippet>,
    /// The words of the query it holds nowhere, as typed.
    pub missing: Vec<String>,
    /// How many items of each kind it holds.
    pub counts: Counts,
}

/// A session's items by [`Role`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub prompts: u32,
    pub replies: u32,
    pub tool_calls: u32,
}

/// Scalar subqueries counting session `s`'s items by role, each served by
/// the covering index `items_session`; [`Counts::read`] reads them.
const COUNTS_SQL: &str = "\
    (SELECT COUNT(*) FROM items WHERE session_id = s.id AND role = 0), \
    (SELECT COUNT(*) FROM items WHERE session_id = s.id AND role = 1), \
    (SELECT COUNT(*) FROM items WHERE session_id = s.id AND role = 2)";

impl Counts {
    /// The three columns of [`COUNTS_SQL`] starting at column `at`.
    fn read(r: &rusqlite::Row<'_>, at: usize) -> Result<Self> {
        Ok(Self {
            prompts: r.get(at)?,
            replies: r.get(at + 1)?,
            tool_calls: r.get(at + 2)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snippet {
    pub role: Role,
    pub text: String,
    /// Byte ranges of `text` the query matches.
    pub matches: Vec<(usize, usize)>,
    pub at_ms: i64,
    /// The message it is of ([`Message::id`]).
    pub message: i64,
    /// What the query matches in the whole message, as written there.
    pub find: Vec<String>,
}

/// Bound work for common terms, including matches outside the requested profile.
const SCAN_CAP: usize = 4096;

/// Chasm's view of a transcript, for ranking before the result limit.
pub struct SearchOwner<'a> {
    pub id: chasm_model::SessionId,
    pub open: bool,
    pub title: Option<&'a str>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Name,
    Start,
    Phrase,
    Words,
    Prefix,
    Place,
    Reply,
    PromptPrefix,
    ReplyPrefix,
}

fn folded(text: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
}

fn name_rank(title: &str, terms: &[Term]) -> Rank {
    let title = folded(title);
    let words: Vec<_> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let phrase = |slice: &[&str]| slice.iter().zip(terms).all(|(w, t)| *w == t.text);
    if words.len() == terms.len() && phrase(&words) {
        return Rank::Name;
    }
    let (last, rest) = terms.split_last().unwrap();
    let matches_last = |w: &&str| *w == last.text || (last.prefix && w.starts_with(&last.text));
    if words.len() >= terms.len()
        && phrase(&words[..rest.len()])
        && matches_last(&words[rest.len()])
    {
        return Rank::Start;
    }
    if terms.len() > 1 && words.windows(terms.len()).any(phrase) {
        return Rank::Phrase;
    }
    if rest.iter().all(|t| words.contains(&t.text.as_str())) {
        if words.contains(&last.text.as_str()) {
            return Rank::Words;
        }
        if words.iter().any(matches_last) {
            return Rank::Prefix;
        }
    }
    Rank::Place
}

/// A session whose displayed name matched at least one word of the query.
#[derive(serde::Serialize)]
pub struct TitleMatch {
    pub harness: String,
    pub native_id: String,
    pub profile: String,
    /// The words the name matched, a bit for each by its place in
    /// [`title_phrases`].
    pub matched: u32,
    /// The FTS expression of the others, which the session must still
    /// match in a search; empty for none.
    pub remaining: String,
}

/// Restrict names to their own profile even when searching all profiles. A
/// partial name match can be completed with the directory.
const TITLE_MATCHES: &str = "SELECT t.id FROM json_each(?2) n JOIN sessions t \
     ON t.harness = n.value ->> 'harness' AND t.native_id = n.value ->> 'native_id' \
     AND t.profile_id = n.value ->> 'profile' \
     WHERE n.value ->> 'remaining' = '' OR EXISTS (SELECT 1 FROM sessions_fts \
     WHERE rowid = t.id AND sessions_fts MATCH (n.value ->> 'remaining'))";

/// The FTS expression of each word of `query`, in every spacing.
pub fn title_phrases(query: &str) -> Vec<String> {
    (snippet::words(query, |_| true).iter())
        .map(|word| snippet::word_expr(word, false))
        .collect()
}

impl Hit {
    /// Use the displayed session title and highlight the query in that text.
    pub fn set_title(&mut self, title: &str, query: &str) {
        self.title = title.to_owned();
        self.title_matches = snippet::matches(title, &snippet::words(query, |_| true));
    }
}

/// Reads the index on its own connection.
pub struct Searcher {
    conn: Connection,
    /// The last ranking a page was read from, for the pages after it.
    ranking: std::cell::RefCell<Option<rank::Ranking>>,
}

impl Searcher {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(1))?;
        Ok(Self {
            conn,
            ranking: Default::default(),
        })
    }

    /// The words of `query`, each split where both parts are words of the
    /// index.
    fn words(&self, query: &str) -> Result<Vec<Word>> {
        let mut known = self
            .conn
            .prepare_cached("SELECT 1 FROM sessions_text WHERE sessions_text MATCH ?1 LIMIT 1")?;
        let known = std::cell::RefCell::new(&mut *known);
        Ok(snippet::words(query, |term| {
            let star = if term.prefix { "*" } else { "" };
            let phrase = format!("\"{}\"{star}", term.text);
            known.borrow_mut().exists([phrase]).unwrap_or(false)
        }))
    }

    /// The names `harness` gave its sessions, by native session ID:
    /// titles the harness wrote, not ones made from a first prompt.
    pub fn named_titles(&self, harness: Harness) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT native_id, title FROM sessions WHERE harness = ?1 AND named = 1")?;
        let rows = stmt.query_map([harness.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Up to `limit` visible sessions by strength of match, then activity.
    /// The last word matches as a prefix while it is being typed. An empty
    /// query lists the latest sessions.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>> {
        self.search_in(query, None, limit)
    }

    /// [`Self::search`] among one profile's sessions, when given.
    pub fn search_in(&self, query: &str, profile: Option<&str>, limit: usize) -> Result<Vec<Hit>> {
        self.search_with_titles(query, profile, limit, &[], |_, _, _| None)
    }

    /// Score the displayed name and prefer open sessions within a match tier.
    pub fn search_with_titles<'a>(
        &self,
        query: &str,
        profile: Option<&str>,
        limit: usize,
        titles: &[TitleMatch],
        owner: impl Fn(Harness, &str, Option<&str>) -> Option<SearchOwner<'a>>,
    ) -> Result<Vec<Hit>> {
        let words = self.words(query)?;
        let Some(expr) = snippet::fts_expr(&words, false) else {
            return self.recent(profile, limit);
        };
        let terms: Vec<Term> = words.iter().flat_map(Word::terms).cloned().collect();
        let _snapshot = self.conn.unchecked_transaction()?;
        let mut found = HashMap::<i64, (Rank, i64)>::new();

        // Scan whole words separately so a common prefix cannot hide them.
        // Each scan is newest first. Keep the best matching message for the snippet.
        let mut msgs = self.conn.prepare_cached(
            "SELECT f.rowid, i.session_id, i.role FROM items_fts f JOIN items i ON i.id = f.rowid \
             WHERE items_fts MATCH ?1 ORDER BY f.rowid DESC LIMIT ?2",
        )?;
        let mut scan = |expression: &str, prefix: bool| -> Result<()> {
            let mut rows = msgs.query(params![expression, SCAN_CAP as i64])?;
            while let Some(row) = rows.next()? {
                let item = row.get::<_, i64>(0)?;
                let session = row.get::<_, i64>(1)?;
                let user = row.get::<_, i64>(2)? == Role::User.as_i64();
                let rank = match (prefix, user) {
                    (false, true) if terms.len() > 1 => Rank::Words,
                    (false, true) => Rank::Prefix,
                    (false, false) => Rank::Reply,
                    (true, true) => Rank::PromptPrefix,
                    (true, false) => Rank::ReplyPrefix,
                };
                if found.get(&session).is_none_or(|(old, _)| rank < *old) {
                    found.insert(session, (rank, item));
                }
            }
            Ok(())
        };
        if terms.last().is_some_and(|t| t.prefix) {
            scan(&snippet::fts_expr(&words, true).unwrap(), false)?;
            scan(&expr, true)?;
        } else {
            scan(&expr, false)?;
        }

        // Apply visibility and profile constraints once to the union. Rank all
        // name matches before limiting, even if a common prefix fills the scan.
        let mut candidate = self.conn.prepare_cached(&format!(
            "WITH metadata(id) AS (SELECT rowid FROM sessions_fts WHERE sessions_fts MATCH ?1 \
             UNION ALL {TITLE_MATCHES}), candidates(id, named) AS (\
             SELECT id, 1 FROM metadata UNION ALL SELECT value, 0 FROM json_each(?4)) \
             SELECT s.id,s.harness,s.native_id,s.title,s.profile_id,s.last_ms,s.place,MAX(c.named) \
             FROM candidates c JOIN sessions s ON s.id=c.id \
             WHERE {VISIBLE} AND {IN_PROFILE} GROUP BY s.id"
        ))?;
        let mut rows = candidate.query(params![
            expr,
            serde_json::to_string(titles).unwrap(),
            profile,
            serde_json::to_string(&found.keys().collect::<Vec<_>>()).unwrap()
        ])?;
        let mut hits = Vec::new();
        let mut normalized = terms.clone();
        for t in &mut normalized {
            t.text = folded(&t.text);
        }
        let folded_words: Vec<Word> = words.iter().map(|w| w.map(folded)).collect();
        let every = (1 << words.len()) - 1;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)?;
            let Some(harness) = Harness::parse(&row.get::<_, String>(1)?) else {
                continue;
            };
            let native = row.get::<_, String>(2)?;
            let profile = row.get::<_, Option<String>>(4)?;
            let info = owner(harness, &native, profile.as_deref());
            let message = found.get(&id).copied();
            let mut rank = message.map(|(rank, _)| rank);
            if row.get::<_, bool>(7)? {
                let displayed = info.as_ref().and_then(|i| i.title);
                let indexed = row.get::<_, String>(3)?;
                let title = displayed.unwrap_or(&indexed);
                let mut name = name_rank(title, &normalized);
                let held = snippet::held(&folded(title), &folded_words);
                // Its words in another spacing.
                if name == Rank::Place && held == every {
                    name = Rank::Words;
                }
                // The transcript index can still match the old title after a rename.
                if name != Rank::Place || displayed.is_none() || {
                    let place = folded(&row.get::<_, String>(6)?);
                    held | snippet::held(&place, &folded_words) == every
                } {
                    rank = Some(rank.map_or(name, |r| r.min(name)));
                }
            }
            let Some(rank) = rank else { continue };
            let open = info.as_ref().is_some_and(|i| i.open);
            let last = row.get::<_, i64>(5)?;
            hits.push((
                (rank, !open, std::cmp::Reverse(last), native, id),
                info.map(|i| i.id),
                message.map(|(_, item)| item),
            ));
        }
        hits.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut seen = HashSet::new();
        let hits = hits
            .into_iter()
            .filter(|(_, owner, _)| owner.is_none_or(|id| seen.insert(id)))
            .take(limit);
        let mut session = self.conn.prepare_cached(&format!(
            "SELECT s.harness, s.native_id, s.title, s.cwd, s.path, s.last_ms, \
                 s.profile_id, {COUNTS_SQL} FROM sessions s WHERE s.id = ?1"
        ))?;
        let mut text = self
            .conn
            .prepare_cached("SELECT role, text FROM items WHERE id = ?1")?;
        let mut out = Vec::new();
        for ((_, _, _, _, id), _, item) in hits {
            let mut hit = session.query_row([id], row_hit)?;
            hit.title_matches = snippet::matches(&hit.title, &words);
            if let Some(item) = item
                && let Some((role, body)) = text
                    .query_row([item], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })
                    .optional()?
            {
                let (text, matches) = snippet::snippet(&body, &words);
                hit.snippet = Some(Snippet {
                    role: Role::from_i64(role),
                    text,
                    matches,
                    at_ms: item >> TIME_SHIFT,
                    message: item,
                    find: snippet::exact(&body, &words),
                });
            }
            out.push(hit);
        }
        Ok(out)
    }

    fn recent(&self, profile: Option<&str>, limit: usize) -> Result<Vec<Hit>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT s.harness, s.native_id, s.title, s.cwd, s.path, s.last_ms, s.profile_id, \
             {COUNTS_SQL} FROM sessions s \
             WHERE {VISIBLE} AND {IN_PROFILE} ORDER BY s.last_ms DESC LIMIT ?1"
        ))?;
        stmt.query_map(params![limit as i64, None::<i64>, profile], row_hit)?
            .collect()
    }

    /// Each directory sessions not hidden ran in, with the harness of its
    /// latest such session and when that was last active.
    pub fn latest_by_cwd(&self) -> Result<Vec<(String, Harness, i64)>> {
        // SQLite takes the bare `harness` from the row with the maximum.
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT cwd, harness, MAX(last_ms) FROM sessions s \
             WHERE cwd != '' AND {VISIBLE} GROUP BY cwd"
        ))?;
        let rows = stmt.query_map([], |r| {
            let harness: String = r.get(1)?;
            Ok((r.get(0)?, harness, r.get(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (cwd, harness, ms) = row?;
            if let Some(harness) = Harness::parse(&harness) {
                out.push((cwd, harness, ms));
            }
        }
        Ok(out)
    }

    /// The session `native_id` of `harness`, as a hit with no matches.
    pub fn session(&self, harness: Harness, native_id: &str) -> Result<Option<Hit>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT s.harness, s.native_id, s.title, s.cwd, s.path, s.last_ms, \
                     s.profile_id, {COUNTS_SQL} FROM sessions s \
                     WHERE s.harness = ?1 AND s.native_id = ?2"
                ),
                params![harness.as_str(), native_id],
                row_hit,
            )
            .optional()
    }

    /// The transcripts `harness`'s session `native_id` was indexed from;
    /// none for a session the index doesn't hold.
    pub fn files(&self, harness: Harness, native_id: &str) -> Result<Vec<PathBuf>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT f.path FROM files f JOIN sessions s ON s.id = f.session_id \
             WHERE s.harness = ?1 AND s.native_id = ?2 ORDER BY f.id",
        )?;
        let rows = stmt.query_map(params![harness.as_str(), native_id], |r| {
            r.get::<_, String>(0).map(PathBuf::from)
        })?;
        rows.collect()
    }

    /// The prompts and replies of `harness`'s session `native_id`, oldest
    /// first, each cut to [`MAX_TEXT`](crate::MAX_TEXT) bytes as indexed;
    /// none for a session the index doesn't hold.
    pub fn messages(&self, harness: Harness, native_id: &str) -> Result<Vec<crate::Item>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.role, i.id, i.text FROM items i JOIN sessions s ON s.id = i.session_id \
             WHERE s.harness = ?1 AND s.native_id = ?2 AND i.role IN (?3, ?4) ORDER BY i.id",
        )?;
        let args = params![
            harness.as_str(),
            native_id,
            Role::User.as_i64(),
            Role::Assistant.as_i64()
        ];
        let rows = stmt.query_map(args, |r| {
            Ok(crate::Item {
                role: Role::from_i64(r.get(0)?),
                at_ms: Some(r.get::<_, i64>(1)? >> TIME_SHIFT),
                text: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    /// How many sessions and messages are indexed.
    pub fn counts(&self) -> Result<(i64, i64)> {
        self.conn.query_row(
            "SELECT (SELECT COUNT(*) FROM sessions), (SELECT COUNT(*) FROM items)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }
}

fn row_hit(r: &rusqlite::Row<'_>) -> Result<Hit> {
    let harness: String = r.get(0)?;
    Ok(Hit {
        harness: Harness::parse(&harness).ok_or_else(|| {
            rusqlite::Error::InvalidColumnType(0, harness.clone(), rusqlite::types::Type::Text)
        })?,
        native_id: r.get(1)?,
        title: r.get(2)?,
        title_matches: Vec::new(),
        cwd: r.get(3)?,
        path: PathBuf::from(r.get::<_, String>(4)?),
        last_ms: r.get(5)?,
        profile: r.get(6)?,
        snippet: None,
        missing: Vec::new(),
        counts: Counts::read(r, 7)?,
    })
}

/// A condition on session `s`: it is profile `?3`'s, or `?3` is NULL.
const IN_PROFILE: &str = "(?3 IS NULL OR s.profile_id = ?3)";

mod browse;
pub mod hidden;
mod opencode;
mod rank;

pub use browse::{Filter, Message, Messages, Order, Page, Position, Scope};
pub use hidden::HiddenStats;
use hidden::{NOT_SIDE_CHAT, VISIBLE};

#[cfg(test)]
mod tests;
