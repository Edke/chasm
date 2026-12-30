//! `cache.sqlite`: the projection of every session's evidence into timeline
//! items, and where each session's projection stands.
//!
//! Everything here can be rebuilt from the runs' evidence, so the cache is
//! never migrated: a file written by another projection version, or one
//! that doesn't open, is deleted and created afresh, and deleting it by hand
//! is always safe while chasmd is stopped.
//!
//! A session's items and its checkpoint are written in one transaction, by
//! one writer thread ([`Writer`]). A checkpoint is taken only where no item
//! is streaming (the reducer's watermark), so the rows committed with it
//! are every item up to it in its final form, apart from items that may
//! still change, which the checkpointed state holds.
//!
//! Earlier checkpoints are kept as [`Mark`]s, where a rewind may take the
//! session back to: it then goes on from one ([`Writer::go_back`]) instead
//! of decoding every run again.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread;
use std::time::Duration;

use chasm_model::reducer::ItemSeq;
use chasm_model::{Item, ItemBody, ItemId, RunSeq, ScopeId};
use rusqlite::types::Type;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

pub const CACHE_FILE: &str = "cache.sqlite";

/// The projection's version. Raise it whenever the mapper, the reducer or
/// the session engine would make other items or state from the same
/// evidence: the cache of an older version is dropped and rebuilt.
pub const PROJECTION_VERSION: u32 = 46;

const SCHEMA: &str = "
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
-- Committed items, by their ordinal in the session.
CREATE TABLE timeline_items (
  session_id TEXT NOT NULL,
  seq        INTEGER NOT NULL,
  item_id    TEXT NOT NULL,
  scope      TEXT NOT NULL,          -- the item's ScopeId as JSON
  item       TEXT NOT NULL,          -- chasm_model::Item as JSON
  PRIMARY KEY (session_id, seq)
) WITHOUT ROWID;
CREATE INDEX timeline_items_scope ON timeline_items (session_id, scope, seq);
CREATE INDEX timeline_items_id ON timeline_items (session_id, item_id);
-- Where each session's projection stands: the next line to decode, and the
-- engine's state there.
CREATE TABLE projection_meta (
  session_id TEXT PRIMARY KEY,
  run        INTEGER NOT NULL,
  out_offset INTEGER NOT NULL,
  run_ended  INTEGER NOT NULL,
  state      TEXT NOT NULL
);
-- Where each session's projection can go back to: its state there, the
-- items before `next_item` being as they were, but for those it holds.
CREATE TABLE projection_marks (
  session_id TEXT NOT NULL,
  run        INTEGER NOT NULL,
  before_seq INTEGER NOT NULL,       -- the run's next obs_seq, or MARK_END
  next_item  INTEGER NOT NULL,
  state      BLOB NOT NULL,          -- its JSON, zstd-compressed
  PRIMARY KEY (session_id, run, before_seq)
);
";

/// `projection_marks.before_seq` of a mark after the run's end.
const MARK_END: i64 = i64::MAX;

/// The marks of each kind kept of a session, the latest: those within its
/// runs, and those after one.
const MARKS_KEPT: usize = 16;

/// The version the cache is keyed by: [`PROJECTION_VERSION`], and on a dev
/// channel also the build, since a dev build may change the projection
/// without raising it.
pub fn version(channel: &str) -> String {
    if channel.starts_with("dev-") {
        format!("{PROJECTION_VERSION}+{}", chasm_build::BUILD_ID)
    } else {
        PROJECTION_VERSION.to_string()
    }
}

fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // A commit lost to a power cut only means projecting more again.
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    crate::db::tune(conn, 1024, Some(16 << 20))?;
    conn.busy_timeout(Duration::from_secs(5))
}

