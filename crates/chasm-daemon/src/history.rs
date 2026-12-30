//! Search over every harness's past sessions, chasm-started or not.
//!
//! An indexer thread keeps `history.sqlite` in the data directory up to
//! date with the harnesses' transcripts ([`chasm_history::index`]), at
//! utility priority: once recovery has finished it lists and reads them
//! all, then reads each transcript as the directories it watches
//! ([`crate::history_watch`]) say it changed. It lists every transcript
//! again every [`BACKSTOP`], for changes a watcher missed, and every
//! [`TICK`] while a directory goes unwatched. A search thread answers
//! [`FetchReq::SearchHistory`], [`FetchReq::BrowseHistory`],
//! [`FetchReq::HistorySession`], [`FetchReq::HistoryMessages`] and
//! [`FetchReq::HistoryDeletion`]: when
//! requests queue up, it answers only each connection's latest of each
//! kind and fails the rest as superseded. A harness's session a chasm
//! session runs (`provider_sessions`) is found as that chasm session.
//! Deleting a session ([`crate::history_delete`]) moves its files and
//! forgets it on the indexer thread, between syncs ([`History::delete`]).
//!
//! Before each sync the indexer reads on in the logs of
//! `history.hidden_sources`, hiding the sessions other tools started
//! ([`chasm_history::index::hidden`]), keeps the harness sessions chasm
//! runs (`provider_sessions`) from ever being hidden, and hides those its
//! side chats run of their own, which their panes show instead.
//!
//! [`FetchReq::SearchHistory`]: chasm_protocol::FetchReq::SearchHistory
//! [`FetchReq::BrowseHistory`]: chasm_protocol::FetchReq::BrowseHistory
//! [`FetchReq::HistorySession`]: chasm_protocol::FetchReq::HistorySession
//! [`FetchReq::HistoryMessages`]: chasm_protocol::FetchReq::HistoryMessages
//! [`FetchReq::HistoryDeletion`]: chasm_protocol::FetchReq::HistoryDeletion

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use chasm_config::HiddenSource;
use chasm_core::channel::ChannelPaths;
use chasm_history::index::{self, INDEX_FILE, Index, Searcher, SyncOptions, SyncStats};
use chasm_history::{Adapter, Changes, Harness, Role, SessionRef, Stores};
use chasm_model::SessionId;
use chasm_protocol::{
    FetchBody, FetchError, FetchReq, HistoryCursor, HistoryHit, HistoryMessage, HistoryOrder,
    HistorySnippet, HistoryTool,
};
use rusqlite::{Connection, OpenFlags};

use crate::history_owners::Owners;
use crate::profile::Profile;
use crate::role::ORDINARY;

/// How often the indexer reads on in the hidden-session sources, asks
/// whose sessions are whose, and looks for transcript directories made,
/// replaced or no longer named.
const TICK: Duration = Duration::from_secs(5);
/// How often every transcript is listed again, for changes the watcher
/// missed.
const BACKSTOP: Duration = Duration::from_secs(600);
/// Changed transcripts are read once changes stopped this long...
const QUIET: Duration = Duration::from_millis(200);
/// ...or this long after the first, if they go on.
const SETTLE: Duration = Duration::from_secs(1);
/// Threads reading transcripts while indexing.
const READERS: usize = 2;
/// The most hits one search or browse returns.
const MAX_LIMIT: u32 = 100;
/// The most messages one `HistoryMessages` returns: 32 KiB each at most,
/// well inside a frame.
const MAX_MESSAGES: u32 = 100;

/// Why History can't fork `harness`'s sessions of `profile` (the default
/// profile's when unknown) into a chasm session; `None` when it can.
fn no_fork(
    config: &chasm_config::Config,
    harness: chasm_model::Harness,
    profile: Option<&str>,
) -> Option<String> {
    let profile = match profile {
        Some(id) => Profile::resolve(config, id),
        None => Profile::default_of(config),
    };
    let profile = match profile {
        Ok(profile) => profile,
        Err(reason) => return Some(reason),
    };
    crate::harness::startable(harness, &profile)
        .err()
        .map(|unavailable| unavailable.reason)
}

/// Answers one search.
pub(crate) type Reply = Box<dyn FnOnce(Result<FetchBody, FetchError>) + Send>;

struct Search {
    conn: u64,
    req: FetchReq,
    reply: Reply,
}

impl Search {
    /// Requests of one kind from one connection supersede each other.
    fn key(&self) -> (u64, std::mem::Discriminant<FetchReq>) {
        (self.conn, std::mem::discriminant(&self.req))
    }
}

/// What the indexer and the search thread share.
#[derive(Default)]
struct Flags {
    /// Only the latest published change per session needs indexing.
    titles: Mutex<HashMap<SessionId, Option<DisplayTitle>>>,
    /// The index file has its schema; searches may open it.
    opened: AtomicBool,
    /// The first sync has finished.
    indexed: AtomicBool,
    /// The index can't be opened: searches fail rather than wait.
    failed: AtomicBool,
    stop: AtomicBool,
    /// Set with `stop`, and when a [`Command`] is sent: a sync stops at
    /// its next commit so the command runs.
    interrupt: AtomicBool,
    /// Times every transcript was listed.
    #[cfg(test)]
    rescans: std::sync::atomic::AtomicUsize,
}

/// Work on the index between syncs.
type Command = Box<dyn FnOnce(&mut Index) + Send>;

/// What wakes the indexer thread.
enum Msg {
    Command(Command),
    /// A change below a directory watched.
    Changed(notify::Result<notify::Event>),
    /// chasmd is going away.
    Stop,
}

pub(crate) struct History {
    paths: ChannelPaths,
    searches: Sender<Search>,
    flags: Arc<Flags>,
    indexer: Once,
    commands: Sender<Msg>,
    /// The indexer's end of `commands`, until it starts.
    inbox: Mutex<Option<Receiver<Msg>>>,
    /// The directories Claude, Pi and Codex sessions are listed from.
    stores: Stores,
}

impl History {
    /// Starts the search thread. Nothing is indexed until [`Self::index`].
    pub(crate) fn start(paths: &ChannelPaths, settings: Arc<crate::config::Settings>) -> Self {
        let (searches, rx) = mpsc::channel();
        let flags = Arc::new(Flags::default());
        let stores = Stores::new(chasm_history::adapters::env_stores());
        let worker = SearchWorker {
            titles: HashMap::new(),
            titles_ready: false,
            index: paths.data_dir.join(INDEX_FILE),
            db: paths.data_dir.join(crate::db::DB_FILE),
            flags: flags.clone(),
            adapters: chasm_history::adapters_with(stores.clone()),
            searcher: None,
            chasm: None,
            settings,
        };
        thread::Builder::new()
            .name("history-search".into())
            .spawn(move || worker.run(rx))
            .expect("spawn the history search thread");
        let (commands, inbox) = mpsc::channel();
        Self {
            paths: paths.clone(),
            searches,
            flags,
            indexer: Once::new(),
            commands,
            inbox: Mutex::new(Some(inbox)),
            stores,
        }
    }