/// Opens the cache at `path` for `version`, starting a new one if the file
/// is missing, can't be read or holds another version.
pub fn open(path: &Path, version: &str) -> rusqlite::Result<Connection> {
    let existing = (|| -> rusqlite::Result<Option<Connection>> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(path)?;
        configure(&conn)?;
        let stored: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                r.get(0)
            })
            .optional()?;
        Ok((stored.as_deref() == Some(version)).then_some(conn))
    })();
    if let Ok(Some(conn)) = existing {
        return Ok(conn);
    }
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        match fs::remove_file(PathBuf::from(file)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(e)));
            }
            _ => {}
        }
    }
    let mut conn = Connection::open(path)?;
    configure(&conn)?;
    let tx = conn.transaction()?;
    tx.execute_batch(SCHEMA)?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('version', ?1)",
        [version],
    )?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('epoch', ?1)",
        [new_epoch().to_string()],
    )?;
    tx.commit()?;
    Ok(conn)
}

/// A random projection epoch for a new cache: at most 2^52, so it stays
/// exact as a JSON number everywhere, and never 0.
fn new_epoch() -> u64 {
    (ulid::Ulid::generate().random() as u64 & ((1 << 52) - 1)) | 1
}

/// The cache's projection epoch, chosen when the file was created: the
/// items' ordinals and contents hold for as long as it does.
pub fn epoch(conn: &Connection) -> rusqlite::Result<u64> {
    let value: String = conn.query_row("SELECT value FROM meta WHERE key = 'epoch'", [], |r| {
        r.get(0)
    })?;
    value
        .parse()
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

/// How a scope is keyed in the cache.
pub fn scope_key(scope: &ScopeId) -> String {
    serde_json::to_string(scope).expect("a scope serializes")
}

/// A reading connection to a cache [`open`] has created.
pub fn open_reader(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    crate::db::tune(&conn, 512, None)?;
    Ok(conn)
}

/// Where a session's projection stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    /// The run decoded last.
    pub run: RunSeq,
    /// Its next line: a line boundary in its `out.bin`.
    pub offset: u64,
    /// The run's end has been applied.
    pub ended: bool,
    /// The engine's state at that point, as JSON.
    pub state: String,
}

/// Where a projection stood earlier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub at: MarkAt,
    /// The ordinal the next new item took.
    pub next_item: ItemSeq,
    /// The engine's state there, as [`Checkpoint::state`].
    pub state: String,
}

/// The place of a [`Mark`] in a session's evidence, in its order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MarkAt {
    pub run: RunSeq,
    /// The `obs_seq` all of the run's evidence before is decoded, and none
    /// from it on; `None` once the run's end is applied.
    before: Before,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Before {
    Seq(u64),
    /// Past the run's end.
    Next,
}

impl MarkAt {
    /// Right before the evidence numbered `seq` of `run`.
    pub fn before(run: RunSeq, seq: u64) -> Self {
        Self {
            run,
            before: Before::Seq(seq),
        }
    }

    /// After the end of `run`.
    pub fn end(run: RunSeq) -> Self {
        Self {
            run,
            before: Before::Next,
        }
    }

    fn column(self) -> i64 {
        match self.before {
            Before::Seq(seq) => seq as i64,
            Before::Next => MARK_END,
        }
    }
}

fn unpacked(state: &[u8]) -> std::io::Result<String> {
    std::io::read_to_string(zstd::Decoder::new(state)?)
}

/// The latest mark of `session` at `at`, or after the end of a run before
/// `at`'s: those [`Writer::go_back`] can take it to for `at`.
pub fn mark_for(conn: &Connection, session: &str, at: MarkAt) -> rusqlite::Result<Option<Mark>> {
    conn.query_row(
        "SELECT run, before_seq, next_item, state FROM projection_marks \
         WHERE session_id = ?1 AND (run = ?2 AND before_seq = ?3 OR run < ?2 AND before_seq = ?4) \
         ORDER BY run DESC LIMIT 1",
        params![session, at.run.0, at.column(), MARK_END],
        |r| {
            let run = RunSeq(r.get(0)?);
            Ok(Mark {
                at: match r.get(1)? {
                    MARK_END => MarkAt::end(run),
                    seq => MarkAt::before(run, seq as u64),
                },
                next_item: ItemSeq(r.get::<_, i64>(2)? as u64),
                state: unpacked(r.get_ref(3)?.as_blob()?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(3, Type::Blob, e.into())
                })?,
            })
        },
    )
    .optional()
}

pub fn checkpoint(conn: &Connection, session: &str) -> rusqlite::Result<Option<Checkpoint>> {
    conn.query_row(
        "SELECT run, out_offset, run_ended, state FROM projection_meta WHERE session_id = ?1",
        [session],
        |r| {
            Ok(Checkpoint {
                run: RunSeq(r.get(0)?),
                offset: r.get::<_, i64>(1)? as u64,
                ended: r.get(2)?,
                state: r.get(3)?,
            })
        },
    )
    .optional()
}

/// A forward page, with the actor's newer rows taking precedence. The first
/// item always fits so a reader can advance past an oversized message.
pub fn items(
    conn: &Connection,
    session: &str,
    after: Option<ItemSeq>,
    limit: usize,
    max_bytes: usize,
    mut newer: BTreeMap<ItemSeq, &Item>,
) -> Result<Vec<(ItemSeq, Item)>, String> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT seq, item FROM timeline_items WHERE session_id = ?1 AND seq > ?2 \
             ORDER BY seq LIMIT ?3",
        )
        .map_err(|e| e.to_string())?;
    let after = after.map_or(-1, |s| s.0 as i64);
    let rows = stmt
        .query(params![session, after, limit as i64])
        .map_err(|e| e.to_string())?;
    let mut committed = ItemRows(rows);
    let mut cached = committed.next_row()?;
    let mut remaining = max_bytes;
    let mut page = Vec::new();
    while page.len() < limit {
        let cached_seq = cached.as_ref().map(|row| row.seq);
        let next = newer.first_key_value().map(|(&seq, _)| seq);
        let Some(seq) = cached_seq.into_iter().chain(next).min() else {
            break;
        };
        let item = match newer.remove(&seq) {
            Some(item) => Cow::Borrowed(item),
            None => Cow::Owned(cached.as_ref().unwrap().decode()?),
        };
        let bytes = chasm_protocol::wire::json_len(&*item).unwrap_or(0);
        if bytes > remaining && !page.is_empty() {
            break;
        }
        page.push((seq, item.into_owned()));
        remaining = remaining.saturating_sub(bytes);
        if remaining == 0 {
            break;
        }
        if cached_seq == Some(seq) {
            cached = committed.next_row()?;
        }
    }
    Ok(page)
}

/// The IDs of the session's items from `from` on, in no order.
pub fn ids(conn: &Connection, session: &str, from: ItemSeq) -> rusqlite::Result<Vec<ItemId>> {
    // The index has both columns, so no item's text is read.
    conn.prepare_cached(
        "SELECT item_id FROM timeline_items INDEXED BY timeline_items_id \
         WHERE session_id = ?1 AND seq >= ?2",
    )?
    .query_map(params![session, from.0 as i64], |r| {
        r.get(0).map(ItemId::stored)
    })?
    .collect()
}

/// Every user message of the session in timeline order, the actor's newer
/// rows taking precedence as in [`items`], without reading the others: only
/// a user message's ID starts with `user:` ([`chasm_model::ItemId::user`]).
pub fn user_messages(
    conn: &Connection,
    session: &str,
    newer: BTreeMap<ItemSeq, &Item>,
) -> Result<Vec<(ItemSeq, Item)>, String> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT seq, item FROM timeline_items INDEXED BY timeline_items_id \
             WHERE session_id = ?1 AND item_id >= 'user:' AND item_id < 'user;'",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = ItemRows(stmt.query([session]).map_err(|e| e.to_string())?);
    let mut found = BTreeMap::new();
    while let Some(row) = rows.next_row()? {
        if !newer.contains_key(&row.seq) {
            found.insert(row.seq, row.decode()?);
        }
    }
    for (seq, item) in newer {
        if matches!(item.body, ItemBody::UserMessage { .. }) {
            found.insert(seq, item.clone());
        }
    }
    Ok(found.into_iter().collect())
}