    /// Starts the indexer, once. `hidden` gives the sources of sessions to
    /// hide in force, and `owners` the directories to list sessions from
    /// and whose sessions are whose, before each sync; `None` once chasmd
    /// is going away.
    pub(crate) fn index(
        &self,
        hidden: impl Fn() -> Option<Vec<HiddenSource>> + Send + 'static,
        mut owners: impl FnMut() -> Option<Owners> + Send + 'static,
    ) {
        self.indexer.call_once(|| {
            let stores = self.stores.clone();
            let path = self.paths.data_dir.join(INDEX_FILE);
            let db = self.paths.data_dir.join(crate::db::DB_FILE);
            let flags = self.flags.clone();
            let inbox = self.inbox.lock().unwrap().take().expect("started once");
            let changes = self.commands.clone();
            thread::Builder::new()
                .name("history-index".into())
                .spawn(move || {
                    let mut hide = Hide {
                        sources: Box::new(hidden),
                        db,
                        chasm: None,
                        data_version: None,
                        kept: HashSet::new(),
                        unlisted: None,
                    };
                    let mut owners = || {
                        let owners = owners()?;
                        stores.set(owners.stores.clone());
                        Some(owners)
                    };
                    let adapters = chasm_history::adapters_with(stores.clone());
                    let dirs = crate::history_watch::Dirs::new(move |e| {
                        let _ = changes.send(Msg::Changed(e));
                    });
                    let indexer = Indexer {
                        flags: &flags,
                        inbox: &inbox,
                        dirs,
                        hide: &mut hide,
                        owners: &mut owners,
                    };
                    let tick = crate::test_time::or_env("CHASM_TEST_HISTORY_TICK_MS", TICK);
                    indexer.run(path, adapters, tick)
                })
                .expect("spawn the history indexer");
        });
    }

    /// Runs `work` on the indexer thread once its sync in flight has
    /// committed, so what `work` changes no sync reads back. Waits for the
    /// indexer to start; fails, with `work` not run, if it can't.
    pub(crate) fn between_syncs<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Index) -> R + Send + 'static,
    ) -> Result<R, String> {
        let (reply, answer) = mpsc::channel();
        let command: Command = Box::new(move |index| {
            let _ = reply.send(work(index));
        });
        self.commands
            .send(Msg::Command(command))
            .map_err(|_| "chasmd cannot open the history index".to_owned())?;
        // After sending: the indexer clears it before taking what was
        // sent, so a sync it starts once it took the command is cut short
        // at worst, and one it starts before waits for none.
        self.flags.interrupt.store(true, Ordering::Relaxed);
        answer
            .recv()
            .map_err(|_| "chasmd cannot open the history index".to_owned())
    }

    /// The directories sessions are listed from.
    pub(crate) fn stores(&self) -> Stores {
        self.stores.clone()
    }

    /// Whether every session was listed once, or never will be.
    pub(crate) fn settled(&self) -> bool {
        self.flags.indexed.load(Ordering::Acquire) || self.flags.failed.load(Ordering::Acquire)
    }

    /// Keep search in step with the names published to the sidebar.
    pub(crate) fn set_title(&self, id: SessionId, title: Option<DisplayTitle>) {
        self.flags.titles.lock().unwrap().insert(id, title);
    }

    /// Answers connection `conn`'s `SearchHistory`, `BrowseHistory` or
    /// `HistoryMessages` through `reply`.
    pub(crate) fn search(&self, conn: u64, req: FetchReq, reply: Reply) {
        let search = Search { conn, req, reply };
        if let Err(mpsc::SendError(search)) = self.searches.send(search) {
            (search.reply)(Err(FetchError::Internal {
                message: "the history search thread has stopped".into(),
            }));
        }
    }
}

impl Drop for History {
    fn drop(&mut self) {
        self.flags.stop.store(true, Ordering::Relaxed);
        self.flags.interrupt.store(true, Ordering::Relaxed);
        let _ = self.commands.send(Msg::Stop);
    }
}

/// Runs below the threads serving clients and agents.
pub(crate) fn lower_priority() {
    #[cfg(target_os = "macos")]
    // SAFETY: changes only the calling thread's QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
}

/// What the indexer hides, and what it never does.
struct Hide {
    sources: Box<dyn Fn() -> Option<Vec<HiddenSource>> + Send>,
    /// chasm.sqlite, opened read-only once it is there.
    db: PathBuf,
    chasm: Option<Connection>,
    /// `PRAGMA data_version` of `chasm` at the last clean sync, so idle ticks
    /// skip re-reading unchanged tables.
    data_version: Option<i64>,
    /// The sessions kept so far.
    kept: HashSet<(Harness, String)>,
    /// The sessions hidden as no ordinary chat's, once they are.
    unlisted: Option<HashSet<(Harness, String)>>,
}

impl Hide {
    /// Reads on in the hidden-session sources, keeps the harness sessions
    /// chasm took on since the last call, hides those its side chats and
    /// automations run and those its sessions left behind as they moved, and lists the ones
    /// that moved where they are now.
    fn sync(&mut self, index: &mut Index) {
        if self.chasm.is_none() {
            self.chasm = open_chasm(&self.db);
            self.data_version = None;
        }
        if let Some(chasm) = &self.chasm {
            let current = chasm
                .pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
                .ok();
            if current.is_none() || self.data_version != current {
                let read = || {
                    let mut unlisted = unlisted_runs(chasm)?;
                    unlisted.extend(left_behind(chasm)?);
                    Ok((chasm_runs(chasm)?, unlisted, crate::moves::places(chasm)?))
                };
                match read() {
                    Ok((runs, unlisted, places)) => {
                        let mut ok = true;
                        let new: Vec<_> = runs.difference(&self.kept).cloned().collect();
                        match index.keep(&new) {
                            Ok(_) => self.kept.extend(new),
                            Err(e) => {
                                ok = false;
                                eprintln!(
                                    "chasmd: cannot keep chasm's sessions in the history: {e}"
                                );
                            }
                        }
                        if self.unlisted.as_ref() != Some(&unlisted) {
                            match index.set_side_chats(&unlisted) {
                                Ok(()) => self.unlisted = Some(unlisted),
                                Err(e) => {
                                    ok = false;
                                    eprintln!("chasmd: cannot hide sessions from the history: {e}");
                                }
                            }
                        }
                        if let Err(e) = index.place(&places) {
                            ok = false;
                            eprintln!("chasmd: cannot place moved sessions in the history: {e}");
                        }
                        if ok {
                            self.data_version = current;
                        }
                    }
                    Err::<_, rusqlite::Error>(e) => {
                        eprintln!("chasmd: cannot read the sessions chasm runs: {e}");
                        self.chasm = None;
                        self.data_version = None;
                    }
                }
            }
        }
        let Some(sources) = (self.sources)() else {
            return;
        };
        if let Err(e) = index.sync_hidden(&sources) {
            eprintln!("chasmd: cannot read the hidden-session sources: {e}");
        }
    }
}

/// Every harness session an ordinary chat has run. A side chat's and an
/// automation's run's are hidden whatever is kept ([`unlisted_runs`]), and
/// keeping them would list them again once their rows are gone.
fn chasm_runs(chasm: &Connection) -> rusqlite::Result<HashSet<(Harness, String)>> {
    runs(
        chasm,
        &format!(
            "SELECT coalesce(s.harness, ?1), p.provider_session_id \
             FROM provider_sessions p JOIN sessions s ON s.session_id = p.session_id \
             WHERE {ORDINARY}"
        ),
    )
}

/// Every harness session a side chat or an automation's run has run: its
/// own, as a fork's are, never the parent's it continues (`resume_from`). The sessions its runs
/// logged count as well as those it was told of, as for
/// [`crate::history_delete`]'s owners. An automation's run's stay hidden
/// once it is deleted.
fn unlisted_runs(chasm: &Connection) -> rusqlite::Result<HashSet<(Harness, String)>> {
    runs_where(chasm, &format!("NOT {ORDINARY}"))
}