/// Read committed items of one scope before `before`, newest first.
/// The cursor borrows the statement for the duration of the read.
pub fn scope_items<T>(
    conn: &Connection,
    session: &str,
    scope: &ScopeId,
    before: Option<ItemSeq>,
    read: impl FnOnce(ItemRows<'_>) -> Result<T, String>,
) -> Result<T, String> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT seq, item FROM timeline_items \
             WHERE session_id = ?1 AND scope = ?2 AND seq < ?3 \
             ORDER BY seq DESC",
        )
        .map_err(|e| e.to_string())?;
    let before = before.map_or(i64::MAX, |s| s.0 as i64);
    let rows = stmt
        .query(params![session, scope_key(scope), before])
        .map_err(|e| e.to_string())?;
    read(ItemRows(rows))
}

pub struct ItemRows<'a>(rusqlite::Rows<'a>);

/// A window can compare positions without decoding a shadowed or older item.
pub struct ItemRow<'a> {
    pub seq: ItemSeq,
    row: &'a rusqlite::Row<'a>,
}

impl ItemRows<'_> {
    pub fn next_row(&mut self) -> Result<Option<ItemRow<'_>>, String> {
        let Some(row) = self.0.next().map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let seq = row.get::<_, i64>(0).map_err(|e| e.to_string())?;
        Ok(Some(ItemRow {
            seq: ItemSeq(seq as u64),
            row,
        }))
    }
}

impl ItemRow<'_> {
    pub fn decode(&self) -> Result<Item, String> {
        let value = self.row.get_ref(1).map_err(|e| e.to_string())?;
        let json = value.as_str().map_err(|e| e.to_string())?;
        chasm_protocol::wire::from_json_str(json).map_err(|e| format!("item {}: {e}", self.seq.0))
    }
}

/// Reads the committed `SubagentReport` text for each ordinal in `seqs`.
pub fn report_texts(
    conn: &Connection,
    session: &str,
    seqs: &[ItemSeq],
) -> Result<Vec<(ItemSeq, Option<String>)>, String> {
    let mut stmt = conn
        .prepare_cached("SELECT item FROM timeline_items WHERE session_id = ?1 AND seq = ?2")
        .map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(seqs.len());
    for &seq in seqs {
        let json: Option<String> = stmt
            .query_row(params![session, seq.0 as i64], |r| r.get(0))
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(json) = json {
            let item: Item = chasm_protocol::wire::from_json_str(&json)
                .map_err(|e| format!("item {}: {e}", seq.0))?;
            if let ItemBody::SubagentReport { text, .. } = item.body {
                out.push((seq, text));
            }
        }
    }
    Ok(out)
}

/// The committed item `id` of `session`, if any.
pub fn item(conn: &Connection, session: &str, id: &str) -> Result<Option<(ItemSeq, Item)>, String> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT seq, item FROM timeline_items WHERE session_id = ?1 AND item_id = ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query(params![session, id])
        .map_err(|e| e.to_string())?;
    let mut rows = ItemRows(rows);
    let mut found = None;
    while let Some(row) = rows.next_row()? {
        found = Some((row.seq, row.decode()?));
    }
    Ok(found)
}

/// Committed items of `session` by scope key, and the highest ordinal.
pub fn counts(
    conn: &Connection,
    session: &str,
) -> rusqlite::Result<(HashMap<String, u64>, Option<ItemSeq>)> {
    let mut stmt = conn.prepare_cached(
        "SELECT scope, COUNT(*), MAX(seq) FROM timeline_items WHERE session_id = ?1 \
         GROUP BY scope",
    )?;
    let mut counts = HashMap::new();
    let mut max: Option<ItemSeq> = None;
    let rows = stmt.query_map([session], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)? as u64,
            r.get::<_, i64>(2)? as u64,
        ))
    })?;
    for row in rows {
        let (scope, n, top) = row?;
        counts.insert(scope, n);
        max = max.max(Some(ItemSeq(top)));
    }
    Ok((counts, max))
}