/// Those of [`unlisted_runs`] that an automation's run or a side chat of one
/// has run.
fn automation_runs(chasm: &Connection) -> rusqlite::Result<HashSet<(Harness, String)>> {
    runs_where(
        chasm,
        "(s.automation_run = 1 OR s.side_chat_of IN \
           (SELECT session_id FROM sessions WHERE automation_run = 1))",
    )
}

/// What the sessions `s` that are `which` have run, and deleted runs of
/// automations.
fn runs_where(chasm: &Connection, which: &str) -> rusqlite::Result<HashSet<(Harness, String)>> {
    runs(
        chasm,
        &format!(
            "SELECT coalesce(s.harness, ?1), p.provider_session_id \
             FROM provider_sessions p JOIN sessions s ON s.session_id = p.session_id \
             WHERE {which} \
             UNION \
             SELECT coalesce(s.harness, ?1), j.provider_session_id \
             FROM run_jsonl j JOIN sessions s ON s.session_id = j.session_id \
             WHERE {which} AND j.provider_session_id IS NOT NULL \
             UNION \
             SELECT d.harness, n.value FROM deleted_sessions d, json_each(d.natives) n \
             WHERE d.automation_run = 1"
        ),
    )
}

/// Every harness session a chasm session left behind as it moved: what it
/// went on in has all of it.
fn left_behind(chasm: &Connection) -> rusqlite::Result<HashSet<(Harness, String)>> {
    let left = crate::moves::LEFT_BEHIND;
    runs(
        chasm,
        &format!(
            "SELECT coalesce(s.harness, ?1), p.provider_session_id \
             FROM provider_sessions p JOIN sessions s ON s.session_id = p.session_id WHERE {left}"
        ),
    )
}

/// The harness sessions `sql` selects, as (harness, ID) with `?1` the
/// harness of a session that has none recorded.
fn runs(chasm: &Connection, sql: &str) -> rusqlite::Result<HashSet<(Harness, String)>> {
    let mut stmt = chasm.prepare_cached(sql)?;
    let rows = stmt.query_map([Harness::Claude.as_str()], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = HashSet::new();
    for row in rows {
        let (harness, id) = row?;
        if let Some(harness) = Harness::parse(&harness) {
            out.insert((harness, id));
        }
    }
    Ok(out)
}

/// The indexer thread.
struct Indexer<'a> {
    flags: &'a Flags,
    inbox: &'a Receiver<Msg>,
    dirs: crate::history_watch::Dirs,
    hide: &'a mut Hide,
    owners: &'a mut dyn FnMut() -> Option<Owners>,
}

impl Indexer<'_> {
    fn run(mut self, path: PathBuf, adapters: Vec<Box<dyn Adapter>>, tick: Duration) {
        lower_priority();
        let flags = self.flags;
        let mut index = match Index::open(&path, adapters) {
            Ok(index) => index,
            Err(e) => {
                eprintln!(
                    "chasmd: cannot open the history index {}: {e}",
                    path.display()
                );
                flags.failed.store(true, Ordering::Release);
                return;
            }
        };
        // Before any search: what was logged meanwhile stays hidden.
        self.hide.sync(&mut index);
        flags.opened.store(true, Ordering::Release);
        // What the sessions' profiles were last told from.
        let mut attributed: Option<Owners> = None;
        // Changes noted and not yet read, and when the first and last came.
        let mut changes = Changes::default();
        let mut first_change: Option<Instant> = None;
        let mut last_change = Instant::now();
        // Every transcript is to be listed: at first, and once what is
        // watched changed.
        let mut rescan = true;
        // A sync was cut short for a command, and goes on once it ran.
        let mut resume = false;
        // The next listing is due because a read failed, not for changes
        // a watcher missed.
        let mut retry = false;
        let mut next_rescan = Instant::now();
        let mut next_tick = Instant::now();
        while !flags.stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            let settled = first_change.map(|first| (last_change + QUIET).min(first + SETTLE));
            let due = resume || rescan || now >= next_rescan || settled.is_some_and(|s| now >= s);
            if due || now >= next_tick {
                next_tick = now + tick;
                // Before the sync: a session a tool started meanwhile is
                // hidden before its transcript is listed.
                self.hide.sync(&mut index);
                let owners = (self.owners)();
                // What the owners named is watched before it is listed.
                if self.dirs.update(&index.watched()) || self.dirs.blind() {
                    rescan = true;
                }
                let mut synced = None;
                if due || rescan {
                    let periodic = !rescan && !changes.rescan && !retry && now >= next_rescan;
                    let full = rescan || changes.rescan || now >= next_rescan;
                    let started = Instant::now();
                    let opts = SyncOptions {
                        readers: READERS,
                        stop: &flags.interrupt,
                        progress: &mut |_, _| {},
                    };
                    let result = if full {
                        #[cfg(test)]
                        flags.rescans.fetch_add(1, Ordering::Relaxed);
                        index.sync(opts).map(|s| (s, None))
                    } else {
                        index.sync_changes(&changes, opts)
                    };
                    // Cut short for a command, the sync goes on once it
                    // has run.
                    resume = flags.interrupt.swap(false, Ordering::Relaxed);
                    let indexed = flags.indexed.load(Ordering::Relaxed);
                    if !resume {
                        changes = Changes::default();
                        first_change = None;
                        retry = false;
                        let failed = result.as_ref().map_or(true, |(s, _)| s.failed > 0);
                        if full {
                            rescan = false;
                            let next = if result.is_ok() { BACKSTOP } else { tick };
                            next_rescan = Instant::now() + next;
                        } else if failed {
                            // What failed to read is read again by listing
                            // every transcript.
                            retry = true;
                            next_rescan = next_rescan.min(Instant::now() + tick);
                        }
                    }
                    if !resume || indexed {
                        match &result {
                            Ok((s, _)) if !indexed => eprintln!(
                                "chasmd: indexed the history in {:.1?}: {} files, {} read, {} failed",
                                started.elapsed(),
                                s.files,
                                s.appended + s.replaced,
                                s.failed
                            ),
                            // What the watcher missed.
                            Ok((s, _)) if periodic && s.changed() => eprintln!(
                                "chasmd: listing the history found {} files changed unseen",
                                s.appended + s.replaced + s.removed
                            ),
                            Ok(_) => {}
                            Err(e) => eprintln!("chasmd: cannot index the history: {e}"),
                        }
                        flags.indexed.store(true, Ordering::Release);
                    }
                    synced = Some(result);
                }
                self.attribute(&mut index, owners, synced, &mut attributed);
            }
            if index.owed_at().is_some_and(|at| Instant::now() >= at)
                && let Err(e) = index.write_owed()
            {
                eprintln!("chasmd: cannot index the history's latest messages: {e}");
            }
            let mut wake = next_tick.min(next_rescan);
            if let Some(owed) = index.owed_at() {
                wake = wake.min(owed);
            }
            if let Some(settled) =
                first_change.map(|first| (last_change + QUIET).min(first + SETTLE))
            {
                wake = wake.min(settled);
            }
            if resume {
                wake = Instant::now();
            }
            // Nothing runs that a command could cut short until the next
            // sync: a command sent before this is taken below, before any
            // sync, and one sent after sets it again.
            flags.interrupt.store(false, Ordering::Relaxed);
            let left = wake.saturating_duration_since(Instant::now());
            let mut msg = match self.inbox.recv_timeout(left) {
                Ok(msg) => Some(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            // Everything sent meanwhile, so no command waits behind a
            // change for a sync.
            while let Some(m) = msg {
                match m {
                    Msg::Command(command) => command(&mut index),
                    Msg::Changed(Ok(event)) if !event.need_rescan() => {
                        for path in &event.paths {
                            index.note(&self.dirs.named(path), &mut changes);
                        }
                        if !changes.is_empty() {
                            first_change.get_or_insert_with(Instant::now);
                            last_change = Instant::now();
                        }
                    }
                    // Changes, and directories made below one watched,
                    // may have been missed: everything is watched again
                    // and listed.
                    Msg::Changed(_) => {
                        self.dirs.reset();
                        rescan = true;
                    }
                    Msg::Stop => {}
                }
                msg = self.inbox.try_recv().ok();
            }
        }
    }

    /// Tells the sessions' profiles from `owners`: all of them when the
    /// owners changed or a sync changed the index without saying which
    /// sessions, else those a sync read or forgot files of.
    fn attribute(
        &self,
        index: &mut Index,
        owners: Option<Owners>,
        synced: Option<index::Result<(SyncStats, Option<Vec<i64>>)>>,
        attributed: &mut Option<Owners>,
    ) {
        let Some(owners) = owners else {
            return;
        };
        // Only when what it reads or the index changed: an idle sync
        // reads no session.
        let sessions = match synced {
            Some(Ok((s, _))) if !s.changed() => None,
            Some(Ok((_, Some(sessions)))) => Some(Some(sessions)),
            Some(_) => Some(None),
            None => None,
        };
        let told = match sessions {
            _ if attributed.as_ref() != Some(&owners) => index.attribute(|s| owners.owner(s)),
            Some(None) => index.attribute(|s| owners.owner(s)),
            Some(Some(ids)) => index.attribute_sessions(&ids, |s| owners.owner(s)),
            None => return,
        };
        match told {
            Ok(_) => *attributed = Some(owners),
            Err(e) => eprintln!("chasmd: cannot tell the history's sessions' profiles: {e}"),
        }
    }
}