/// The actor serves these rows until the writer confirms their commit.
pub(crate) type Batch = Arc<Vec<(ItemSeq, Item)>>;

enum Cmd {
    /// Upserts `rows` and sets the session's checkpoint, in one
    /// transaction.
    Commit {
        session: String,
        rows: Batch,
        checkpoint: Checkpoint,
        /// Where to keep the checkpoint as a [`Mark`] too, with the
        /// ordinal of the next item.
        mark: Option<(MarkAt, ItemSeq)>,
        /// Every earlier commit of the session was answered when it was
        /// sent, so it holds every row a failed one didn't write.
        settled: bool,
        done: Sender<Result<(), String>>,
    },
    /// Takes the session back to where `mark` stands: deletes its items and
    /// marks after it, and sets `rows` and the checkpoint.
    GoBack {
        session: String,
        mark: (MarkAt, ItemSeq),
        rows: Vec<(ItemSeq, Item)>,
        checkpoint: Checkpoint,
        done: Sender<Result<(), String>>,
    },
    /// Deletes the session's items, marks and checkpoint; with `gone`, the
    /// session's later commits are dropped.
    Clear {
        session: String,
        gone: bool,
        done: Sender<Result<(), String>>,
    },
    /// Answers once every command before it is done.
    Flush(Sender<()>),
}

/// Commands queued for the writer before senders wait.
const QUEUE: usize = 64;

/// The thread that writes the cache, for every session's actor, in the
/// order commands are sent. After a session's commit fails, its commits are
/// refused until a settled one, so the cache never holds a checkpoint past
/// rows it lacks.
#[derive(Clone)]
pub struct Writer {
    tx: SyncSender<Cmd>,
}

impl Writer {
    pub fn spawn(conn: Connection) -> Self {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        thread::spawn(move || write_loop(conn, rx));
        Self { tx }
    }

    /// Queues a commit of `rows` with the session's checkpoint, in one
    /// transaction, and answers whether it was written; `settled` if every
    /// earlier commit of the session was answered. With `mark`, the
    /// checkpoint is kept as one too. A stopped writer drops the answer.
    pub fn commit(
        &self,
        session: &str,
        rows: Batch,
        checkpoint: Checkpoint,
        mark: Option<(MarkAt, ItemSeq)>,
        settled: bool,
    ) -> Receiver<Result<(), String>> {
        let (done, answer) = mpsc::channel();
        let _ = self.tx.send(Cmd::Commit {
            session: session.to_owned(),
            rows,
            checkpoint,
            mark,
            settled,
            done,
        });
        answer
    }

    /// Takes the session back to the mark at `mark`, whose next item is
    /// given: its later items and marks go, `rows` are set in place of
    /// what they became since, and `checkpoint` is where it stands, all in
    /// one transaction.
    pub fn go_back(
        &self,
        session: &str,
        mark: (MarkAt, ItemSeq),
        rows: Vec<(ItemSeq, Item)>,
        checkpoint: Checkpoint,
    ) -> Result<(), String> {
        let (done, answer) = mpsc::channel();
        let cmd = Cmd::GoBack {
            session: session.to_owned(),
            mark,
            rows,
            checkpoint,
            done,
        };
        let stopped = || "the cache writer has stopped".to_owned();
        self.tx.send(cmd).map_err(|_| stopped())?;
        answer.recv().map_err(|_| stopped())?
    }

    /// Deletes the session's items and checkpoint.
    pub fn clear(&self, session: &str) -> Result<(), String> {
        self.send_clear(session, false)
    }

    /// Deletes the items and checkpoint of `session`, which is gone, and
    /// drops its later commits: its actor may commit once more as it stops.
    pub fn discard(&self, session: &str) -> Result<(), String> {
        self.send_clear(session, true)
    }

    fn send_clear(&self, session: &str, gone: bool) -> Result<(), String> {
        let (done, answer) = mpsc::channel();
        let cmd = Cmd::Clear {
            session: session.to_owned(),
            gone,
            done,
        };
        let stopped = || "the cache writer has stopped".to_owned();
        self.tx.send(cmd).map_err(|_| stopped())?;
        answer.recv().map_err(|_| stopped())?
    }

    /// Waits until every command sent before is done.
    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Cmd::Flush(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
}

/// How long the cache writer waits while idle before releasing SQLite page cache.
const WRITER_IDLE_RELEASE: Duration = Duration::from_secs(60);

fn write_loop(mut conn: Connection, rx: Receiver<Cmd>) {
    let mut failed = HashSet::new();
    let mut gone = HashSet::new();
    let mut dirty = false;
    loop {
        let cmd = if dirty {
            match rx.recv_timeout(WRITER_IDLE_RELEASE) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = conn.release_memory();
                    dirty = false;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => return,
            }
        };
        dirty = true;
        match cmd {
            Cmd::Flush(done) => {
                let _ = done.send(());
            }
            Cmd::Clear {
                session,
                gone: discarded,
                done,
            } => {
                failed.remove(&session);
                if discarded {
                    gone.insert(session.clone());
                }
                let cleared = conn.execute_batch("BEGIN").and_then(|()| {
                    conn.execute(
                        "DELETE FROM timeline_items WHERE session_id = ?1",
                        [&session],
                    )?;
                    conn.execute(
                        "DELETE FROM projection_meta WHERE session_id = ?1",
                        [&session],
                    )?;
                    conn.execute(
                        "DELETE FROM projection_marks WHERE session_id = ?1",
                        [&session],
                    )?;
                    conn.execute_batch("COMMIT")
                });
                if cleared.is_err() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                let _ = done.send(cleared.map_err(|e| e.to_string()));
            }
            Cmd::GoBack {
                session,
                mark,
                rows,
                checkpoint,
                done,
            } => {
                let went = if gone.contains(&session) {
                    Err("the session is gone".into())
                } else if failed.contains(&session) {
                    Err("an earlier commit of the session failed".into())
                } else {
                    go_back(&mut conn, &session, mark, &rows, &checkpoint)
                };
                let _ = done.send(went);
            }
            Cmd::Commit {
                session,
                rows,
                checkpoint,
                mark,
                settled,
                done,
            } => {
                let written = if gone.contains(&session) {
                    Ok(())
                } else if settled || !failed.contains(&session) {
                    commit(&mut conn, &session, &rows, &checkpoint, mark)
                } else {
                    Err("an earlier commit of the session failed".into())
                };
                if written.is_ok() {
                    failed.remove(&session);
                } else {
                    failed.insert(session);
                }
                drop(rows);
                let _ = done.send(written);
            }
        }
    }
}

fn commit(
    conn: &mut Connection,
    session: &str,
    rows: &[(ItemSeq, Item)],
    checkpoint: &Checkpoint,
    mark: Option<(MarkAt, ItemSeq)>,
) -> Result<(), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    put(&tx, session, rows, checkpoint)?;
    if let Some((at, next_item)) = mark {
        set_mark(&tx, session, at, next_item, &checkpoint.state).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())
}

fn go_back(
    conn: &mut Connection,
    session: &str,
    (at, next_item): (MarkAt, ItemSeq),
    rows: &[(ItemSeq, Item)],
    checkpoint: &Checkpoint,
) -> Result<(), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM timeline_items WHERE session_id = ?1 AND seq >= ?2",
        params![session, next_item.0 as i64],
    )
    .and_then(|_| {
        tx.execute(
            "DELETE FROM projection_marks \
             WHERE session_id = ?1 AND (run, before_seq) > (?2, ?3)",
            params![session, at.run.0, at.column()],
        )
    })
    .map_err(|e| e.to_string())?;
    put(&tx, session, rows, checkpoint)?;
    tx.commit().map_err(|e| e.to_string())
}