/// chasm.sqlite at `path`, read-only.
fn open_chasm(path: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(path, flags)
        .and_then(|c| c.busy_timeout(Duration::from_secs(1)).map(|()| c))
        .inspect_err(|e| eprintln!("chasmd: cannot open the database to search: {e}"))
        .ok()
}

/// `messages`, a page of those before the message `before`, with the notes
/// of `moves` among them where they happened.
fn with_moves(
    moves: Vec<crate::moves::Move>,
    before: Option<i64>,
    earlier: bool,
    mut messages: Vec<HistoryMessage>,
) -> Vec<HistoryMessage> {
    let first = messages.first().map(|m| m.id).filter(|_| earlier);
    let notes = moves.into_iter().filter_map(|moved| {
        let id = Searcher::id_after(moved.at_ms);
        if before.is_some_and(|b| id >= b) || first.is_some_and(|f| id < f) {
            return None;
        }
        Some(HistoryMessage {
            id,
            user: false,
            at_ms: moved.at_ms,
            text: String::new(),
            tool: None,
            notice: Some(moved.notice()),
        })
    });
    messages.extend(notes);
    messages.sort_by_key(|m| m.id);
    messages
}

/// What the index answered, before hits are told how they continue.
enum Answer {
    /// Hits, and for a browse where the next page starts.
    Search(Vec<index::Hit>, Option<Option<HistoryCursor>>),
    Session(Option<Box<index::Hit>>),
    Messages(Option<index::Messages>),
    /// A message for the session's timeline to find.
    Message(Option<index::Message>),
}

/// The index's filter for a browse's, `archived` the sessions an archived
/// filter keeps.
fn browse_filter(
    filter: chasm_protocol::HistoryFilter,
    archived: Option<Vec<(Harness, String)>>,
) -> index::Filter {
    index::Filter {
        harness: filter.harness,
        since_ms: filter.since_ms,
        until_ms: filter.until_ms,
        scope: filter.scope.map(|scope| index::Scope {
            roots: (scope.include.into_iter().map(|r| (r, true)))
                .chain(scope.exclude.into_iter().map(|r| (r, false)))
                .collect(),
            exact: scope.exact,
            others: scope.others,
        }),
        mentions: filter.mentions,
        hidden: filter.hidden,
        profile: filter.profile,
        only: archived,
    }
}

pub(crate) struct DisplayTitle {
    pub profile: String,
    pub text: String,
}

/// Read ownership once per ranked search, including archived sessions, so
/// ranking and the action attached to each result see the same owner.
#[derive(Default)]
struct SearchOwners(HashMap<String, (Harness, SessionId, bool)>);

impl SearchOwners {
    fn read(db: &Connection) -> rusqlite::Result<Self> {
        let mut stmt = db.prepare_cached(&format!(
            "SELECT p.provider_session_id, coalesce(s.harness, 'claude'), s.session_id, \
             NOT EXISTS (SELECT 1 FROM dispositions d WHERE d.session_id=s.session_id AND d.kind='archived') \
             FROM provider_sessions p JOIN sessions s USING(session_id) \
             WHERE {ORDINARY} AND NOT EXISTS (SELECT 1 FROM session_rewinds r \
             WHERE r.session_id=s.session_id AND r.provider=p.provider_session_id) AND NOT {}",
            crate::moves::LEFT_BEHIND
        ))?;
        let mut rows = stmt.query([])?;
        let mut owners = Self::default();
        while let Some(row) = rows.next()? {
            if let Some(harness) = Harness::parse(&row.get::<_, String>(1)?)
                && let Ok(id) = row.get::<_, String>(2)?.parse()
            {
                owners.0.insert(row.get(0)?, (harness, id, row.get(3)?));
            }
        }
        Ok(owners)
    }

    fn get(&self, harness: Harness, native: &str) -> Option<(SessionId, bool)> {
        let &(h, id, open) = self.0.get(native)?;
        (h == harness).then_some((id, open))
    }

    /// The harness sessions whose chasm session is archived.
    fn archived(&self) -> Vec<(Harness, String)> {
        (self.0.iter())
            .filter(|(_, (.., open))| !open)
            .map(|(native, (harness, ..))| (*harness, native.clone()))
            .collect()
    }
}

struct SearchWorker {
    titles: HashMap<SessionId, DisplayTitle>,
    /// Whether this connection's temporary index reflects `titles`.
    titles_ready: bool,
    index: PathBuf,
    db: PathBuf,
    flags: Arc<Flags>,
    adapters: Vec<Box<dyn Adapter>>,
    searcher: Option<Searcher>,
    /// chasm.sqlite, read-only.
    chasm: Option<Connection>,
    settings: Arc<crate::config::Settings>,
}

impl SearchWorker {
    /// The publisher sends exactly the names shown to the user. Keep their FTS
    /// index local to this reader so renaming needs no transcript write or
    /// rescan. Resolve ownership at query time (a session can resume or rewind).
    fn title_matches(&mut self, query: &str) -> rusqlite::Result<Vec<index::TitleMatch>> {
        let changes = std::mem::take(&mut *self.flags.titles.lock().unwrap());
        let changed: Vec<_> = changes.keys().copied().collect();
        for (id, title) in changes {
            match title {
                Some(title) => self.titles.insert(id, title),
                None => self.titles.remove(&id),
            };
        }
        let rebuild = !self.titles_ready || self.chasm.is_none();
        if self.chasm.is_none() {
            self.chasm = open_chasm(&self.db);
        }
        let Some(db) = &mut self.chasm else {
            return Ok(Vec::new());
        };
        if rebuild || !changed.is_empty() {
            let tx = db.transaction()?;
            if rebuild {
                tx.execute_batch(
                    "CREATE VIRTUAL TABLE temp.names USING fts5(\
                     session_id UNINDEXED, title, tokenize = 'unicode61 remove_diacritics 2', prefix = '1 2 3');",
                )?;
            }
            {
                let mut insert = tx.prepare(
                    "INSERT OR REPLACE INTO temp.names(rowid, session_id, title) \
                     SELECT rowid, session_id, ?2 FROM sessions WHERE session_id = ?1",
                )?;
                let mut remove = tx.prepare("DELETE FROM temp.names WHERE session_id = ?1")?;
                let ids = if rebuild {
                    self.titles.keys().copied().collect()
                } else {
                    changed
                };
                for id in ids {
                    if let Some(title) = self.titles.get(&id) {
                        insert.execute([&id.to_string(), &title.text])?;
                    } else {
                        remove.execute([id.to_string()])?;
                    }
                }
            }
            tx.commit()?;
            self.titles_ready = true;
        }
        let phrases = index::title_phrases(query);
        if phrases.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = db.prepare_cached(&format!(
            "SELECT s.harness, p.provider_session_id, s.profile_id FROM temp.names n \
             JOIN sessions s ON s.session_id = n.session_id \
             JOIN provider_sessions p ON p.session_id = s.session_id \
             WHERE names MATCH ?1 AND {ORDINARY} AND NOT EXISTS (\
               SELECT 1 FROM session_rewinds r WHERE r.session_id = s.session_id \
               AND r.provider = p.provider_session_id) AND NOT {}",
            crate::moves::LEFT_BEHIND
        ))?;
        let mut matched = HashMap::new();
        for (i, phrase) in phrases.iter().enumerate() {
            let rows = stmt.query_map([phrase], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            for row in rows {
                matched
                    .entry(row?)
                    .or_insert_with(|| vec![false; phrases.len()])[i] = true;
            }
        }
        Ok(matched
            .into_iter()
            .map(|((harness, native_id, profile), found)| {
                let matched = (found.iter().enumerate())
                    .map(|(i, &found)| u32::from(found) << i)
                    .sum();
                let remaining = phrases
                    .iter()
                    .zip(found)
                    .filter_map(|(phrase, found)| (!found).then_some(phrase.as_str()))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                index::TitleMatch {
                    matched,
                    harness,
                    native_id,
                    profile,
                    remaining,
                }
            })
            .collect())
    }

    /// Answers each connection's latest request of each kind, in the
    /// order they were asked. What arrives meanwhile is taken in before
    /// every answer, so a request waiting its turn is replaced by a later
    /// one of its kind and connection.
    fn run(mut self, rx: Receiver<Search>) {
        type Key = (u64, std::mem::Discriminant<FetchReq>);
        let mut order = VecDeque::new();
        let mut latest: HashMap<Key, Search> = HashMap::new();
        fn take(next: Search, order: &mut VecDeque<Key>, latest: &mut HashMap<Key, Search>) {
            let key = next.key();
            match latest.insert(key, next) {
                Some(old) => (old.reply)(Err(FetchError::Superseded {})),
                None => order.push_back(key),
            }
        }
        while let Ok(first) = rx.recv() {
            take(first, &mut order, &mut latest);
            loop {
                while let Ok(next) = rx.try_recv() {
                    take(next, &mut order, &mut latest);
                }
                let Some(key) = order.pop_front() else {
                    break;
                };
                let search = latest.remove(&key).expect("queued");
                let body = self.answer(search.req);
                (search.reply)(body);
            }
        }
    }

    fn answer(&mut self, req: FetchReq) -> Result<FetchBody, FetchError> {
        let query = match &req {
            FetchReq::SearchHistory { query, .. } | FetchReq::BrowseHistory { query, .. } => {
                query.clone()
            }
            _ => String::new(),
        };
        let titles = if matches!(
            req,
            FetchReq::HistoryMessages { .. }
                | FetchReq::FindMessage { .. }
                | FetchReq::HistoryDeletion { .. }
        ) {
            Vec::new()
        } else {
            self.title_matches(&query).unwrap_or_else(|e| {
                eprintln!("chasmd: cannot search session titles: {e}");
                self.chasm = None;
                self.titles_ready = false;
                Vec::new()
            })
        };
        let indexing = !self.flags.indexed.load(Ordering::Acquire);
        if self.searcher.is_none() && self.flags.opened.load(Ordering::Acquire) {
            self.searcher = Searcher::open(&self.index)
                .inspect_err(|e| eprintln!("chasmd: cannot open the history index: {e}"))
                .ok();
        }
        let Some(searcher) = &self.searcher else {
            if self.flags.failed.load(Ordering::Acquire) {
                return Err(FetchError::Internal {
                    message: "chasmd cannot open the history index".into(),
                });
            }
            // Nothing is indexed yet.
            return match req {
                FetchReq::HistorySession { .. }
                | FetchReq::HistoryMessages { .. }
                | FetchReq::FindMessage { .. }
                | FetchReq::HistoryDeletion { .. } => Err(FetchError::NotFound {}),
                FetchReq::BrowseHistory { .. } => Ok(FetchBody::BrowseHistory {
                    hits: Vec::new(),
                    next: None,
                    indexing,
                }),
                _ => Ok(FetchBody::SearchHistory {
                    hits: Vec::new(),
                    indexing,
                }),
            };
        };
        if let FetchReq::HistoryDeletion { harness, native_id } = &req {
            if self.chasm.is_none() {
                self.chasm = open_chasm(&self.db);
                self.titles_ready = false;
            }
            let Some(chasm) = &self.chasm else {
                return Err(FetchError::Internal {
                    message: "chasmd cannot open its database".into(),
                });
            };
            let planned =
                crate::history_delete::plan(searcher, chasm, &self.adapters, *harness, native_id);
            return match planned {
                Ok(Some(plan)) => Ok(FetchBody::HistoryDeletion {
                    deletion: plan.deletion(),
                }),
                Ok(None) => Err(FetchError::NotFound {}),
                Err(e) => {
                    self.searcher = None;
                    self.chasm = None;
                    Err(FetchError::Internal {
                        message: format!("cannot read the history: {e}"),
                    })
                }
            };
        }
        // Known by its ID, but no more in the history than in its lists.
        if let FetchReq::HistorySession { harness, native_id }
        | FetchReq::HistoryMessages {
            harness, native_id, ..
        } = &req
        {
            if self.chasm.is_none() {
                self.chasm = open_chasm(&self.db);
                self.titles_ready = false;
            }
            let runs = (self.chasm.as_ref())
                .ok_or_else(|| "chasmd cannot open its database".to_owned())
                .and_then(|db| automation_runs(db).map_err(|e| e.to_string()))
                .map_err(|message| FetchError::Internal { message })?;
            if runs.contains(&(*harness, native_id.clone())) {
                return Err(FetchError::NotFound {});
            }
        }
        let asked = match &req {
            FetchReq::SearchHistory { profile, .. } => profile.as_ref(),
            FetchReq::BrowseHistory { filter, .. } => filter.profile.as_ref(),
            _ => None,
        };
        // Only a profile config.yaml sets shows its sessions.
        if asked.is_some_and(|p| !crate::ownership::known(&self.settings.config()).contains(p)) {
            return Err(FetchError::NotFound {});
        }
        let owners = if matches!(req, FetchReq::SearchHistory { .. }) && !query.trim().is_empty() {
            self.chasm.as_ref().and_then(|db| {
                SearchOwners::read(db)
                    .inspect_err(|e| eprintln!("chasmd: cannot read session owners: {e}"))
                    .ok()
            })
        } else {
            None
        };
        // Which are archived is chasm's to say, not the index's: without its
        // database the filter fails rather than list sessions that aren't.
        let archived = match &req {
            FetchReq::BrowseHistory { filter, .. } if filter.archived => {
                if self.chasm.is_none() {
                    self.chasm = open_chasm(&self.db);
                    self.titles_ready = false;
                }
                let read = (self.chasm.as_ref())
                    .ok_or_else(|| "chasmd cannot open its database".to_owned())
                    .and_then(|db| SearchOwners::read(db).map_err(|e| e.to_string()));
                match read {
                    Ok(owners) => Some(owners.archived()),
                    Err(e) => {
                        return Err(FetchError::Internal {
                            message: format!("cannot tell which sessions are archived: {e}"),
                        });
                    }
                }
            }
            _ => None,
        };
        let (moves, before) = match &req {
            FetchReq::HistoryMessages {
                harness,
                native_id,
                before,
                ..
            } => {
                if self.chasm.is_none() {
                    self.chasm = open_chasm(&self.db);
                    self.titles_ready = false;
                }
                let moves = (self.chasm.as_ref())
                    .and_then(|db| {
                        crate::moves::of_native(db, *harness, native_id)
                            .inspect_err(|e| eprintln!("chasmd: cannot read moves: {e}"))
                            .ok()
                    })
                    .unwrap_or_default();
                (moves, *before)
            }
            _ => (Vec::new(), None),
        };
        let answered = match req {
            FetchReq::SearchHistory {
                query,
                limit,
                profile,
            } => searcher
                .search_with_titles(
                    &query,
                    profile.as_deref(),
                    limit.min(MAX_LIMIT) as usize,
                    &titles,
                    |harness, native, profile| {
                        let (id, open) = owners.as_ref()?.get(harness, native)?;
                        let title = self
                            .titles
                            .get(&id)
                            .filter(|t| Some(t.profile.as_str()) == profile);
                        Some(index::SearchOwner {
                            id,
                            open,
                            title: title.map(|t| t.text.as_str()),
                        })
                    },
                )
                .map(|hits| Answer::Search(hits, None)),
            FetchReq::BrowseHistory {
                query,
                filter,
                after,
                limit,
                order,
            } => searcher
                .browse_with_titles(
                    &query,
                    &browse_filter(filter, archived),
                    match order {
                        HistoryOrder::Newest => index::Order::Newest,
                        HistoryOrder::Best => index::Order::Best,
                    },
                    after.map(|a| index::Position {
                        last_ms: a.last_ms,
                        id: a.id,
                        mentioning: a.mentioning,
                        score: a.score,
                    }),
                    limit.clamp(1, MAX_LIMIT) as usize,
                    &titles,
                )
                .map(|page| {
                    let next = page.next.map(|n| HistoryCursor {
                        last_ms: n.last_ms,
                        id: n.id,
                        mentioning: n.mentioning,
                        score: n.score,
                    });
                    Answer::Search(page.hits, Some(next))
                }),
            FetchReq::HistorySession { harness, native_id } => (searcher
                .session(harness, &native_id))
            .map(|hit| Answer::Session(hit.map(Box::new))),
            FetchReq::HistoryMessages {
                harness,
                native_id,
                before,
                limit,
                until,
            } => searcher
                .messages_page(
                    harness,
                    &native_id,
                    before,
                    limit.clamp(1, MAX_MESSAGES) as usize,
                    until,
                )
                .map(Answer::Messages),
            FetchReq::FindMessage {
                harness,
                native_id,
                message,
                ..
            } => searcher
                .message(harness, &native_id, message)
                .map(Answer::Message),
            other => {
                return Err(FetchError::Internal {
                    message: format!("not a history request: {other:?}"),
                });
            }
        };
        let answered = match answered {
            Ok(answered) => answered,
            Err(e) => {
                // Opened again next time, in case the index was rebuilt.
                self.searcher = None;
                return Err(FetchError::Internal {
                    message: format!("cannot read the history: {e}"),
                });
            }
        };
        let config = self.settings.config();
        Ok(match answered {
            Answer::Search(hits, page) => {
                let mut forks = HashMap::new();
                let hits = (hits.into_iter())
                    .map(|hit| {
                        let no_fork = (forks.entry((hit.harness, hit.profile.clone())))
                            .or_insert_with(|| {
                                no_fork(&config, hit.harness, hit.profile.as_deref())
                            })
                            .clone();
                        HistoryHit {
                            no_fork,
                            ..self.hit(hit, &query, owners.as_ref())
                        }
                    })
                    .collect();
                match page {
                    None => FetchBody::SearchHistory { hits, indexing },
                    Some(next) => FetchBody::BrowseHistory {
                        hits,
                        next,
                        indexing,
                    },
                }
            }
            Answer::Session(None) | Answer::Messages(None) | Answer::Message(None) => {
                return Err(FetchError::NotFound {});
            }
            Answer::Message(Some(m)) => FetchBody::HistoryMessages {
                messages: vec![HistoryMessage {
                    id: m.id,
                    user: m.role == Role::User,
                    at_ms: m.at_ms,
                    text: m.text,
                    tool: None,
                    notice: None,
                }],
                earlier: false,
            },
            Answer::Session(Some(hit)) => {
                let no_fork = no_fork(&config, hit.harness, hit.profile.as_deref());
                FetchBody::HistorySession {
                    hit: Box::new(HistoryHit {
                        no_fork,
                        ..self.hit(*hit, &query, None)
                    }),
                }
            }
            Answer::Messages(Some(page)) => FetchBody::HistoryMessages {
                messages: with_moves(
                    moves,
                    before,
                    page.earlier,
                    page.messages
                        .into_iter()
                        .filter_map(|m| {
                            let (text, tool, notice) = match m.role {
                                // A call that doesn't read is left out.
                                Role::Tool => {
                                    let call: chasm_history::ToolCall =
                                        serde_json::from_str(&m.text).ok()?;
                                    let tool = HistoryTool {
                                        tool: call.tool,
                                        name: call.name,
                                        input: call.input,
                                    };
                                    (String::new(), Some(tool), None)
                                }
                                Role::Notice => {
                                    let notice = serde_json::from_str(&m.text).ok()?;
                                    (String::new(), None, Some(notice))
                                }
                                Role::User | Role::Assistant => (m.text, None, None),
                            };
                            Some(HistoryMessage {
                                id: m.id,
                                user: m.role == Role::User,
                                at_ms: m.at_ms,
                                text,
                                tool,
                                notice,
                            })
                        })
                        .collect(),
                ),
                earlier: page.earlier,
            },
        })
    }

    fn hit(
        &mut self,
        mut hit: index::Hit,
        query: &str,
        owners: Option<&SearchOwners>,
    ) -> HistoryHit {
        let cwd = Some(hit.cwd.clone()).filter(|c| !c.is_empty());
        let (session, archived) = match owners {
            Some(owners) => match owners.get(hit.harness, &hit.native_id) {
                Some((id, true)) => (Some(id), None),
                Some((id, false)) => (None, Some(id)),
                None => (None, None),
            },
            None => match self.chasm_session(hit.harness, &hit.native_id) {
                Some(id) => (Some(id), None),
                None => (None, self.archived_session(hit.harness, &hit.native_id)),
            },
        };
        if let Some(id) = session.or(archived)
            && let Some(title) = self.titles.get(&id)
            && hit.profile.as_ref() == Some(&title.profile)
        {
            hit.set_title(&title.text, query);
        }
        let resume_command = self
            .adapters
            .iter()
            .find(|a| a.harness() == hit.harness)
            .map(|a| {
                chasm_history::shell_command(&a.resume(&SessionRef {
                    native_id: &hit.native_id,
                    cwd: cwd.as_deref(),
                    path: &hit.path,
                }))
            })
            .unwrap_or_default();
        let ranges = |m: Vec<(usize, usize)>| -> Vec<(u32, u32)> {
            m.into_iter().map(|(s, e)| (s as u32, e as u32)).collect()
        };
        HistoryHit {
            harness: hit.harness,
            native_id: hit.native_id,
            title: hit.title,
            title_matches: ranges(hit.title_matches),
            cwd,
            last_ms: hit.last_ms,
            snippet: hit.snippet.map(|s| HistorySnippet {
                user: s.role == Role::User,
                text: s.text,
                matches: ranges(s.matches),
                message: Some(s.message),
                find: s.find,
            }),
            missing: hit.missing,
            session,
            archived,
            path: if hit.harness == Harness::OpenCode {
                String::new()
            } else {
                hit.path.to_string_lossy().into_owned()
            },
            profile: hit.profile,
            counts: Some(chasm_protocol::HistoryCounts {
                prompts: hit.counts.prompts,
                replies: hit.counts.replies,
                tool_calls: hit.counts.tool_calls,
            }),
            resume_command,
            no_fork: None,
        }
    }

    /// The chasm session, not archived, that runs `harness`'s session
    /// `native_id` ([`crate::command::owner_of_provider_session`]); a
    /// archived one is [`Self::archived_session`].
    fn chasm_session(
        &mut self,
        harness: Harness,
        native_id: &str,
    ) -> Option<chasm_model::SessionId> {
        if self.chasm.is_none() {
            self.chasm = open_chasm(&self.db);
            self.titles_ready = false;
        }
        let found =
            crate::command::owner_of_provider_session(self.chasm.as_ref()?, harness, native_id);
        match found {
            Ok(id) => id,
            Err(e) => {
                eprintln!("chasmd: cannot look up {harness:?} session {native_id}: {e}");
                None
            }
        }
    }

    /// The archived chasm session that ran `harness`'s session `native_id`,
    /// if one did and none runs it unarchived.
    fn archived_session(
        &mut self,
        harness: Harness,
        native_id: &str,
    ) -> Option<chasm_model::SessionId> {
        let db = self.chasm.as_ref()?;
        crate::command::archived_owner_of_provider_session(db, harness, native_id).unwrap_or_else(
            |e| {
                eprintln!("chasmd: cannot look up archived {harness:?} session {native_id}: {e}");
                None
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    use chasm_history::adapters::Claude;
    use chasm_history::{Store, Stores};

    use super::*;

    fn claude_line(sid: &str, text: &str) -> String {
        format!(
            r#"{{"type":"user","sessionId":"{sid}","cwd":"/code/p","timestamp":"2026-01-01T00:00:00Z","message":{{"id":"{text}","content":"{text}"}}}}"#
        ) + "\n"
    }

    #[test]
    fn the_archived_filter_pages_the_whole_index_and_keeps_to_the_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(INDEX_FILE);
        let db = tmp.path().join("chasm.sqlite");
        let conn = crate::db::open(&db).unwrap();
        let mut index = Index::open(&path, vec![Box::new(Claude::at(tmp.path().into()))]).unwrap();
        // Every third is archived, of directories and projects long gone;
        // a chasm session runs every other.
        for n in 0..30 {
            let native = format!("a{n:02}");
            append(
                &tmp.path().join(format!("projects/-p/{native}.jsonl")),
                &claude_line(&native, "alpha"),
            );
            let id = format!("01JEB6R2A1B2C3D4E5F6G7H8{n:02}");
            conn.execute(
                "INSERT INTO sessions (session_id,profile_id,cwd,created_at,harness)
                VALUES (?1,'default','/gone',0,'claude')",
                [&id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO provider_sessions (provider_session_id,session_id) VALUES (?1,?2)",
                [&native, &id],
            )
            .unwrap();
            if n % 3 == 0 {
                conn.execute(
                    "INSERT INTO dispositions (session_id,generation,kind,since_ms,action_id)
                    VALUES (?1,1,'archived',1,?1)",
                    [&id],
                )
                .unwrap();
            }
        }
        append(
            &tmp.path().join("projects/-p/outside.jsonl"),
            &claude_line("outside", "alpha"),
        );
        index
            .sync(SyncOptions {
                readers: 1,
                stop: &AtomicBool::new(false),
                progress: &mut |_, _| {},
            })
            .unwrap();
        // One archived session is of no profile known.
        index
            .attribute(|s| (s.native_id != "a27").then(|| "default".to_owned()))
            .unwrap();
        let mut worker = SearchWorker {
            titles: HashMap::new(),
            titles_ready: false,
            index: path.clone(),
            db,
            flags: Arc::default(),
            adapters: Vec::new(),
            searcher: Some(Searcher::open(&path).unwrap()),
            chasm: None,
            settings: Arc::default(),
        };
        let mut list = |query: &str, profile: Option<&str>| {
            let (mut found, mut after) = (Vec::new(), None);
            loop {
                let answer = worker.answer(FetchReq::BrowseHistory {
                    query: query.into(),
                    filter: chasm_protocol::HistoryFilter {
                        archived: true,
                        profile: profile.map(str::to_owned),
                        ..Default::default()
                    },
                    after,
                    limit: 4,
                    order: HistoryOrder::Best,
                });
                let Ok(FetchBody::BrowseHistory { hits, next, .. }) = answer else {
                    panic!("{answer:?}");
                };
                assert!(hits.iter().all(|h| h.archived.is_some()), "{hits:?}");
                found.extend(hits.into_iter().map(|h| h.native_id));
                after = next;
                if after.is_none() {
                    found.sort();
                    return found;
                }
            }
        };
        let every: Vec<_> = (0..30).step_by(3).map(|n| format!("a{n:02}")).collect();
        assert_eq!(list("", None), every);
        assert_eq!(list("alpha", None), every);
        assert_eq!(list("", Some(chasm_config::IMPLICIT_PROFILE)), every[..9]);
    }

    /// The agent sessions of a side chat and of an automation's run are never
    /// kept, which would list them once their rows are gone, and are all
    /// hidden, those that were logged as well as those chasm was told of.
    #[test]
    fn side_chats_and_automation_runs_have_hidden_sessions_that_are_never_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::open(&tmp.path().join("chasm.sqlite")).unwrap();
        let session = |id: &str, side_chat_of: Option<&str>, automation_run: bool| {
            db.execute(
                "INSERT INTO sessions (session_id, profile_id, cwd, created_at, side_chat_of, \
                 automation_run) VALUES (?1, 'default', '/', 0, ?2, ?3)",
                rusqlite::params![id, side_chat_of, automation_run],
            )
            .unwrap();
        };
        session("parent", None, false);
        session("side", Some("parent"), false);
        session("run", None, true);
        for (owner, native) in [("parent", "mine"), ("side", "told"), ("run", "nightly")] {
            db.execute(
                "INSERT INTO provider_sessions (provider_session_id, session_id) VALUES (?1, ?2)",
                [native, owner],
            )
            .unwrap();
        }
        for (owner, native) in [("side", "logged"), ("run", "nightly-logged")] {
            db.execute(
                "INSERT INTO run_jsonl (session_id, run_id, provider_session_id, state, \
                 recorded_at) VALUES (?1, 'r1', ?2, 'none', 0)",
                [owner, native],
            )
            .unwrap();
        }
        let claude = |id: &str| (Harness::Claude, id.to_owned());
        assert_eq!(chasm_runs(&db).unwrap(), HashSet::from([claude("mine")]));
        assert_eq!(
            unlisted_runs(&db).unwrap(),
            HashSet::from(["told", "logged", "nightly", "nightly-logged"].map(claude))
        );
        assert_eq!(
            automation_runs(&db).unwrap(),
            HashSet::from(["nightly", "nightly-logged"].map(claude))
        );
        // A deleted run's stay hidden, should any of it be left.
        db.execute(
            "INSERT INTO deleted_sessions (session_id, harness, profile_id, cwd, created_at, \
             side, ended, natives, automation_run) \
             VALUES ('old', 'claude', 'default', '/', 0, 0, '{}', '[\"left\"]', 1), \
               ('chat', 'claude', 'default', '/', 0, 0, '{}', '[\"kept\"]', 0)",
            [],
        )
        .unwrap();
        let hidden = unlisted_runs(&db).unwrap();
        assert!(hidden.contains(&claude("left")) && !hidden.contains(&claude("kept")));
    }

    /// Pi goes on from a move in a copy: the session it left is hidden, and
    /// not archived or found by title in its own right, while the one it is
    /// in now is listed where the session is. One a rewind left stays
    /// listed.
    #[test]
    fn a_moved_pi_session_is_one_session() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::open(&tmp.path().join("chasm.sqlite")).unwrap();
        let id = "01JEB6Q8Z3M4N5P6Q7R8S9T001";
        db.execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, created_at, harness) \
             VALUES (?1, 'default', '/new', 0, 'pi')",
            [id],
        )
        .unwrap();
        let ran = |native: &str| {
            db.execute(
                "INSERT INTO provider_sessions (provider_session_id, session_id) VALUES (?1, ?2)",
                [native, id],
            )
            .unwrap();
        };
        let pi = |id: &str| (Harness::Pi, id.to_owned());
        ran("rewound");
        ran("before");
        db.execute(
            "INSERT INTO session_rewinds (action_id, session_id, prompt_action, prompt_text, \
             cut_run, cut_seq, after_run, provider, files, created_at) \
             VALUES ('a', ?1, 'p', '', 'r1', 0, 'r1', 'rewound', 'none', 0)",
            [id],
        )
        .unwrap();
        assert!(left_behind(&db).unwrap().is_empty());
        db.execute(
            "INSERT INTO session_moves (action_id, session_id, after_run, from_name, from_path, \
             to_name, to_path, created_at) VALUES ('m', ?1, 'r1', 'main', '/old', 'new', '/new', 0)",
            [id],
        )
        .unwrap();
        // Until it runs again it is still the one it was in.
        assert!(left_behind(&db).unwrap().is_empty());
        let place = |native: &str| vec![(Harness::Pi, native.to_owned(), "/new".to_owned())];
        assert_eq!(crate::moves::places(&db).unwrap(), place("before"));
        ran("after");
        assert_eq!(left_behind(&db).unwrap(), HashSet::from([pi("before")]));
        assert_eq!(crate::moves::left_behind(&db, id).unwrap(), ["before"]);
        assert_eq!(crate::moves::places(&db).unwrap(), place("after"));
        let owners = SearchOwners::read(&db).unwrap();
        assert!(owners.get(Harness::Pi, "after").is_some());
        assert!(owners.get(Harness::Pi, "before").is_none());
    }