/// Keeps the state `state` as the mark at `at`, and only the latest
/// [`MARKS_KEPT`] of its kind.
fn set_mark(
    tx: &Connection,
    session: &str,
    at: MarkAt,
    next_item: ItemSeq,
    state: &str,
) -> rusqlite::Result<()> {
    let state = zstd::bulk::compress(state.as_bytes(), 1)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    tx.prepare_cached(
        "INSERT OR REPLACE INTO projection_marks (session_id, run, before_seq, next_item, state) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        session,
        at.run.0,
        at.column(),
        next_item.0 as i64,
        state
    ])?;
    tx.prepare_cached(
        "DELETE FROM projection_marks WHERE rowid IN ( \
           SELECT rowid FROM projection_marks \
           WHERE session_id = ?1 AND (before_seq = ?2) = ?3 \
           ORDER BY run DESC, before_seq DESC LIMIT -1 OFFSET ?4)",
    )?
    .execute(params![
        session,
        MARK_END,
        at.column() == MARK_END,
        MARKS_KEPT as i64
    ])
    .map(drop)
}

/// Upserts `rows` and sets the session's checkpoint.
fn put(
    tx: &Connection,
    session: &str,
    rows: &[(ItemSeq, Item)],
    checkpoint: &Checkpoint,
) -> Result<(), String> {
    let mut upsert = tx
        .prepare_cached(
            "INSERT OR REPLACE INTO timeline_items (session_id, seq, item_id, scope, item) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(|e| e.to_string())?;
    for (seq, item) in rows {
        let json = chasm_protocol::wire::to_json_string(item).map_err(|e| e.to_string())?;
        upsert
            .execute(params![
                session,
                seq.0 as i64,
                item.id.as_str(),
                scope_key(&item.scope),
                json
            ])
            .map_err(|e| e.to_string())?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO projection_meta (session_id, run, out_offset, run_ended, state) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            session,
            checkpoint.run.0,
            checkpoint.offset as i64,
            checkpoint.ended,
            checkpoint.state
        ],
    )
    .map(drop)
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use chasm_model::ItemStatus;

    use super::*;

    fn item(n: u32) -> Item {
        Item {
            id: ItemId::user(&format!("u{n}")),
            scope: ScopeId::Main {},
            parent: None,
            turn: None,
            status: ItemStatus::Complete,
            at_ms: n as i64,
            body: ItemBody::UserMessage {
                attachments: Vec::new(),
                text: format!("m{n}"),
                action: None,
                source: None,
                steers: None,
            },
        }
    }

    #[test]
    fn commits_and_reads_back_and_another_version_starts_over() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(CACHE_FILE);
        let writer = Writer::spawn(open(&path, "1").unwrap());
        let at = Checkpoint {
            run: RunSeq(2),
            offset: 40,
            ended: false,
            state: "{}".into(),
        };
        let rows: Batch = Arc::new((0..3).map(|n| (ItemSeq(n as u64), item(n))).collect());
        let first = writer.commit("S", rows.clone(), at.clone(), None, true);
        // A later commit of the same ordinal replaces the row.
        let second = writer.commit(
            "S",
            Arc::new(vec![(ItemSeq(1), item(9))]),
            at.clone(),
            None,
            false,
        );
        assert_eq!(first.recv().unwrap(), Ok(()));
        assert_eq!(Arc::strong_count(&rows), 1);
        assert_eq!(second.recv().unwrap(), Ok(()));
        let reader = open_reader(&path).unwrap();
        assert_eq!(checkpoint(&reader, "S").unwrap(), Some(at));
        assert_eq!(checkpoint(&reader, "T").unwrap(), None);
        let got = items(&reader, "S", None, 10, usize::MAX, BTreeMap::new()).unwrap();
        assert_eq!(
            got,
            [
                (ItemSeq(0), item(0)),
                (ItemSeq(1), item(9)),
                (ItemSeq(2), item(2))
            ]
        );
        assert_eq!(
            items(
                &reader,
                "S",
                Some(ItemSeq(0)),
                1,
                usize::MAX,
                BTreeMap::new()
            )
            .unwrap(),
            [(ItemSeq(1), item(9))]
        );
        drop((reader, writer));

        let same = open(&path, "1").unwrap();
        assert!(checkpoint(&same, "S").unwrap().is_some());
        drop(same);
        let other = open(&path, "2").unwrap();
        assert!(checkpoint(&other, "S").unwrap().is_none());
        assert!(
            items(&other, "S", None, 10, usize::MAX, BTreeMap::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn forward_pages_skip_shadowed_rows_and_stop_decoding_at_the_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let db = open(&tmp.path().join(CACHE_FILE), "1").unwrap();
        let first = item(0);
        let second = item(1);
        let third = item(2);
        let bytes = |item: &Item| serde_json::to_vec(item).unwrap().len();
        // Invalid JSON makes any attempt to decode these rows fail.
        db.execute_batch(
            "INSERT INTO timeline_items VALUES
                ('S', 0, 'old', '', 'invalid'), ('S', 3, 'later', '', 'invalid')",
        )
        .unwrap();
        db.execute(
            "INSERT INTO timeline_items VALUES ('S', 2, 'two', '', ?1)",
            [serde_json::to_string(&third).unwrap()],
        )
        .unwrap();
        let read = |limit, budget| {
            let newer = BTreeMap::from([(ItemSeq(0), &first), (ItemSeq(1), &second)]);
            items(&db, "S", None, limit, budget, newer)
        };
        assert!(read(0, 0).unwrap().is_empty());
        assert_eq!(read(4, 0).unwrap(), [(ItemSeq(0), item(0))]);
        let two = bytes(&first) + bytes(&second);
        assert_eq!(read(4, two - 1).unwrap().len(), 1);
        let all = [
            (ItemSeq(0), item(0)),
            (ItemSeq(1), item(1)),
            (ItemSeq(2), item(2)),
        ];
        assert_eq!(read(3, usize::MAX).unwrap(), all);
        assert_eq!(read(4, two + bytes(&third)).unwrap(), all);
        assert!(read(4, usize::MAX).is_err());
    }

    /// The user messages are those [`items`] has, a newer row in place of
    /// the one it replaces, and no other item is decoded.
    #[test]
    fn user_messages_are_the_timelines_without_reading_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(CACHE_FILE);
        let writer = Writer::spawn(open(&path, "1").unwrap());
        let at = Checkpoint {
            run: RunSeq(1),
            offset: 0,
            ended: false,
            state: "{}".into(),
        };
        let mut note = item(3);
        note.id = ItemId::fork_note();
        note.body = ItemBody::Reasoning { text: "hm".into() };
        // Their IDs don't sort as they came.
        let rows = vec![
            (ItemSeq(0), item(7)),
            (ItemSeq(1), item(5)),
            (ItemSeq(2), note.clone()),
            (ItemSeq(3), item(6)),
        ];
        let done = writer.commit("S", Arc::new(rows), at.clone(), None, true);
        done.recv().unwrap().unwrap();
        let other = writer.commit("T", Arc::new(vec![(ItemSeq(0), item(1))]), at, None, true);
        other.recv().unwrap().unwrap();
        let db = open_reader(&path).unwrap();
        let (changed, late) = (item(8), item(9));
        let newer = || {
            BTreeMap::from([
                (ItemSeq(1), &changed),
                (ItemSeq(3), &note),
                (ItemSeq(4), &late),
            ])
        };
        for newer in [BTreeMap::new(), newer()] {
            let mut all = items(&db, "S", None, 10, usize::MAX, newer.clone()).unwrap();
            all.retain(|(_, i)| matches!(i.body, ItemBody::UserMessage { .. }));
            assert_eq!(user_messages(&db, "S", newer).unwrap(), all);
        }
        drop((db, writer));
        let db = open(&path, "1").unwrap();
        db.execute(
            "UPDATE timeline_items SET item = 'invalid' WHERE seq = 2",
            [],
        )
        .unwrap();
        assert_eq!(user_messages(&db, "S", newer()).unwrap().len(), 3);
    }
}