    fn append(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    /// How long until a search for `word` finds session `id`; panics
    /// after `limit`.
    fn found(index: &Path, word: &str, id: &str, limit: Duration) -> Duration {
        let started = Instant::now();
        loop {
            let hits = Searcher::open(index)
                .and_then(|s| s.search(word, 10))
                .unwrap_or_default();
            if hits.iter().any(|h| h.native_id == id) {
                return started.elapsed();
            }
            assert!(started.elapsed() < limit, "{word} not found in {id}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// A new transcript and an append are read as they are written, with
    /// no transcript listed; a directory made later is watched once made.
    #[test]
    fn changes_are_read_as_they_happen_without_listing_every_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = (tmp.path().join("one"), tmp.path().join("two"));
        let a = one.join("projects/-p/a1.jsonl");
        append(&a, &claude_line("a1", "alpha"));
        let stores = Stores::new(
            [&one, &two]
                .map(|root| Store::new(Harness::Claude, root.clone(), "p"))
                .into(),
        );
        let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(Claude { stores })];
        let path = tmp.path().join(INDEX_FILE);
        let flags = Arc::new(Flags::default());
        let (tx, inbox) = mpsc::channel();
        let indexer = {
            let (flags, path, tx) = (flags.clone(), path.clone(), tx.clone());
            let db = tmp.path().join("chasm.sqlite");
            thread::spawn(move || {
                let mut hide = Hide {
                    sources: Box::new(|| Some(Vec::new())),
                    db,
                    chasm: None,
                    data_version: None,
                    kept: HashSet::new(),
                    unlisted: None,
                };
                let dirs = crate::history_watch::Dirs::new(move |e| {
                    let _ = tx.send(Msg::Changed(e));
                });
                Indexer {
                    flags: &flags,
                    inbox: &inbox,
                    dirs,
                    hide: &mut hide,
                    owners: &mut || None,
                }
                .run(path, adapters, Duration::from_millis(250))
            })
        };
        found(&path, "alpha", "a1", Duration::from_secs(10));
        assert_eq!(flags.rescans.load(Ordering::Relaxed), 1);

        // Sooner than the tick that used to list them all.
        let b = one.join("projects/-p/b1.jsonl");
        append(&b, &claude_line("b1", "beta"));
        assert!(found(&path, "beta", "b1", TICK) < TICK);
        append(&a, &claude_line("a1", "gamma"));
        assert!(found(&path, "gamma", "a1", TICK) < TICK);
        assert_eq!(flags.rescans.load(Ordering::Relaxed), 1);

        // A command runs between syncs, though changes wait too.
        append(&b, &claude_line("b1", "epsilon"));
        let (reply, answer) = mpsc::channel();
        let command: Command = Box::new(move |index| {
            let _ = reply.send(index.adapters().len());
        });
        tx.send(Msg::Command(command)).unwrap();
        flags.interrupt.store(true, Ordering::Relaxed);
        assert_eq!(answer.recv_timeout(Duration::from_secs(2)), Ok(1));
        found(&path, "epsilon", "b1", TICK);

        // A store made after the start.
        append(
            &two.join("projects/-q/c1.jsonl"),
            &claude_line("c1", "delta"),
        );
        found(&path, "delta", "c1", TICK * 3);

        flags.stop.store(true, Ordering::Relaxed);
        tx.send(Msg::Stop).unwrap();
        indexer.join().unwrap();
    }

    #[test]
    fn hide_sync_caches_data_version_and_picks_up_new_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("chasm.sqlite");
        let writer = crate::db::open(&db_path).unwrap();
        let mut index = Index::open(&tmp.path().join(INDEX_FILE), Vec::new()).unwrap();
        let mut hide = Hide {
            sources: Box::new(|| Some(Vec::new())),
            db: db_path,
            chasm: None,
            data_version: None,
            kept: HashSet::new(),
            unlisted: None,
        };
        hide.sync(&mut index);
        let v1 = hide.data_version.expect("data_version cached");
        assert!(hide.kept.is_empty());

        // No write: version stays unchanged.
        hide.sync(&mut index);
        assert_eq!(hide.data_version, Some(v1));

        // Another connection writes a provider session: Hide::sync observes
        // the bumped data_version and keeps it.
        writer
            .execute(
                "INSERT INTO sessions (session_id, profile_id, cwd, created_at, harness) \
                 VALUES ('01S1', 'default', '/w', 1, 'claude')",
                [],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO provider_sessions (provider_session_id, session_id) \
                 VALUES ('prov-1', '01S1')",
                [],
            )
            .unwrap();
        hide.sync(&mut index);
        assert_ne!(hide.data_version, Some(v1));
        assert!(hide.kept.contains(&(Harness::Claude, "prov-1".into())));
    }
}
