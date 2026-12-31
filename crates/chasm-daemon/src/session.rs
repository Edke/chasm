//! The session engine: one actor thread per session, projecting its runs'
//! evidence into timeline items and [`LiveState`].
//!
//! [`Engine`] takes every agent run's stdout ([`crate::sink`]). Each line
//! it receives goes to the actor of the line's session, which feeds it to
//! the session's [`Projector`] with its time from `out.idx` and commits
//! items to `cache.sqlite` ([`crate::cache`]) at the reducer's watermarks,
//! together with a checkpoint of where it stands: what comes between turns
//! at once, a running turn's work every [`COMMIT_EVERY`].
//!
//! # Position
//!
//! An actor's projector knows the run and offset it has decoded to, and
//! that alone decides what it applies: a line before it was applied
//! already, and a line after it, or in a later run, is reached by reading
//! the evidence in between through the [`RunSource`] first, finishing every
//! earlier run with its end recorded in `chasm.sqlite`. Pushed lines only
//! make the live case fast, so neither the order of recovery nor a lost
//! line can skip or repeat evidence.
//!
//! # Memory
//!
//! Nothing is kept per ended run. On start, [`Engine::resume`] starts a
//! live run's feed at its checkpoint and skips runs the cache covers; an
//! actor restores the checkpoint and decodes the current run's earlier
//! lines once to rebuild its mapper. A run that ended while chasmd was away
//! is projected when it is first recorded, to copy Claude's transcript;
//! otherwise history is projected only when asked for (`timeline`, `live`,
//! `resume`). An actor whose session has no running run exits when idle.
//! Lines queued for an actor are bounded ([`MAX_BACKLOG`]); past that they
//! are dropped and the actor reads them from disk.
//!
//! # Locks
//!
//! An actor never takes a lock of [`crate::Shared`]: it has its own
//! connections to `chasm.sqlite` and the cache. Callers that wait for an
//! actor must not hold the database or state locks.
//!
//! # Subscriptions
//!
//! An actor also publishes its session's `Live` and `Timeline` topics
//! ([`crate::publish::session`]) and reports its facts to the index. An
//! actor with a subscription doesn't exit.
//!
//! # Action attribution
//!
//! Claude's echo of a user message and its echo of an answer to a request
//! don't say which chasm action wrote them. Both are joined to `in.log`: an
//! `Accepted` record holds the exact line chasm wrote, with the message's
//! `uuid` or the answered `request_id`, and its `req_id` names the outbox
//! row, whose `action_id` is the action. The shim logs `Accepted` before
//! writing to the child, so the record of anything Claude echoes is on
//! disk before the echo. The turn a prompt starts is left unattributed.
//! An event a mapper decodes from chasm's own write, as an ACP agent's
//! mapper does, is joined to that write's `req_id` directly.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};

use chasm_core::channel::ChannelPaths;
use chasm_model::reducer::{ItemChange, ItemSeq};
use chasm_model::{
    ActionId, Attachment, CanonicalEvent, Harness, Item, ItemBody, ItemStatus, LiveState,
    PromptSource, Resolution, RunEvidence, RunOutcome, RunSeq, RunState, SessionId, TurnId,
    TurnState,
};
use chasm_protocol::{
    CommandCatalog, FetchId, LiveSnapshot, PageCursor, ProjectCloseActivity, SubId, TimelinePos,
    Topic, TopicSnapshot,
};
use chasm_run::lines::{LineSplitter, Record, RecordBuf};
use chasm_run::session_dir::InRecord;
use chasm_shim_protocol::ShimKind;
use rusqlite::{Connection, OptionalExtension};

use crate::cache::{self, Checkpoint, MarkAt};
use crate::harness::Observer;
use crate::merge::{Merge, Mode, Write};
use crate::projector::Projector;
use crate::publish::global::{Ack, GlobalMsg};
use crate::publish::out::{Conn, ConnId};
use crate::publish::session::{
    ACTIVITY_INTERVAL, Items, SessionFetch, SessionPub, SessionRead, Spool,
};
use crate::recovery;
use crate::scheduler::Poke;
use crate::seal::{self, End};
use crate::sink::RunKey;
use crate::source::{RunSource, parse_run};
use crate::spool::Follower;

/// How long an actor with no running run waits for work before exiting.
const IDLE: Duration = Duration::from_secs(30);
/// Actors that may hold connections at once ([`Leases`]).
const LEASES: usize = 8;
/// Lines decoded between checkpoints while catching up from disk.
const CATCH_UP_LINES: usize = 1000;
/// How often a running turn is committed. chasmd started again decodes
/// again what came since.
const COMMIT_EVERY: Duration = Duration::from_secs(1);
/// How long a line's `out.idx` record may lag the line in `out.bin`: the
/// shim writes the record just after the bytes.
const IDX_LAG: Duration = Duration::from_millis(500);

const IDX_BATCH: usize = 1024;
/// How often an actor whose line waits (see [`crate::merge`]) looks again,
/// besides when a line or a write's outcome arrives.
const WAIT_RETRY: Duration = Duration::from_millis(100);
/// How often an actor with an [`Observer`] reads the agent's files again
/// with nothing else to do, while a run is decoded and for [`SETTLE`]
/// after it ends: the agent may write them after its last output.
const OBSERVE_EVERY: Duration = Duration::from_secs(1);
/// How long the agent's files are watched after its run ends.
const SETTLE: Duration = Duration::from_secs(10);
/// Bytes of items one timeline page carries, well under a ctl frame.
const PAGE_BYTES: usize = 8 << 20;

/// From one time until another, in Unix milliseconds.
pub(crate) type Span = (i64, i64);
/// Bytes of lines queued for one actor.
const MAX_BACKLOG: usize = 16 << 20;

/// Backlog bytes a queued record counts for: its bytes, or a line's worth
/// for one too long to keep, so those are bounded too.
fn held(record: &RecordBuf) -> usize {
    match record {
        RecordBuf::Line(bytes) => bytes.len(),
        RecordBuf::Oversized { .. } => 64,
    }
}

/// What catching a session up came to: why decoding failed, if it did.
type CaughtUp = Result<(), String>;

pub(crate) struct Snapshot {
    pub live: LiveState,
    pub shell_activity: Option<crate::idle_stop::ShellActivity>,
    pub prompt_cache: Option<chasm_model::PromptCache>,
    pub missed_steers: Vec<ActionId>,
    pub control: Option<(String, Vec<u8>)>,
    /// The first turn ID of its latest turn an agent's prompt could start, which a steer doesn't change.
    pub turn: Option<chasm_model::TurnId>,
    /// The prompts of other agents that turn reports on: each one's action
    /// and sender.
    pub owes: Vec<(chasm_model::ActionId, SessionId)>,
    /// When its agent last wrote anything.
    pub active_ms: i64,
}

enum Msg {
    SecretWritten(crate::secrets::Written),
    Mcp(RunSeq, Vec<chasm_protocol::McpServer>),
    Line {
        run: RunSeq,
        offset: u64,
        record: RecordBuf,
    },
    Ended {
        run: RunSeq,
    },
    /// A write to the run's agent has its outcome in `in.log`.
    Written {
        run: RunSeq,
    },
    Timeline {
        after: Option<ItemSeq>,
        limit: usize,
        reply: Sender<Result<Vec<(ItemSeq, Item)>, String>>,
    },
    /// When the agent last worked in each of some spans of time; see
    /// [`crate::worktree_history::last_work`].
    LastWork(Vec<Span>, Sender<Result<Vec<Option<i64>>, String>>),
    UserMessages(Sender<Result<Vec<Item>, String>>),
    Item(chasm_model::ItemId, Sender<Result<Option<Item>, String>>),
    Live(Sender<Result<Snapshot, String>>),
    /// Offer what the session owes other agents again.
    ReofferReports,
    /// Decode every run whose end is recorded, report the facts, answer
    /// whether the decoding failed, and exit if nothing keeps the actor.
    CatchUp(Sender<CaughtUp>),
    Subscribe {
        conn: Arc<Conn>,
        sub: SubId,
        topic: Topic,
    },
    Unsubscribe {
        conn: ConnId,
        sub: SubId,
    },
    LoadOlder {
        conn: ConnId,
        sub: SubId,
        cursor: PageCursor,
        until: Option<TimelinePos>,
    },
    Fetch {
        conn: Arc<Conn>,
        req: FetchId,
        what: SessionFetch,
    },
    ControlChanged,
    /// The commands listed for the session may have changed.
    CatalogChanged,
    /// The session's rewinds changed: project it again.
    Rewound,
    /// The session moved to another worktree: its timeline shows it.
    Moved,
    /// An action changed the session: publish, then queue its `Ack`.
    Acked(Ack),
    Closed(ConnId),
}

/// A running actor's queue, by its session.
type Mailbox = (Sender<Msg>, Arc<Backlog>);

/// Lines sent to an actor and not yet handled. Past [`MAX_BACKLOG`] bytes
/// lines are dropped, and the actor reads what it missed from disk.
#[derive(Default)]
struct Backlog {
    bytes: AtomicUsize,
    behind: AtomicBool,
}

/// The latest projected agent activity a project close needs. The last
/// turn also identifies a dispatched prompt that is still waiting to start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CloseEvidence {
    pub activity: Option<ProjectCloseActivity>,
    pub last_turn: Option<TurnId>,
    pub open_requests: Vec<chasm_model::RequestId>,
}

pub struct Engine {
    pub(crate) secrets: Arc<crate::secrets::Registry>,
    this: Weak<Engine>,
    paths: ChannelPaths,
    /// The guide bundles of the channel's data directory.
    plugins: crate::plugin::Plugins,
    source: Arc<RunSource>,
    writer: cache::Writer,
    /// For [`Engine::resume`] and [`Engine::ended`].
    cache: Mutex<Connection>,
    db: Mutex<Connection>,
    /// What actors read the cache and chasm.sqlite with.
    leases: Leases,
    actors: Mutex<HashMap<String, Mailbox>>,
    close_evidence: Mutex<HashMap<String, CloseEvidence>>,
    /// The cache's, for item revisions and page cursors.
    projection_epoch: u64,
    out: Outlets,
    /// The commands listed for sessions whose agents haven't reported them.
    slash: Arc<crate::slash::Slash>,
    /// The config in force, which resolves each session's profile.
    settings: Arc<crate::config::Settings>,
    /// Active turns per checkout and in-flight end-of-turn snapshots.
    checkpoints: Arc<crate::checkpoints::Tracker>,
    /// Sessions whose queued prompts the scheduler holds.
    held: Mutex<HashSet<String>>,
}

/// Where an [`Engine`] sends what its actors learn. The queues exist before
/// the threads that drain them, so a message sent early waits for its thread.
pub struct Outlets {
    /// Where actors report their sessions' facts.
    pub global: Sender<GlobalMsg>,
    pub scheduler: Sender<Poke>,
    /// Where sessions are offered a generated title ([`crate::titles`]).
    pub titles: Sender<String>,
    /// Where actors send the reports they owe ([`crate::report`]), and
    /// which sessions the scheduler is told to look at.
    pub reports: Sender<crate::report::Msg>,
    /// Told the path an agent changed the repository at: the catalog reads
    /// the worktree's git state again.
    pub catalog: Sender<crate::publish::catalog::Load>,
    /// Told the same path, for the worktree's pull request.
    pub prs: Sender<crate::publish::pr::PrMsg>,
    /// Told when a live turn ends, to capture its end-of-turn git checkpoint.
    pub turn_ends: Sender<crate::checkpoints::TurnEndEvent>,
}

/// The session and run a key names, if it is a chasm session's run.
fn projected(key: &RunKey) -> Option<(SessionId, RunSeq)> {
    Some((key.0.parse().ok()?, parse_run(&key.1)?))
}

fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    crate::db::tune(
        &conn,
        crate::db::CACHE_KIB,
        Some(crate::db::JOURNAL_SIZE_LIMIT),
    )?;
    Ok(conn)
}

/// The connections actors read chasm.sqlite and the cache with, lent to at
/// most [`LEASES`] actors at once. SQLite keeps the descriptors of closed
/// connections open while others hold the file in WAL mode, so chasmd holds
/// as many as were ever open together: leases keep that bound, however many
/// sessions have actors.
struct Leases {
    db_path: PathBuf,
    cache_path: PathBuf,
    state: Mutex<LeaseState>,
    returned: Condvar,
}

#[derive(Default)]
struct LeaseState {
    lent: usize,
    /// Connections returned with their leases, opened as first needed.
    idle: Vec<(Option<Connection>, Option<Connection>)>,
}

impl Leases {
    fn new(db_path: PathBuf, cache_path: PathBuf) -> Self {
        Self {
            db_path,
            cache_path,
            state: Mutex::default(),
            returned: Condvar::new(),
        }
    }

    /// A lease's connections to chasm.sqlite and the cache, waiting while
    /// [`LEASES`] are lent.
    fn take(&self) -> (Option<Connection>, Option<Connection>) {
        let mut state = self.state.lock().unwrap();
        while state.lent >= LEASES {
            state = self.returned.wait(state).unwrap();
        }
        state.lent += 1;
        state.idle.pop().unwrap_or_default()
    }

    fn give(&self, db: Option<Connection>, cache: Option<Connection>) {
        let mut state = self.state.lock().unwrap();
        state.lent -= 1;
        state.idle.push((db, cache));
        self.returned.notify_one();
    }

    /// Frees the pages the connections not lent have read, up to 2 MB for
    /// each, which SQLite otherwise keeps for as long as they are open.
    fn free_pages(&self) {
        let state = self.state.lock().unwrap();
        for (db, cache) in &state.idle {
            for conn in [db, cache].into_iter().flatten() {
                // Pages kept are only memory: there is nothing to undo.
                let _ = conn.release_memory();
            }
        }
    }
}

impl Engine {
    /// Opens the cache, dropping it if it was written by another projection
    /// version, and starts its writer.
    pub fn start(
        paths: ChannelPaths,
        source: Arc<RunSource>,
        out: Outlets,
        settings: Arc<crate::config::Settings>,
        checkpoints: Arc<crate::checkpoints::Tracker>,
    ) -> Result<Arc<Self>, String> {
        let cache_path = paths.data_dir.join(cache::CACHE_FILE);
        let version = cache::version(paths.channel.as_str());
        let conn = cache::open(&cache_path, &version)
            .map_err(|e| format!("cannot open {}: {e}", cache::CACHE_FILE))?;
        let projection_epoch = cache::epoch(&conn).map_err(|e| e.to_string())?;
        let reader = cache::open_reader(&cache_path).map_err(|e| e.to_string())?;
        let db_path = paths.data_dir.join(crate::db::DB_FILE);
        let db = open_db(&db_path).map_err(|e| e.to_string())?;
        let kept_catalogs = paths.data_dir.join(crate::slash::kept::FILE);
        Ok(Arc::new_cyclic(|this| Self {
            this: this.clone(),
            secrets: crate::secrets::Registry::new(paths.clone()),
            plugins: crate::plugin::Plugins::new(paths.data_dir.clone()),
            paths,
            source,
            leases: Leases::new(db_path, cache_path),
            writer: cache::Writer::spawn(conn),
            cache: Mutex::new(reader),
            db: Mutex::new(db),
            actors: Mutex::default(),
            close_evidence: Mutex::default(),
            projection_epoch,
            out,
            slash: crate::slash::Slash::new(kept_catalogs, this.clone()),
            settings,
            checkpoints,
            held: Mutex::default(),
        }))
    }

    /// Held through the close commit. Actors record evidence without
    /// holding this lock across database access or publication.
    pub(crate) fn close_evidence(&self) -> MutexGuard<'_, HashMap<String, CloseEvidence>> {
        self.close_evidence.lock().unwrap()
    }

    pub fn projection_epoch(&self) -> u64 {
        self.projection_epoch
    }

    /// Offers `session` a generated title ([`crate::titles`]).
    pub fn offer_title(&self, session: &str) {
        let _ = self.out.titles.send(session.to_owned());
    }

    /// Has the scheduler look at `session`'s prompts.
    pub fn poke(&self, session: &str) {
        let _ = self.out.scheduler.send(Poke::Session(session.to_owned()));
        self.look(session);
    }

    /// Has the reports thread look at the reports on their way to `session`.
    pub(crate) fn look(&self, session: &str) {
        if let Ok(session) = session.parse() {
            let _ = (self.out.reports).send(crate::report::Msg::Look(session));
        }
    }

    /// Has the scheduler look at `session`'s prompts and drop `done` once
    /// it has.
    pub(crate) fn settle(&self, session: &str, done: Sender<()>) {
        let _ = (self.out.scheduler).send(Poke::Settle(session.to_owned(), done));
    }

    /// Has the scheduler look at every session with queued prompts.
    pub fn poke_all(&self) {
        let _ = self.out.scheduler.send(Poke::All);
    }

    /// An agent changed the repository of the worktree holding `path`, as
    /// by a commit, a push or opening a pull request: the worktree's git
    /// state and pull request are read again.
    fn repo_changed(&self, path: &Path) {
        let path = chasm_core::os::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let _ = (self.out.catalog).send(crate::publish::catalog::Load::path(path.clone()));
        let _ = (self.out.prs).send(crate::publish::pr::PrMsg::Changed { path });
    }

    /// Has the session's actor, which must [exist](Self::exists), publish
    /// what an action changed, then queue its `Ack`.
    pub fn acked(&self, session: &str, ack: Ack) {
        self.send(session, Msg::Acked(ack));
    }

    /// Whether `session` has a run directory, which every chasm session
    /// has, and isn't a terminal: those run PTY shims, and are registered.
    pub(crate) fn exists(&self, session: &str) -> bool {
        let dir = self.source.dir(session, RunSeq(1));
        if !dir.parent().is_some_and(|runs| runs.exists()) {
            return false;
        }
        let pty = matches!(
            self.source.intent(session, RunSeq(1)),
            Ok(Some(intent)) if intent.kind == ShimKind::Pty
        );
        let registered =
            || crate::terminal::is_terminal(&self.db.lock().unwrap(), session).unwrap_or(false);
        !pty && !registered()
    }

    /// Forgets `session`, whose rows are deleted: its directory and its
    /// cache rows go, so it no longer [exists](Self::exists), and its actor
    /// stops.
    pub(crate) fn discarded(&self, session: &str) {
        self.secrets.sync(session, None);
        let dir = (self.paths.data_dir.join(chasm_run::SESSIONS_DIR)).join(session);
        if let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("chasmd: cannot remove {}: {e}", dir.display());
        }
        self.actors.lock().unwrap().remove(session);
        self.close_evidence().remove(session);
        if let Err(e) = self.writer.discard(session) {
            eprintln!("chasmd: cannot clear session {session}'s cache: {e}");
        }
    }

    /// Sends `msg` to the session's actor if one is running.
    fn tell(&self, session: &str, msg: Msg) -> bool {
        let actors = self.actors.lock().unwrap();
        actors
            .get(session)
            .is_some_and(|(tx, _)| tx.send(msg).is_ok())
    }

    pub(crate) fn mcp(&self, session: &str, run: RunSeq, servers: Vec<chasm_protocol::McpServer>) {
        self.tell(session, Msg::Mcp(run, servers));
    }

    /// Subscribes `conn` to a session topic. A session with no runs has
    /// nothing to show.
    pub fn subscribe(&self, session: &str, conn: Arc<Conn>, sub: SubId, topic: Topic) {
        if self.exists(session) {
            self.send(session, Msg::Subscribe { conn, sub, topic });
            return;
        }
        let snapshot = match topic {
            Topic::Live { .. } => TopicSnapshot::Live {
                live: Box::new(LiveSnapshot {
                    usage: None,
                    pace: None,
                    state: LiveState::default(),
                    draft: chasm_protocol::Draft {
                        attachments: Vec::new(),
                        rev: chasm_protocol::DraftRev(0),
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
                }),
            },
            _ => TopicSnapshot::Timeline {
                rows: Vec::new(),
                len: 0,
                older: None,
            },
        };
        conn.subscribe(sub, snapshot);
    }

    /// Ends a subscription: the connection drops it at once, and the
    /// actor forgets it.
    pub fn unsubscribe(&self, session: &str, conn: &Conn, sub: SubId) {
        conn.unsubscribe(sub);
        self.tell(session, Msg::Unsubscribe { conn: conn.id, sub });
    }

    /// Has the session's actor forget a closed connection's subscriptions.
    pub fn closed(&self, session: &str, conn: ConnId) {
        self.tell(session, Msg::Closed(conn));
    }

    pub fn load_older(
        &self,
        session: &str,
        conn: Arc<Conn>,
        sub: SubId,
        cursor: PageCursor,
        until: Option<TimelinePos>,
    ) {
        let msg = Msg::LoadOlder {
            conn: conn.id,
            sub,
            cursor,
            until,
        };
        self.tell(session, msg);
    }

    /// Has the session's actor answer a fetch; `false` if there is no such
    /// session.
    pub(crate) fn fetch(
        &self,
        session: &str,
        conn: Arc<Conn>,
        req: FetchId,
        what: SessionFetch,
    ) -> bool {
        if !self.exists(session) {
            return false;
        }
        self.send(session, Msg::Fetch { conn, req, what });
        true
    }

    /// Tells the session's actor that its outbox or durable state changed,
    /// starting it if needed so the index row follows.
    pub fn control_changed(&self, session: &str) {
        if self.exists(session) {
            self.send(session, Msg::ControlChanged);
        }
    }

    /// Records whether the scheduler holds `session`'s queued prompts,
    /// which then show as queued rather than starting a turn.
    pub(crate) fn hold_prompts(&self, session: &str, held: bool) {
        let mut set = self.held.lock().unwrap();
        let changed = if held {
            set.insert(session.to_owned())
        } else {
            set.remove(session)
        };
        drop(set);
        if changed {
            self.control_changed(session);
        }
    }

    fn prompts_held(&self, session: &str) -> bool {
        self.held.lock().unwrap().contains(session)
    }

    /// The commands `harness` lists in `cwd` for `session`, as
    /// [`crate::slash::Slash::get`] gives them.
    pub(crate) fn catalog(
        &self,
        session: &str,
        harness: Harness,
        cwd: &Path,
    ) -> Option<CommandCatalog> {
        self.slash.get(
            &self.this,
            &self.paths,
            &self.plugins,
            session,
            harness,
            cwd,
        )
    }

    pub(crate) fn plugins(&self) -> &crate::plugin::Plugins {
        &self.plugins
    }

    /// A list of commands `session` got as pending is in, with what its
    /// agent says it starts with, which is read again if `models` changed.
    pub(crate) fn catalog_changed(&self, session: &str, models: bool) {
        if models {
            self.settle_start(session, false);
        }
        self.tell(session, Msg::CatalogChanged);
        if models && let Ok(id) = session.parse::<SessionId>() {
            let _ = self.out.global.send(GlobalMsg::StartDefaults(id));
        }
    }

    /// The models a new session of `harness` in `cwd` can start on, in
    /// `profile` ([`crate::slash::Slash::models_now`]): read now if they
    /// weren't, so on a thread that can wait.
    pub(crate) fn start_models(
        &self,
        harness: Harness,
        cwd: &Path,
        profile: crate::profile::Profile,
    ) -> Vec<chasm_model::ModelOption> {
        (self.slash).models_now(
            &self.this,
            &self.paths,
            &self.plugins,
            harness,
            cwd,
            profile,
        )
    }

    /// What `harness`'s settings start it with in `cwd` in `profile`, on
    /// `model` if one is chosen.
    pub(crate) fn start_settings(
        &self,
        harness: Harness,
        cwd: &Path,
        profile: &crate::profile::Profile,
        model: Option<&str>,
    ) -> chasm_protocol::StartDefaults {
        let config = (harness == Harness::Claude && !profile.is_configured())
            .then(|| self.claude_config_for(cwd))
            .flatten();
        crate::harness::defaults::of_session(profile, harness, cwd, model, config)
    }

    /// The model `harness` starts on in `cwd` in `profile` where none is
    /// chosen: its settings', else the one marked so in `models`, its list.
    pub(crate) fn default_model(
        &self,
        harness: Harness,
        cwd: &Path,
        profile: &crate::profile::Profile,
        models: &[chasm_model::ModelOption],
    ) -> Option<String> {
        let set = self.start_settings(harness, cwd, profile, None).model;
        set.map(|m| m.value().to_owned())
            .or_else(|| models.iter().find(|m| m.default).map(|m| m.id.clone()))
    }

    /// Drops what `session`, if it never ran, carried of the last picked
    /// model and effort and its agent doesn't list
    /// ([`crate::last_pick::settle`]), by the list shown for it or, with
    /// `ask`, by one its agent gave, waiting for it.
    pub(crate) fn settle_start(&self, session: &str, ask: bool) {
        let settled = || -> Result<bool, String> {
            let carried = crate::last_pick::carried(&self.db.lock().unwrap(), session)
                .map_err(|e| e.to_string())?;
            let Some(carried) = carried else {
                return Ok(false);
            };
            let profile = self.profile_of(session)?;
            let (harness, cwd) = (carried.harness, Path::new(&carried.cwd));
            let mut models = Vec::new();
            if ask {
                models = self.start_models(harness, cwd, profile.clone());
            }
            if models.is_empty() {
                models = self.slash.shown_models(harness, cwd, &profile);
            }
            let default = self.default_model(harness, cwd, &profile, &models);
            let known = crate::last_pick::Known {
                harness,
                models: &models,
                default: default.as_deref(),
            };
            crate::last_pick::settle(&self.db.lock().unwrap(), session, &carried, &known)
                .map_err(|e| e.to_string())
        };
        match settled() {
            Ok(true) => {
                if let Ok(id) = session.parse::<SessionId>() {
                    let _ = self.out.global.send(GlobalMsg::Session(id));
                }
            }
            Ok(false) => {}
            Err(e) => eprintln!("chasmd: session {session}'s last picked model: {e}"),
        }
    }

    /// The commands, models and start settings agents list.
    pub(crate) fn slash(&self) -> &crate::slash::Slash {
        &self.slash
    }

    /// The session's rewinds changed. An actor not running projects it
    /// again when it loads: its checkpoint names the rewinds it has.
    pub fn rewound(&self, session: &str) {
        if self.exists(session) {
            self.send(session, Msg::Rewound);
        }
    }

    /// The session moved to another worktree. An actor not running shows it
    /// when it loads.
    pub(crate) fn moved(&self, session: &str) {
        self.tell(session, Msg::Moved);
    }

    pub fn source(&self) -> &Arc<RunSource> {
        &self.source
    }

    /// The profile of `session` ([`crate::profile::of_session`]).
    pub(crate) fn profile_of(&self, session: &str) -> Result<crate::profile::Profile, String> {
        let config = self.settings.config();
        crate::profile::of_session(&self.db.lock().unwrap(), &config, session)
    }

    /// The configuration directory a Claude run in `cwd`, or in its
    /// repository, last reported ([`crate::claude_jsonl::reported_for`]).
    pub(crate) fn claude_config_for(&self, cwd: &Path) -> Option<PathBuf> {
        // The files are read without the lock.
        let rows = crate::claude_jsonl::reported_by_cwd(&self.db.lock().unwrap())
            .inspect_err(|e| eprintln!("chasmd: cannot read Claude's config dirs: {e}"))
            .ok()?;
        crate::claude_jsonl::reported_in(&rows, cwd)
    }

    /// Sends `msg` to the session's actor, starting it if needed. A line
    /// is dropped instead if the actor is too far behind.
    fn send(&self, session: &str, msg: Msg) {
        let mut actors = self.actors.lock().unwrap();
        let msg = match actors.get(session) {
            Some((tx, backlog)) => {
                if let Msg::Line { record, .. } = &msg {
                    if backlog.bytes.load(Ordering::Relaxed) > MAX_BACKLOG {
                        backlog.behind.store(true, Ordering::Relaxed);
                        return;
                    }
                    backlog.bytes.fetch_add(held(record), Ordering::Relaxed);
                }
                match tx.send(msg) {
                    Ok(()) => return,
                    // It exited; another one starts.
                    Err(mpsc::SendError(msg)) => msg,
                }
            }
            None => msg,
        };
        let backlog = Arc::new(Backlog::default());
        if let Msg::Line { record, .. } = &msg {
            backlog.bytes.store(held(record), Ordering::Relaxed);
        }
        let (tx, rx) = mpsc::channel();
        tx.send(msg).expect("the receiver is here");
        actors.insert(session.to_owned(), (tx, backlog.clone()));
        let Some(engine) = self.this.upgrade() else {
            return;
        };
        let Ok(id) = session.parse::<SessionId>() else {
            return;
        };
        let session = session.to_owned();
        thread::spawn(move || Actor::new(engine, id, session, backlog).run(rx));
    }

    fn ask<T>(&self, session: &str, msg: impl FnOnce(Sender<T>) -> Msg) -> Result<T, String> {
        let session = session.parse::<SessionId>()?.to_string();
        if !self.exists(&session) {
            return Err(format!("no session {session}"));
        }
        let (tx, rx) = mpsc::channel();
        self.send(&session, msg(tx));
        rx.recv()
            .map_err(|_| format!("the actor of session {session} stopped"))
    }

    /// Up to `limit` items of the session after `after`, in timeline order,
    /// with every run whose end is recorded projected first.
    pub fn timeline(
        &self,
        session: &str,
        after: Option<ItemSeq>,
        limit: usize,
    ) -> Result<Vec<(ItemSeq, Item)>, String> {
        self.ask(session, |reply| Msg::Timeline {
            after,
            limit,
            reply,
        })?
    }

    /// When the agent last worked in each of `spans`, `None` for one it
    /// didn't work in. A few are looked up at a time, so what else the
    /// session is asked meanwhile waits for no more than those.
    pub(crate) fn last_work(
        &self,
        session: &str,
        spans: &[Span],
    ) -> Result<Vec<Option<i64>>, String> {
        const AT_ONCE: usize = 16;
        let mut found = Vec::with_capacity(spans.len());
        for some in spans.chunks(AT_ONCE) {
            found.extend(self.ask(session, |reply| Msg::LastWork(some.to_vec(), reply))??);
        }
        Ok(found)
    }

    /// The user messages among the session's [`Self::timeline`], without
    /// reading the rest of it.
    pub(crate) fn user_messages(&self, session: &str) -> Result<Vec<Item>, String> {
        self.ask(session, Msg::UserMessages)?
    }

    /// The session's item `id`, in flight or committed.
    pub(crate) fn item(
        &self,
        session: &str,
        id: chasm_model::ItemId,
    ) -> Result<Option<Item>, String> {
        self.ask(session, |reply| Msg::Item(id, reply))?
    }

    /// Projects every run of the session whose end is recorded and reports
    /// its facts to the index; returns once reported, with why projecting
    /// failed if it did.
    pub fn catch_up(&self, session: &str) -> Result<(), String> {
        self.ask(session, Msg::CatchUp)?
    }

    /// The session's live state, with every run whose end is recorded
    /// projected first, and their transcripts captured.
    pub fn live(&self, session: &str) -> Result<LiveState, String> {
        Ok(self.snapshot(session)?.live)
    }

    /// Has the actor of `session` offer what it owes again ([`crate::report`]).
    pub(crate) fn reoffer_reports(&self, session: &str) {
        if self.exists(session) {
            self.send(session, Msg::ReofferReports);
        }
    }

    pub(crate) fn snapshot(&self, session: &str) -> Result<Snapshot, String> {
        self.ask(session, Msg::Live)?
    }
}

/// Where the engine takes a run's stdout ([`crate::sink`]).
impl Engine {
    /// The line boundary in `out.bin` to start a live run's feed from: its
    /// checkpoint if the cache stopped inside it, 0 for a run it hasn't
    /// reached, and nothing for a run it covers, has ended, or isn't a chasm
    /// session's.
    pub(crate) fn resume(&self, run: &RunKey) -> Option<u64> {
        let (_, seq) = projected(run)?;
        // An ended run is read from disk when it is needed.
        let ended = seal::ended(&self.db.lock().unwrap(), &run.0, &run.1);
        if ended.as_ref().is_ok_and(Option::is_some) {
            return None;
        }
        let checkpoint = cache::checkpoint(&self.cache.lock().unwrap(), &run.0)
            .inspect_err(|e| eprintln!("chasmd: cannot read the cache: {e}"))
            .ok()
            .flatten();
        let offset = match checkpoint {
            Some(c) if c.run > seq || (c.run == seq && c.ended) => return None,
            Some(c) if c.run == seq => c.offset,
            _ => 0,
        };
        Some(offset)
    }

    /// One complete record of `run`, with its `\n`, starting at `offset`:
    /// a line, or the length of one too long to keep. Called from the
    /// thread following the run; it doesn't block on another run.
    pub(crate) fn line(&self, run: &RunKey, offset: u64, record: Record<'_>) {
        if let Some((_, seq)) = projected(run) {
            self.send(
                &run.0,
                Msg::Line {
                    run: seq,
                    offset,
                    record: record.to_buf(),
                },
            );
        }
    }

    /// A write to `run`'s agent has its outcome, `Written` or `Failed`, in
    /// `in.log`.
    pub(crate) fn written(&self, run: &RunKey) {
        if let Some((_, seq)) = projected(run) {
            self.send(&run.0, Msg::Written { run: seq });
        }
    }

    /// `run` ended, after every line it is fed; output after its last `\n`
    /// is never fed as a line. Called once per process. Tells a running
    /// actor the run ended. With none running, a run whose transcript isn't
    /// recorded yet is projected now, so it is copied as the run left it;
    /// any other is left for when it is asked for.
    pub(crate) fn ended(&self, run: &RunKey) {
        let Some((_, seq)) = projected(run) else {
            return;
        };
        let running = self.actors.lock().unwrap().contains_key(&run.0);
        let recorded = || {
            let db = self.db.lock().unwrap();
            crate::transcripts::is_recorded(&db, &run.0, &run.1)
                .inspect_err(|e| eprintln!("chasmd: {e}"))
                .unwrap_or(false)
        };
        if running || !recorded() {
            self.send(&run.0, Msg::Ended { run: seq });
        }
    }
}

/// What an actor reads of its current run beside stdout.
struct RunIo {
    run: RunSeq,
    /// `out.idx` read so far, and its records not yet matched to a line:
    /// (offset just past the line, wall time, `obs_seq`).
    idx_pos: u64,
    /// The last batch stopped at its limit with bytes still in the snapshot.
    idx_more: bool,
    idx_log: Follower,
    idx: VecDeque<(u64, i64, u64)>,
    #[cfg(test)]
    idx_peak: usize,
    /// Time of the latest `out.idx` record matched to a line or passed.
    last_ms: i64,
    in_pos: u64,
    in_log: Follower,
    /// `req_id` of the `Accepted` write of each user message, by `uuid`,
    /// and of each answer, by the request it answers.
    users: HashMap<String, u128>,
    answers: HashMap<String, u128>,
    actions: HashMap<u128, Option<ActionId>>,
    /// Orders the run's writes among its lines.
    merge: Merge,
}

impl RunIo {
    fn new(run: RunSeq) -> Self {
        Self {
            run,
            idx_pos: 0,
            idx_more: false,
            idx_log: Follower::default(),
            idx: VecDeque::new(),
            #[cfg(test)]
            idx_peak: 0,
            last_ms: 0,
            in_pos: 0,
            in_log: Follower::default(),
            users: HashMap::new(),
            answers: HashMap::new(),
            actions: HashMap::new(),
            merge: Merge::default(),
        }
    }

    fn refill(&mut self, source: &RunSource, session: &str) -> Result<(), String> {
        debug_assert!(self.idx.is_empty());
        let end = source
            .visit_idx(
                session,
                self.run,
                &mut self.idx_log,
                self.idx_pos,
                IDX_BATCH,
                &mut |r| {
                    self.idx
                        .push_back((r.out_offset, r.wall_ms as i64, r.obs_seq));
                },
            )
            .map_err(|e| {
                // Retry from idx_pos without exposing a partial batch.
                self.idx.clear();
                format!("cannot read out.idx of run {}: {e}", self.run)
            })?;
        self.idx_pos = end.valid_len;
        self.idx_more = self.idx.len() == IDX_BATCH && end.valid_len < end.file_len;
        #[cfg(test)]
        {
            self.idx_peak = self.idx_peak.max(self.idx.len());
        }
        Ok(())
    }

    /// A rewind or a short out.bin can leave whole batches beyond the
    /// last decoded line. Their final timestamp still dates the run.
    fn drain_idx(
        &mut self,
        source: &RunSource,
        session: &str,
        mut refresh: bool,
    ) -> Result<(), String> {
        loop {
            if let Some((_, ms, _)) = self.idx.back() {
                self.last_ms = *ms;
                self.idx.clear();
            }
            if !refresh && !self.idx_more {
                return Ok(());
            }
            self.refill(source, session)?;
            refresh = false;
        }
    }

    /// Drops the `out.idx` record of the line ending at `end`, decoded.
    fn passed(&mut self, end: u64) {
        if let Some(&(at, ms, _)) = self.idx.front()
            && at == end
        {
            self.last_ms = ms;
            self.idx.pop_front();
        }
    }
}

/// What the scheduler goes by: the run, its turn, the latest turn, its
/// handshake, open requests, answered choices, pending control write and speed.
type Sched = (
    RunState,
    TurnState,
    Option<TurnId>,
    Option<chasm_model::RunHandshake>,
    Vec<chasm_model::RequestId>,
    u32,
    Vec<ActionId>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Decodes the writes `writes` to the current run's agent.
fn inputs(
    projector: &mut Projector,
    writes: &[Write],
    attribute: &mut dyn FnMut(&mut CanonicalEvent, Option<u128>),
) -> Vec<ItemChange> {
    let mut changes = Vec::new();
    for w in writes {
        changes.extend(projector.input(w.req_id, &w.payload, w.wall_ms, w.obs_seq, attribute));
    }
    changes
}

/// Whether `write` is a prompt, as harnesses whose runs can be cut inside
/// ([`Projector::can_be_cut`]) take them. One that only looks like it costs
/// a mark.
fn is_prompt(write: &Write) -> bool {
    memchr::memmem::find(&write.payload, br#""type":"user""#).is_some()
}

/// A commit sent to the cache writer.
struct InFlight {
    answer: Receiver<Result<(), String>>,
    rows: cache::Batch,
}

struct Actor {
    engine: Arc<Engine>,
    session: String,
    backlog: Arc<Backlog>,
    /// `None` until the checkpoint is loaded.
    projector: Option<Projector>,
    io: Option<RunIo>,
    /// Items in their final form since the last commit.
    pending: BTreeMap<ItemSeq, Item>,
    /// Commits not answered yet, oldest first, with their rows, which are
    /// read from here until the cache holds them.
    in_flight: VecDeque<InFlight>,
    /// Lines decoded since the last commit.
    uncommitted: usize,
    /// The state changed since the last commit.
    dirty: bool,
    /// When it last committed.
    committed_at: Option<Instant>,
    /// The lease's connections, while the actor holds one: from when it
    /// first reads until it waits for work.
    leased: bool,
    db: Option<Connection>,
    cache: Option<Connection>,
    publish: SessionPub,
    /// What the scheduler goes by, as last published.
    sched: Option<Sched>,
    /// Answered once a [`Msg::CatchUp`]'s facts are reported, with what
    /// its decoding came to.
    caught_up: Option<(Sender<CaughtUp>, CaughtUp)>,
    /// The provider session last recorded as this session's.
    provider: Option<String>,
    /// A line of the current run waits (see [`crate::merge`]).
    waiting: bool,
    /// The harness's reader of the agent's own files, once loaded.
    observer: Option<Box<dyn Observer>>,
    /// Until when the agent's files are watched after its run ended.
    settle_until: Option<Instant>,
    /// A prompt was written to the agent during the turn running: it may
    /// start the next one, which a rewind to it then cuts at.
    steered: bool,
    /// What the session's rewinds keep of its evidence, once loaded.
    cuts: crate::rewind::Cuts,
    /// The session's moves, as last read ([`crate::moves`]).
    moves: Vec<crate::moves::Move>,
    /// It was offered a generated title ([`crate::titles`]).
    title_offered: bool,
    /// The activity already recorded for a project close.
    last_close_evidence: RefCell<Option<CloseEvidence>>,
    /// What reports were last worked out by ([`crate::report`]).
    reported: Option<ReportedBy>,
    /// The runs may hold usage or work not counted yet ([`crate::spent`],
    /// [`crate::pace`]).
    usage_due: bool,
    /// Whether this session is currently registered as running in
    /// [`crate::checkpoints::Tracker`].
    tracked_running: bool,
    /// Whether another agent overlapped in the same checkout during the turn
    /// that just ended.
    last_turn_shared: bool,
    /// The latest ended turn already observed, so historical turns loaded on
    /// startup/restart never trigger an end-of-turn snapshot.
    last_ended_turn: Option<TurnId>,
    /// Set once a live run event (`Msg::Line`, `Msg::Written`, `Msg::Ended`)
    /// has arrived on this actor, distinguishing live turn ends from cold
    /// startup replay.
    saw_live_event: bool,
    /// Idle-compaction message UUIDs already marked settled in `outbox`.
    retired_idle_compacts: HashSet<String>,
}

/// What a session's reports are worked out by: whether a turn runs, its
/// latest ended turn, open requests, unanswered inline questions, number
/// of agent prompts and number of background tasks that wake the agent,
/// and whether it goes on in another worktree ([`crate::worktree::going_on`]).
type ReportedBy = (
    bool,
    Option<chasm_model::TurnId>,
    Vec<chasm_model::RequestId>,
    Vec<String>,
    usize,
    usize,
    bool,
);

impl Drop for Actor {
    fn drop(&mut self) {
        if self.tracked_running {
            self.engine.checkpoints.turn_ended(&self.session);
            self.tracked_running = false;
        }
        self.release();
    }
}

impl Actor {
    fn new(engine: Arc<Engine>, id: SessionId, session: String, backlog: Arc<Backlog>) -> Self {
        let publish = SessionPub::new(
            id,
            engine.projection_epoch,
            crate::images::Images::new(&engine.paths.data_dir),
        );
        Self {
            engine,
            session,
            backlog,
            projector: None,
            io: None,
            pending: BTreeMap::new(),
            in_flight: VecDeque::new(),
            uncommitted: 0,
            dirty: false,
            committed_at: None,
            leased: false,
            db: None,
            cache: None,
            publish,
            sched: None,
            caught_up: None,
            provider: None,
            waiting: false,
            observer: None,
            settle_until: None,
            steered: false,
            cuts: Default::default(),
            moves: Vec::new(),
            title_offered: false,
            last_close_evidence: RefCell::new(None),
            reported: None,
            usage_due: false,
            tracked_running: false,
            last_turn_shared: false,
            last_ended_turn: None,
            saw_live_event: false,
            retired_idle_compacts: HashSet::new(),
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        let mut next = None;
        loop {
            let observing = self.observing();
            let timeout = if self.waiting {
                WAIT_RETRY
            } else if observing {
                OBSERVE_EVERY
            } else {
                IDLE
            };
            let facts_due = self.publish.facts_due();
            let commit_due = self.commit_due();
            let due = facts_due.into_iter().chain(commit_due).min();
            let timeout = due.map_or(timeout, |due| {
                timeout.min(due.saturating_duration_since(Instant::now()))
            });
            let received = match next.take() {
                Some(msg) => Ok(msg),
                None => {
                    self.release();
                    rx.recv_timeout(timeout)
                }
            };
            let msg = match received {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) if due.is_some_and(|due| Instant::now() >= due) => {
                    None
                }
                Err(RecvTimeoutError::Timeout) if self.waiting => {
                    let run = self.projector().cursor().run.expect("a waiting run");
                    Some(Msg::Written { run })
                }
                Err(RecvTimeoutError::Timeout) if observing => {
                    if !self.observe() {
                        continue;
                    }
                    None
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !self.idle() {
                        continue;
                    }
                    // Senders send with the registry locked, so nothing can
                    // arrive between this look and the removal.
                    let mut actors = self.engine.actors.lock().unwrap();
                    match rx.try_recv() {
                        Ok(msg) => Some(msg),
                        Err(TryRecvError::Empty | TryRecvError::Disconnected) => {
                            actors.remove(&self.session);
                            drop(actors);
                            self.engine.leases.free_pages();
                            if let Ok(conn) = self.engine.db.try_lock() {
                                let _ = conn.release_memory();
                            }
                            if let Ok(conn) = self.engine.cache.try_lock() {
                                let _ = conn.release_memory();
                            }
                            return;
                        }
                    }
                }
            };
            // Give publication a turn even if the inbox stays busy.
            let batch_until = facts_due.unwrap_or_else(|| Instant::now() + ACTIVITY_INTERVAL);
            if let Some(msg) = msg {
                self.handle(msg);
            }
            while Instant::now() < batch_until
                && let Ok(msg) = rx.try_recv()
            {
                self.handle(msg);
            }
            if self.backlog.behind.swap(false, Ordering::Relaxed)
                && let Err(e) = self.catch_up_live()
            {
                eprintln!("chasmd: session {}: {e}", self.session);
            }
            if self.commit_due().is_none_or(|due| Instant::now() >= due) {
                self.commit();
            }
            if self.decoding() {
                let changed = (self.observation()).is_some_and(|(observer, provider)| {
                    observer.refresh_streaming(provider, Instant::now())
                });
                if changed {
                    self.publish_observed();
                }
            } else {
                self.observe();
            }
            let reported = self.publish_state();
            // After the state, which a long session's first count would
            // hold up.
            if std::mem::take(&mut self.usage_due) {
                self.count_usage();
            }
            if let Some((done, result)) = self.caught_up.take() {
                let reported = match reported {
                    true => Ok(()),
                    false => Err("its facts couldn't be reported".to_owned()),
                };
                let _ = done.send(result.and(reported));
                if self.idle() {
                    // As at the idle timeout.
                    let mut actors = self.engine.actors.lock().unwrap();
                    match rx.try_recv() {
                        Ok(msg) => next = Some(msg),
                        Err(TryRecvError::Empty | TryRecvError::Disconnected) => {
                            actors.remove(&self.session);
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Counts what the session's runs report using since the last count, and
    /// measures how the agent worked, and publishes what changed.
    fn count_usage(&mut self) {
        let (source, session) = (self.engine.source.clone(), self.session.clone());
        let paced = (self.db()).and_then(|db| crate::pace::count(db, &source, &session));
        let mut changed = false;
        match paced {
            Ok(pace) => {
                changed = pace != self.publish.pace;
                self.publish.pace = pace;
            }
            Err(e) => eprintln!("chasmd: session {session}: cannot measure its agent: {e}"),
        }
        let counted = self.db().and_then(|db| {
            crate::spent::count(db, &source, &session)?;
            crate::spent::total(db, &session).map_err(|e| e.to_string())
        });
        match counted {
            Ok(usage) => {
                changed |= usage != self.publish.usage;
                self.publish.usage = usage;
            }
            Err(e) => eprintln!("chasmd: session {session}: cannot count its usage: {e}"),
        }
        if changed {
            self.publish_state();
        }
    }

    /// Whether the session has no run being decoded, no subscription and
    /// no agent files to watch.
    fn idle(&mut self) -> bool {
        !self.engine.secrets.active(&self.session)
            && self.publish.facts_due().is_none()
            && !self.publish.subscribed()
            && !self.decoding()
            && !self.settling()
    }

    fn decoding(&self) -> bool {
        self.projector
            .as_ref()
            .is_some_and(|p| p.cursor().run.is_some() && !p.cursor().ended)
    }

    fn settling(&self) -> bool {
        self.settle_until.is_some_and(|t| Instant::now() < t)
    }

    /// Whether the agent's files are read again on a timer.
    fn observing(&self) -> bool {
        self.observer.is_some() && (self.decoding() || self.settling())
    }

    /// The publisher, and the items it publishes from. Only once loaded;
    /// `None`, said why, if the cache can't be read.
    fn split(&mut self) -> Option<(&mut SessionPub, Items<'_>)> {
        if let Err(e) = self.cache() {
            eprintln!("chasmd: session {}: {e}", self.session);
            return None;
        }
        let projector = self.projector.as_ref().expect("loaded");
        let items = Items {
            cache: self.cache.as_ref().expect("borrowed"),
            session: &self.session,
            newer: self
                .in_flight
                .iter()
                .flat_map(|c| c.rows.iter().map(|(seq, item)| (*seq, item)))
                .chain(self.pending.iter().map(|(seq, item)| (*seq, item)))
                .chain(projector.open_items())
                .collect(),
            observed: self.observer.as_ref().and_then(|o| o.observed()),
        };
        Some((&mut self.publish, items))
    }

    fn record_close_evidence(&self, live: &LiveState) {
        let evidence = CloseEvidence {
            activity: ProjectCloseActivity::observed(
                crate::publish::clock(live, self.io.as_ref().map_or(0, |io| io.last_ms)),
                matches!(&live.turn, TurnState::Running { cause, .. } if !cause.is_idle_compact()),
                !live.open_requests.is_empty(),
            ),
            last_turn: live.last_turn,
            open_requests: live.open_requests.iter().map(|r| r.id.clone()).collect(),
        };
        let mut last = self.last_close_evidence.borrow_mut();
        if last.as_ref() == Some(&evidence) {
            return;
        }
        *last = Some(evidence.clone());
        self.engine
            .close_evidence()
            .insert(self.session.clone(), evidence);
    }

    /// Retires `compact:*:idle` outbox rows whose response has been projected,
    /// so `scheduler::in_flight` stops holding concurrent user prompts.
    fn retire_idle_compacts(&mut self) -> bool {
        let Some(projector) = self.projector.as_ref() else {
            return false;
        };
        let pending: Vec<String> = projector
            .settled_idle_compacts()
            .iter()
            .filter(|uuid| !self.retired_idle_compacts.contains(*uuid))
            .cloned()
            .collect();
        if pending.is_empty() {
            return false;
        }
        let driver = projector.driver();
        if self.db().is_err() {
            return false;
        }
        let db = self.db.as_ref().unwrap();
        let mut retired_any = false;
        if let Ok(rows) = db
            .prepare_cached(
                "SELECT intent_id, req_id FROM outbox \
                 WHERE session_id = ?1 AND intent_id GLOB 'compact:*:idle' \
                 AND retired_by IS NULL",
            )
            .and_then(|mut stmt| {
                stmt.query_map([&self.session], |r| {
                    let id: String = r.get(0)?;
                    let bytes: Vec<u8> = r.get(1)?;
                    let req_id = <[u8; 16]>::try_from(bytes.as_slice())
                        .map(u128::from_be_bytes)
                        .ok();
                    Ok((id, req_id))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
        {
            for (intent_id, req_id) in rows {
                if let Some(req_id) = req_id
                    && pending
                        .iter()
                        .any(|uuid| driver.idle_compact_matches(req_id, uuid))
                    && db
                        .execute(
                            "UPDATE outbox SET retired_by = 'settled' \
                             WHERE intent_id = ?1 AND retired_by IS NULL",
                            [&intent_id],
                        )
                        .is_ok_and(|n| n > 0)
                {
                    retired_any = true;
                }
            }
        }
        for uuid in pending {
            self.retired_idle_compacts.insert(uuid);
        }
        retired_any
    }

    /// Publishes the live state and reports changed facts to the index.
    /// Publishes what changed of the session's state; whether the index
    /// has its facts.
    fn publish_state(&mut self) -> bool {
        if self.projector.is_none() {
            return false;
        }
        let retired_any = self.retire_idle_compacts();
        if self.db().is_err() {
            return false;
        }
        let live = Self::overlaid(self.projector.as_ref().unwrap(), &self.observer);
        let live = &*live;
        if self.publish.secret.is_some() || self.engine.secrets.active(&self.session) {
            self.publish.secret = self.engine.secrets.sync(&self.session, self.secret_turn());
        }
        self.record_close_evidence(live);
        if !live.commands.is_empty() {
            // The agent's own list stands for chasmd's.
            self.publish.set_catalog(None);
        }
        let db = self.db.as_ref().unwrap();
        let is_running = matches!(
            &live.turn,
            TurnState::Running { cause, .. } if !matches!(cause, chasm_model::TurnCause::Compact { .. })
        );
        if is_running && !self.tracked_running {
            if let Ok(Some(checkout)) = crate::checkpoints::checkout_of(db, &self.session) {
                self.engine
                    .checkpoints
                    .turn_started(&self.session, &checkout);
                self.tracked_running = true;
            }
        } else if !is_running && self.tracked_running {
            self.last_turn_shared |= self.engine.checkpoints.turn_ended(&self.session);
            self.tracked_running = false;
        }
        let new_end = live.last_turn_end.as_ref().map(|e| e.turn);
        if !self.saw_live_event {
            self.last_ended_turn = new_end;
        } else if new_end.is_some() && new_end != self.last_ended_turn {
            self.last_ended_turn = new_end;
            // Always drain active-turn tracking here too: a short turn that
            // started and ended within one batch may have been registered by
            // the scheduler without `tracked_running` ever turning true.
            self.tracked_running = false;
            let was_shared = std::mem::take(&mut self.last_turn_shared)
                | self.engine.checkpoints.turn_ended(&self.session);
            if let Ok(Some((action, cwd))) =
                crate::checkpoints::latest_started_prompt(db, &self.session)
            {
                let checkout = crate::checkpoints::checkout_of(db, &self.session)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| cwd.clone());
                let wait = self
                    .engine
                    .checkpoints
                    .begin_end(&self.session, &action, &checkout);
                let _ = self
                    .engine
                    .out
                    .turn_ends
                    .send(crate::checkpoints::TurnEndEvent {
                        session: self.session.clone(),
                        action,
                        cwd,
                        was_shared,
                        wait,
                    });
            }
        }
        self.publish.live_changed(live, db);
        let sched = (
            live.run.clone(),
            live.turn.clone(),
            live.last_turn,
            live.handshake.clone(),
            (live.open_requests.iter().chain(&live.sending_back))
                .map(|r| r.id.clone())
                .collect(),
            live.choices_answered,
            self.projector().missed_steers().to_vec(),
            live.mode_answer.as_ref().map(|a| a.id.clone()),
            self.projector().pending_control().map(|(key, _)| key),
            live.speed.as_ref().map(|r| r.tier.clone()),
        );
        if self.sched.as_ref() != Some(&sched) || retired_any {
            // A turn's end may let the next prompt go, a handshake's step
            // the next step, a request's answer a restart.
            self.sched = Some(sched);
            self.engine.poke(&self.session);
        }
        if !self.title_offered && crate::titles::wanted(live, self.projector().driver()) {
            self.title_offered = true;
            self.engine.offer_title(&self.session);
        }
        let turn = self.projector().report();
        // Its agent goes on elsewhere by itself: that turn is the one to
        // report.
        let going_on = match &live.last_turn_end {
            Some(end) if turn.prompt_count() > 0 => {
                crate::worktree::going_on(db, &self.session, end.at_ms).unwrap_or(false)
            }
            _ => false,
        };
        let open_questions = crate::command::open_pending_questions(db, &self.session, live)
            .unwrap_or_else(|_| live.pending_questions.clone());
        let reported = (
            // A turn its run's end cut off has no end of its own.
            matches!(&live.turn, TurnState::Running { cause, .. } if !cause.is_idle_compact()),
            live.last_turn_end.as_ref().map(|e| e.turn),
            live.open_requests.iter().map(|r| r.id.clone()).collect(),
            open_questions.iter().map(|q| q.id.clone()).collect(),
            turn.prompt_count(),
            crate::report::wakers(live).count(),
            going_on,
        );
        if self.reported.as_ref() != Some(&reported) {
            if let Ok(session) = self.session.parse() {
                let enrolled = crate::report::open_turn_prompts(db, session);
                let mut owed = crate::report::owed_with_obligations(
                    session,
                    live,
                    &open_questions,
                    turn,
                    turn.recorded(session, db),
                    crate::now_ms(),
                    self.projector().last_activity_ms(),
                    self.projector().driver().wakes_for_tasks(),
                    &enrolled,
                );
                if let (Some(first), Some(end)) = (turn.first(), &live.last_turn_end)
                    && !owed.is_empty()
                {
                    let armed_in = crate::schedule::armed_in(session, first);
                    match crate::schedule::wake_ups(db, &armed_in, end.at_ms) {
                        Ok(mut wake_ups) => {
                            wake_ups.extend((going_on.then(|| turn.owes(session))).map(
                                |reports| crate::schedule::ArmedWakeup {
                                    due_ms: end.at_ms
                                        + crate::report::WAKE_UP_WAIT.as_millis() as i64,
                                    reports,
                                },
                            ));
                            crate::report::hold_for_wake_up(
                                &mut owed,
                                live,
                                &wake_ups,
                                crate::now_ms(),
                            )
                        }
                        Err(e) => eprintln!("chasmd: session {session}: {e}"),
                    }
                }
                self.publish.finish_due = (owed.iter())
                    .find_map(crate::report::Owed::quiet_turn)
                    .filter(|end| finish_open(db, session, turn, *end));
                let due = crate::report::Due { session, owed };
                let _ = (self.engine.out.reports).send(crate::report::Msg::Due(due));
            }
            self.reported = Some(reported);
        }
        let at_ms = self.projector().last_activity_ms();
        self.publish.state_ms = self.projector().changed_ms();
        self.publish.held = self.engine.prompts_held(&self.session);
        if let Some(facts) = self.publish.facts(live, at_ms, db, Instant::now())
            && let Ok(session) = self.session.parse()
        {
            let _ = (self.engine.out.global).send(GlobalMsg::Facts {
                session,
                facts: Box::new(facts),
            });
        }
        self.publish.reported()
    }

    fn secret_turn(&self) -> Option<TurnId> {
        let live = self.projector.as_ref()?.live();
        if let RunState::Running { run } = live.run
            && let TurnState::Running { turn, cause, .. } = &live.turn
            && !cause.is_idle_compact()
            && run == turn.run
            && !crate::stop::is_stopped(self.db.as_ref()?, &self.session, run).unwrap_or(true)
        {
            Some(*turn)
        } else {
            None
        }
    }

    fn current_secret_turn(&mut self) -> Option<TurnId> {
        self.catch_up().ok()?;
        self.catch_up_live().ok()?;
        self.db().ok()?;
        self.secret_turn()
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Line {
                run,
                offset,
                record,
            } => {
                self.saw_live_event = true;
                self.backlog
                    .bytes
                    .fetch_sub(held(&record), Ordering::Relaxed);
                if let Err(e) = self.line(run, offset, record.as_record()) {
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
            }
            Msg::Ended { run } => {
                self.saw_live_event = true;
                self.usage_due = true;
                // The latter captures one a rewind ended before its agent
                // exited.
                if let Err(e) = self.reach(run, true).and_then(|()| self.catch_up()) {
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
            }
            Msg::Written { run } => {
                self.saw_live_event = true;
                if let Err(e) = self.written(run) {
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
            }
            Msg::Timeline {
                after,
                limit,
                reply,
            } => {
                let _ = reply.send(self.timeline(after, limit));
            }
            Msg::LastWork(spans, reply) => {
                let _ = reply.send(self.last_work(&spans));
            }
            Msg::UserMessages(reply) => {
                let _ = reply.send(self.user_messages());
            }
            Msg::Item(id, reply) => {
                let item = self.catch_up().and_then(|()| {
                    let (_, items) = self.split().ok_or("its cache can't be read")?;
                    Ok(items.item(&id)?.map(std::borrow::Cow::into_owned))
                });
                let _ = reply.send(item);
            }
            Msg::Mcp(run, servers) => self.publish.mcp = Some((run, servers)),
            Msg::ReofferReports => {
                match self.catch_up() {
                    Ok(()) => {
                        self.observe();
                    }
                    Err(e) => eprintln!("chasmd: session {}: {e}", self.session),
                }
                self.reported = None;
            }
            Msg::Live(reply) => {
                let live = self.catch_up().map(|()| {
                    self.observe();
                    self.retire_idle_compacts();
                    let live = self.live().into_owned();
                    self.record_close_evidence(&live);
                    Snapshot {
                        live,
                        shell_activity: self.projector().shell_activity(),
                        prompt_cache: self.projector().prompt_cache(),
                        missed_steers: self.projector().missed_steers().to_vec(),
                        control: self.projector().pending_control(),
                        turn: self.projector().report().first(),
                        owes: match self.session.parse() {
                            Ok(me) => self.projector().report().owes(me),
                            Err(_) => Vec::new(),
                        },
                        active_ms: self.projector().last_activity_ms(),
                    }
                });
                let _ = reply.send(live);
            }
            Msg::CatchUp(done) => self.caught_up = Some((done, self.catch_up())),
            Msg::Subscribe { conn, sub, topic } => {
                // A snapshot shows every run whose end is recorded.
                if let Err(e) = self.catch_up() {
                    eprintln!("chasmd: session {}: {e}", self.session);
                    if self.projector.is_none() {
                        conn.close();
                        return;
                    }
                }
                self.commit();
                if self.db().is_err() {
                    conn.close();
                    return;
                }
                self.observe();
                if matches!(topic, Topic::Live { .. }) {
                    self.usage_due = true;
                    if self.publish.pace.is_none() {
                        let session = self.session.clone();
                        self.publish.pace = (self.db().ok())
                            .and_then(|db| crate::pace::so_far(db, &session).ok().flatten());
                    }
                    if self.publish.usage.is_none() {
                        let session = self.session.clone();
                        self.publish.usage = (self.db().ok())
                            .and_then(|db| crate::spent::total(db, &session).ok().flatten());
                    }
                    self.refresh_catalog(conn.is_app() || self.publish.app_watches_live());
                    // Opened in the app: what its agent starts with is read
                    // again, as its settings may have changed.
                    if conn.is_app()
                        && let Ok(id) = self.session.parse()
                    {
                        let _ = self.engine.out.global.send(GlobalMsg::StartDefaults(id));
                    }
                }
                let live = self.live().into_owned();
                let db = self.db.take().expect("opened");
                match self.split() {
                    Some((publish, items)) => {
                        publish.subscribe(conn, sub, topic, &items, &live, &db)
                    }
                    None => conn.close(),
                }
                self.db = Some(db);
            }
            Msg::Unsubscribe { conn, sub } => self.publish.unsubscribe(conn, sub),
            Msg::Closed(conn) => self.publish.closed(conn),
            Msg::LoadOlder {
                conn,
                sub,
                cursor,
                until,
            } => {
                if self.projector.is_some()
                    && let Some((publish, items)) = self.split()
                {
                    publish.load_older(conn, sub, cursor, until, &items);
                }
            }
            Msg::SecretWritten(done) => {
                let turn = self.current_secret_turn();
                self.engine.secrets.finish(&self.session, turn, done);
            }
            Msg::Fetch {
                conn,
                req,
                what: SessionFetch::Secret(request),
            } => {
                let turn = self.current_secret_turn();
                if let Some(job) = self.engine.secrets.fetch(
                    &self.session,
                    turn,
                    crate::secrets::Caller(conn, req),
                    request,
                ) {
                    let engine = self.engine.clone();
                    let session = self.session.clone();
                    thread::spawn(move || {
                        let done = engine.secrets.write(job);
                        engine.tell(&session, Msg::SecretWritten(done));
                    });
                }
            }
            Msg::Fetch {
                conn,
                req,
                what: SessionFetch::Read(what),
            } => {
                if conn.is_closed() {
                    return;
                }
                // As a snapshot would show it.
                if let Err(e) = self.catch_up() {
                    if self.projector.is_none() {
                        conn.push_global(chasm_protocol::ServerMsg::FetchResult {
                            req,
                            body: Err(chasm_protocol::FetchError::Internal { message: e }),
                        });
                        return;
                    }
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
                let source = self.engine.source.clone();
                // Only a preview reads the live state.
                let live = matches!(what, SessionRead::Peek { preview: true, .. }).then(|| {
                    self.observe();
                    self.live().into_owned()
                });
                let driver = self.projector().driver();
                if let Err(message) = self.db() {
                    conn.push_global(chasm_protocol::ServerMsg::FetchResult {
                        req,
                        body: Err(chasm_protocol::FetchError::Internal { message }),
                    });
                    return;
                }
                let db = self.db.take().expect("opened");
                let Some((publish, items)) = self.split() else {
                    self.db = Some(db);
                    conn.push_global(chasm_protocol::ServerMsg::FetchResult {
                        req,
                        body: Err(chasm_protocol::FetchError::Internal {
                            message: "cannot read the cache".to_owned(),
                        }),
                    });
                    return;
                };
                let spool = Spool {
                    source: &source,
                    driver,
                };
                publish.fetch(&conn, req, what, &items, live.as_ref(), spool, &db);
                self.db = Some(db);
            }
            Msg::Rewound => {
                self.saw_live_event = false;
                if let Err(e) = self.reproject() {
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
            }
            Msg::Moved => {
                // Its run's end comes first, if this actor hasn't seen it.
                let shown = self
                    .catch_up()
                    .and_then(|()| self.load_moves())
                    .and_then(|()| self.show_moves());
                if let Err(e) = shown {
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
                self.publish.control_changed();
                self.refresh_catalog(self.publish.app_watches_live());
            }
            Msg::CatalogChanged => {
                self.refresh_catalog(self.publish.app_watches_live());
                self.observe_and_publish();
            }
            Msg::ControlChanged => {
                self.publish.control_changed();
                self.tell_queue_moved();
                // Loaded, so its facts are published.
                if let Err(e) = self.load() {
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
            }
            Msg::Acked(ack) => {
                if let Err(e) = self.catch_up() {
                    eprintln!("chasmd: session {}: {e}", self.session);
                }
                self.publish.control_changed();
                self.tell_queue_moved();
                // The session's harness may have changed, or its list of
                // commands gone stale.
                self.refresh_catalog(self.publish.app_watches_live());
                self.observe_and_publish();
                // Behind the facts just sent.
                let _ = self.engine.out.global.send(GlobalMsg::Ack(ack));
            }
        }
    }

    fn tell_queue_moved(&self) {
        if let Ok(id) = self.session.parse() {
            let _ = self.engine.out.global.send(GlobalMsg::QueueMoved(id));
        }
    }

    fn projector(&self) -> &Projector {
        self.projector.as_ref().expect("loaded")
    }

    /// Gives the publisher the commands chasmd lists for the session
    /// ([`crate::slash`]) while `watched`, the app's `Live` subscription
    /// shows them, and the agent hasn't reported its own.
    fn refresh_catalog(&mut self, watched: bool) {
        let reported = self
            .projector
            .as_ref()
            .is_none_or(|p| !p.live().commands.is_empty());
        if !watched || reported {
            self.publish.set_catalog(None);
            return;
        }
        let session = self.session.clone();
        let row = self.db().ok().and_then(|db| {
            db.query_row(
                "SELECT harness, cwd FROM sessions WHERE session_id = ?1",
                [&session],
                |r| Ok((crate::harness::column(r, 0)?, r.get::<_, String>(1)?)),
            )
            .ok()
        });
        let catalog =
            row.and_then(|(harness, cwd)| self.engine.catalog(&session, harness, Path::new(&cwd)));
        self.publish.set_catalog(catalog);
    }

    /// The live state with what the observer read of the agent's files.
    fn live(&self) -> Cow<'_, LiveState> {
        Self::overlaid(self.projector(), &self.observer)
    }

    fn overlaid<'a>(
        projector: &'a Projector,
        observer: &Option<Box<dyn Observer>>,
    ) -> Cow<'a, LiveState> {
        match observer {
            Some(observer) => {
                let mut live = projector.live().clone();
                observer.apply(&mut live);
                Cow::Owned(live)
            }
            None => Cow::Borrowed(projector.live()),
        }
    }

    /// Publishes the live state with what the agent's files say now. A
    /// session just loaded shows its agent's title from its first
    /// publication, and isn't offered a generated title it doesn't need.
    fn observe_and_publish(&mut self) {
        self.observe();
        self.publish_state();
    }

    /// Reads what changed in the agent's own files, once the session is
    /// loaded and its agent has named its session, and says whether
    /// anything did.
    fn observe(&mut self) -> bool {
        let changed = self
            .observation()
            .is_some_and(|(observer, provider)| observer.refresh(provider));
        if changed {
            self.publish_observed();
        }
        changed
    }

    /// Publishes what changed of the scopes the observer reads beside the
    /// projection ([`crate::publish::session::Observed`]).
    fn publish_observed(&mut self) {
        if self.observer.as_ref().and_then(|o| o.observed()).is_none() {
            return;
        }
        if let Some((publish, items)) = self.split() {
            publish.observed(&items);
        }
    }

    fn observation(&mut self) -> Option<(&mut dyn Observer, &str)> {
        let provider = self
            .projector
            .as_ref()?
            .live()
            .provider_session
            .as_deref()?;
        Some((self.observer.as_mut()?.as_mut(), provider))
    }

    /// Records the provider session the run reports as this session's,
    /// once per change. Failing, it tries again on the next line.
    fn record_provider(&mut self) {
        let Some(sid) = self.projector().live().provider_session.clone() else {
            return;
        };
        if self.provider.as_ref() == Some(&sid) {
            return;
        }
        let session = self.session.clone();
        let run = self.projector().cursor().run;
        let recorded = self.db().and_then(|db| {
            db.execute(
                "INSERT OR REPLACE INTO provider_sessions (provider_session_id, session_id) \
                 VALUES (?1, ?2)",
                [&sid, &session],
            )
            .and_then(|_| match run {
                Some(run) => crate::rewind::named(db, &session, run, &sid),
                None => Ok(()),
            })
            .map_err(|e| e.to_string())
        });
        match recorded {
            Ok(_) => self.provider = Some(sid),
            Err(e) => eprintln!("chasmd: cannot record session {session}'s provider session: {e}"),
        }
    }

    /// The session's profile, whose directories its agent keeps its files
    /// in; `None`, said why, if it can't be resolved.
    fn profile(&mut self) -> Option<crate::profile::Profile> {
        let config = self.engine.settings.config();
        let session = self.session.clone();
        let db = self.db().ok()?;
        crate::profile::of_session(db, &config, &session)
            .inspect_err(|e| eprintln!("chasmd: session {session}: {e}"))
            .ok()
    }

    /// The agent's sessions this session has held, for its observer;
    /// none where they can't be read, said why.
    fn conversations(&mut self) -> Vec<String> {
        let session = self.session.clone();
        let db = match self.db() {
            Ok(db) => db,
            Err(e) => {
                eprintln!("chasmd: session {session}: {e}");
                return Vec::new();
            }
        };
        crate::harness::provider_sessions(db, &session)
            .inspect_err(|e| eprintln!("chasmd: session {session}: {e}"))
            .unwrap_or_default()
    }

    /// Takes a lease ([`Leases`]) unless the actor holds one.
    fn lease(&mut self) {
        if !self.leased {
            (self.db, self.cache) = self.engine.leases.take();
            self.leased = true;
        }
    }

    /// The lease's connection to chasm.sqlite, held until [`Self::release`].
    fn db(&mut self) -> Result<&Connection, String> {
        self.lease();
        if self.db.is_none() {
            let path = &self.engine.leases.db_path;
            self.db =
                Some(open_db(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?);
        }
        Ok(self.db.as_ref().unwrap())
    }

    /// The lease's connection to the cache, held until [`Self::release`].
    fn cache(&mut self) -> Result<&Connection, String> {
        self.lease();
        if self.cache.is_none() {
            let path = &self.engine.leases.cache_path;
            let conn = cache::open_reader(path)
                .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
            self.cache = Some(conn);
        }
        Ok(self.cache.as_ref().unwrap())
    }

    /// Gives the lease back, as before waiting for work.
    fn release(&mut self) {
        if std::mem::take(&mut self.leased) {
            self.engine.leases.give(self.db.take(), self.cache.take());
        }
    }

    /// Restores the checkpoint, or starts from nothing, and rebuilds the
    /// mapper of an unended run.
    fn load(&mut self) -> Result<(), String> {
        if self.projector.is_some() {
            return Ok(());
        }
        // A commit of an actor of the session that exited may be queued.
        self.engine.writer.flush();
        let checkpoint = {
            self.cache()?;
            cache::checkpoint(self.cache.as_ref().unwrap(), &self.session)
                .map_err(|e| e.to_string())?
        };
        let session = self.session.clone();
        let driver = crate::harness::session_driver(self.db()?, &session)?;
        let cuts = crate::rewind::Cuts::load(self.db()?, &session)?;
        let restored = checkpoint.map(|c| {
            let cache = self.cache.as_ref().unwrap();
            let ids = |from| cache::ids(cache, &session, from).map_err(|e| e.to_string());
            let mut projector = Projector::restore(driver, &c.state, ids)?;
            let elided = projector.elided_report_seqs();
            if !elided.is_empty() {
                projector.restore_report_texts(cache::report_texts(cache, &session, &elided)?);
            }
            if projector.rewinds() == cuts.key {
                return Ok(projector);
            }
            // Decoded before a rewind, its undo, or its files' outcome.
            self.go_back(driver, &cuts, projector.rewinds())?
                .ok_or_else(|| "its rewinds changed".to_owned())
        });
        let fresh = !matches!(restored, Some(Ok(_)));
        let mut projector = match restored {
            Some(Ok(projector)) => projector,
            Some(Err(e)) => {
                eprintln!("chasmd: session {}: {e}; projecting it again", self.session);
                self.engine
                    .writer
                    .clear(&self.session)
                    .map_err(|e| format!("cannot clear its cache: {e}"))?;
                Projector::new(driver)
            }
            None => Projector::new(driver),
        };
        if fresh {
            projector.set_rewinds(cuts.key.clone());
        }
        self.cuts = cuts;
        let cursor = projector.cursor();
        if let (true, Some(run)) = (projector.needs_warm(), cursor.run) {
            let mut io = RunIo::new(run);
            let mut splitter = LineSplitter::at(0);
            let mut lines = Vec::new();
            let (source, session) = (self.engine.source.clone(), self.session.clone());
            read_in_log(&mut io, &source, &session)?;
            // The evidence before the checkpoint is all on disk, so it
            // merges as a final run's does.
            source
                .read_out(&session, run, 0, Some(cursor.offset), &mut |_, chunk| {
                    splitter.push(chunk, |offset, r| lines.push((offset, r.to_buf())));
                    for (offset, record) in lines.drain(..) {
                        let end = offset + record.as_record().len();
                        let (at_ms, obs_seq) =
                            self.time(&mut io, end, true).map_err(io::Error::other)?;
                        io.passed(end);
                        for write in io.merge.before(obs_seq, Mode::Final).unwrap_or_default() {
                            projector.warm(write.evidence());
                        }
                        // The mapper never saw a line too long to keep.
                        if let RecordBuf::Line(line) = &record {
                            projector.warm(RunEvidence::Out {
                                offset,
                                line,
                                at_ms,
                            });
                        }
                    }
                    Ok(())
                })
                .map_err(|e| format!("cannot read run {run}: {e}"))?;
            for write in io.merge.after(cursor.obs_seq, Mode::Final) {
                projector.warm(write.evidence());
            }
            projector.warmed();
            self.io = Some(io);
        }
        let conversations = self.conversations();
        self.observer = self.profile().and_then(|profile| {
            projector.driver().observer(
                self.engine.source(),
                &self.session,
                &profile,
                conversations,
            )
        });
        self.projector = Some(projector);
        // A fork's timeline starts with what it copied; once a run's
        // checkpoint commits them, the cache has them.
        if fresh && let Some(items) = crate::fork::seed(self.db()?, &session)? {
            let changes = self.projector.as_mut().expect("loaded").seed(items);
            self.collect(&changes);
        }
        self.load_moves()?;
        self.show_moves()
    }

    /// Takes the cached projection, decoded with the rewinds `key`, back to
    /// the latest mark before the first evidence that `cuts` keeps
    /// otherwise, and returns the projector there; `None` if no mark is.
    fn go_back(
        &mut self,
        driver: &'static dyn crate::harness::HarnessDriver,
        cuts: &crate::rewind::Cuts,
        key: &[(ActionId, chasm_model::RewoundFiles)],
    ) -> Result<Option<Projector>, String> {
        let was = Some(&self.cuts).filter(|was| was.key == key);
        let Some((run, seq)) = cuts.same_up_to(key, was) else {
            return Ok(None);
        };
        // A mark inside a run is one to end the run at: to decode more of
        // it, as once the rewind is undone, takes a mapper that saw it all.
        let ends = cuts.cut(run).is_some_and(|cut| cut.seq == seq);
        let at = MarkAt::before(run, if ends { seq } else { 0 });
        self.cache()?;
        let (cache, session) = (self.cache.as_ref().unwrap(), &self.session);
        let Some(mark) = cache::mark_for(cache, session, at).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let back =
            crate::projector::go_back(&mark.state, cuts.key.clone(), mark.at == at, |seqs| {
                cache::report_texts(cache, session, seqs)
            })?;
        let state = back.checkpoint.state.clone();
        self.engine.writer.go_back(
            session,
            (mark.at, mark.next_item),
            back.items,
            back.checkpoint,
        )?;
        let ids = |from| cache::ids(cache, session, from).map_err(|e| e.to_string());
        let mut projector = Projector::restore(driver, &state, ids)?;
        let elided = projector.elided_report_seqs();
        if !elided.is_empty() {
            projector.restore_report_texts(cache::report_texts(cache, session, &elided)?);
        }
        Ok(Some(projector))
    }

    fn load_moves(&mut self) -> Result<(), String> {
        let session = self.session.clone();
        self.moves = crate::moves::of_session(self.db()?, &session)
            .map_err(|e| format!("cannot read its moves: {e}"))?;
        Ok(())
    }

    /// Shows the session's moves that come before the next run to decode:
    /// those whose last run before them is decoded, or was dropped by a
    /// rewind.
    fn show_moves(&mut self) -> Result<(), String> {
        let cursor = self.projector().cursor();
        if cursor.run.is_some() && !cursor.ended {
            return Ok(());
        }
        let due: Vec<_> = (self.moves.iter())
            .filter(|m| !self.projector().shows_move(m.action))
            .cloned()
            .collect();
        if due.is_empty() {
            return Ok(());
        }
        let next = self
            .runs()?
            .find(|r| Some(*r) > cursor.run && !self.cuts.skipped(*r));
        for moved in due {
            if next.is_some_and(|next| next <= moved.after_run) {
                break;
            }
            let changes = self.projector.as_mut().expect("loaded").moved(&moved);
            self.collect(&changes);
            self.dirty = true;
        }
        Ok(())
    }

    /// Projects the session again from its evidence, as its rewinds keep
    /// it now, as far back as that differs, and gives its timeline
    /// subscriptions the new timeline.
    fn reproject(&mut self) -> Result<(), String> {
        if self.projector.is_none() {
            return self.load();
        }
        let session = self.session.clone();
        let rewound = crate::rewind::Cuts::load(self.db()?, &session)
            .map(|cuts| cuts.key != self.projector().rewinds());
        // Its commits land before the cache is changed.
        self.engine.writer.flush();
        self.settle();
        self.in_flight.clear();
        self.pending.clear();
        self.projector = None;
        self.io = None;
        self.waiting = false;
        self.uncommitted = 0;
        self.dirty = false;
        self.observer = None;
        self.settle_until = None;
        self.steered = false;
        self.publish.pause();
        // With the rewinds it was decoded with, something else it starts
        // from changed. With others, loading it goes back as far as they
        // say.
        let projected = rewound
            .and_then(|rewound| match rewound {
                true => Ok(()),
                false => (self.engine.writer)
                    .clear(&self.session)
                    .map_err(|e| format!("cannot clear its cache: {e}")),
            })
            .and_then(|()| self.catch_up())
            .and_then(|()| {
                // The run still going, if a rewind kept it.
                match self.runs()?.next_back() {
                    Some(run) if !self.cuts.skipped(run) && self.recorded_end(run)?.is_none() => {
                        self.written(run)
                    }
                    _ => Ok(()),
                }
            });
        self.commit();
        match &self.projector {
            Some(_) => {
                if let Some((publish, items)) = self.split() {
                    publish.reprojected(&items);
                }
            }
            None => self.publish.close_timelines(),
        }
        projected
    }

    fn line(&mut self, run: RunSeq, offset: u64, record: Record<'_>) -> Result<(), String> {
        self.reach(run, false)?;
        let cursor = self.projector().cursor();
        if cursor.run != Some(run) || cursor.ended || offset < cursor.offset {
            return Ok(());
        }
        if offset > cursor.offset {
            let (.., waiting) = self.read(run, Some(offset), false)?;
            let reached = self.projector().cursor().offset;
            if waiting {
                return Ok(());
            }
            if reached != offset {
                return Err(format!(
                    "run {run}: a line at {offset}, but out.bin has one at {reached}"
                ));
            }
        }
        self.apply(offset, record, false).map(drop)
    }

    /// Decodes what a write to the live `run`'s agent let through: the
    /// lines waiting for it, and the writes after them.
    fn written(&mut self, run: RunSeq) -> Result<(), String> {
        self.reach(run, false)?;
        let cursor = self.projector().cursor();
        if cursor.run != Some(run) || cursor.ended {
            return Ok(());
        }
        self.read(run, None, false)?;
        self.writes(Mode::Live)
    }

    fn runs(&self) -> Result<impl DoubleEndedIterator<Item = RunSeq> + use<>, String> {
        let runs = self
            .engine
            .source
            .runs(&self.session)
            .map_err(|e| format!("cannot list runs: {e}"))?
            .into_iter();
        Ok(runs)
    }

    /// Decodes every run before `run`, finishing each with its recorded
    /// end, and starts `run`; with `end`, finishes `run` too. One a rewind
    /// cut is finished either way: it goes no further than the cut.
    fn reach(&mut self, run: RunSeq, end: bool) -> Result<(), String> {
        self.load()?;
        loop {
            let cursor = self.projector().cursor();
            match cursor.run {
                Some(current) if current > run => return Ok(()),
                Some(current) if current == run => {
                    if !cursor.ended && (end || self.cuts.cut(run).is_some()) {
                        self.finish(run)?;
                    }
                    return Ok(());
                }
                Some(current) if !cursor.ended => self.finish(current)?,
                _ => {
                    let next = self
                        .runs()?
                        .find(|r| Some(*r) > cursor.run && *r <= run && !self.cuts.skipped(*r));
                    match next {
                        Some(next) => self.begin(next),
                        // A rewind dropped it.
                        None if self.cuts.skipped(run) => return Ok(()),
                        None => self.begin(run),
                    }
                }
            }
        }
    }

    /// Decodes the complete lines of the current run that dropped lines
    /// left on disk.
    fn catch_up_live(&mut self) -> Result<(), String> {
        // A failed reprojection leaves it unloaded.
        self.load()?;
        match self.projector().cursor().run {
            Some(run) => self.written(run),
            None => Ok(()),
        }
    }

    /// Walks the ordered runs up to the first kept run without a recorded
    /// end, which ends all the same if a rewind cut it: nothing its agent
    /// still does is kept.
    fn catch_up(&mut self) -> Result<(), String> {
        self.load()?;
        for run in self.runs()? {
            let cursor = self.projector().cursor();
            if cursor.run > Some(run) || self.cuts.skipped(run) {
                continue;
            }
            let Some(end) = self.recorded_end(run)? else {
                if self.cuts.cut(run).is_some() {
                    self.reach(run, false)?;
                }
                break;
            };
            if cursor.run != Some(run) {
                // An unfinished checkpoint's directory may be missing.
                if let Some(current) = cursor.run
                    && !cursor.ended
                {
                    self.finish(current)?;
                }
                self.begin(run);
            } else if cursor.ended {
                // A rewind may have ended it before its agent exited.
                if self.cuts.cut(run).is_some() {
                    self.db()?;
                    let db = self.db.as_ref().unwrap();
                    let recorded =
                        crate::transcripts::is_recorded(db, &self.session, &run.to_string())
                            .map_err(|e| e.to_string())?;
                    if !recorded {
                        self.capture(run, end)?;
                    }
                }
                continue;
            }
            self.finish_recorded(run, end)?;
        }
        Ok(())
    }

    fn recorded_end(&mut self, run: RunSeq) -> Result<Option<End>, String> {
        self.db()?;
        let db = self.db.as_ref().unwrap();
        seal::ended(db, &self.session, &run.to_string()).map_err(|e| e.to_string())
    }

    fn begin(&mut self, run: RunSeq) {
        self.dirty = true;
        self.waiting = false;
        // The harness may have changed since the projector loaded, before
        // the first run.
        let session = self.session.clone();
        let driver = self
            .db()
            .and_then(|db| crate::harness::session_driver(db, &session));
        let profile = self.profile();
        let conversations = self.conversations();
        let projector = self.projector.as_mut().expect("loaded");
        match driver {
            Ok(driver) => projector.set_driver(driver),
            Err(e) => eprintln!("chasmd: session {session}: {e}"),
        }
        projector.begin_run(run);
        self.observer = profile.and_then(|profile| {
            projector.driver().observer(
                self.engine.source(),
                &self.session,
                &profile,
                conversations,
            )
        });
        self.settle_until = None;
        self.steered = false;
        self.io = Some(RunIo::new(run));
    }

    /// Decodes the rest of the current run, which has ended, including an
    /// unterminated last line, and ends it as recorded; or ends it where a
    /// rewind cut it, which needs no recorded end.
    fn finish(&mut self, run: RunSeq) -> Result<(), String> {
        match self.recorded_end(run)? {
            Some(end) => self.finish_recorded(run, end),
            None if self.cuts.cut(run).is_some() => {
                self.decode_to_cut(run)?;
                self.end_cut(run)
            }
            None => Err(format!("run {run} has no recorded end")),
        }
    }

    /// Decodes the rest of what a rewind kept of the current run. That is
    /// all on disk, as the write it was cut at is (see [`crate::merge`]),
    /// so it is read as a final run's is, also while the agent still exits.
    fn decode_to_cut(&mut self, run: RunSeq) -> Result<(), String> {
        // Taken back to the cut, it has no mapper to decode more with, and
        // nothing to decode.
        if self.projector().is_cut() {
            return Ok(());
        }
        self.read(run, None, true)?;
        self.writes(Mode::Final)
    }

    fn finish_recorded(&mut self, run: RunSeq, end: End) -> Result<(), String> {
        if self.cuts.cut(run).is_some() {
            self.decode_to_cut(run)?;
            // Recorded before the end is committed, as below.
            self.capture(run, end)?;
            return self.end_cut(run);
        }
        let (tail, _) = self.read(run, None, true)?;
        let source = self.engine.source.clone();
        let session = self.session.clone();
        self.io_mut(run)
            .drain_idx(&source, &session, tail.is_some())?;
        // A line without its `\n` has no number: it comes after every
        // write.
        self.writes(Mode::Final)?;
        if let Some((offset, tail)) = tail {
            self.apply(offset, tail.as_record(), true)?;
        }
        // Recorded before the end is committed, so a run the cache has
        // ended as recorded always has its transcript recorded.
        self.capture(run, end)?;
        let last_ms = {
            let io = self.io_mut(run);
            // The ended run's logs aren't followed; a later attribution
            // reopens in.log.
            io.idx_log = Follower::default();
            io.in_log = Follower::default();
            io.last_ms
        };
        // When the end was recorded, which a failed or lost run's output
        // doesn't tell.
        let ended_ms = seal::ended_ms(self.db()?, &session, &run.to_string())
            .map_err(|e| e.to_string())?
            .unwrap_or(0);
        let by_chasm = seal::stopped_by_chasm(self.db()?, &session, &run.to_string())
            .map_err(|e| e.to_string())?;
        let detail =
            seal::detail(self.db()?, &session, &run.to_string()).map_err(|e| e.to_string())?;
        let harness =
            crate::harness::session_harness(self.db()?, &session).map_err(|e| e.to_string())?;
        let missing = seal::spool_broken_at(self.db()?, &session, &run.to_string())
            .map_err(|e| e.to_string())?
            .is_some();
        self.end_as(
            run,
            outcome(end, by_chasm, detail, harness),
            missing,
            last_ms.max(ended_ms),
        )
    }

    /// Ends the current run where a rewind cut it, all kept of it decoded.
    /// Its agent may still be exiting: [`Self::capture`] waits for that.
    fn end_cut(&mut self, run: RunSeq) -> Result<(), String> {
        let cut = self.cuts.cut(run).cloned().ok_or("no rewind cut the run")?;
        // By what is kept alone, so it is the same whenever it is decoded.
        let at_ms = cut.at_ms.max(self.projector().last_activity_ms());
        self.end_as(run, cut.outcome, false, at_ms)
    }

    /// Ends `run`; `missing` as for [`Projector::end_with`].
    fn end_as(
        &mut self,
        run: RunSeq,
        outcome: RunOutcome,
        missing: bool,
        at_ms: i64,
    ) -> Result<(), String> {
        if self.observer.is_some() {
            self.settle_until = Some(Instant::now() + SETTLE);
        }
        self.waiting = false;
        let projector = self.projector.as_mut().expect("loaded");
        let changes = projector.end_with(outcome, missing, at_ms);
        self.collect(&changes);
        self.dirty = true;
        self.show_moves()?;
        self.mark(MarkAt::end(run));
        Ok(())
    }

    /// Records the transcript of the current run as the agent left it, once
    /// the run's end is recorded.
    fn capture(&mut self, run: RunSeq, end: End) -> Result<(), String> {
        // A run that never started left none of its own.
        let provider = match end {
            End::SpawnFailed => None,
            _ => self.projector().live().provider_session.clone(),
        };
        let config = self.engine.settings.config();
        let (source, session) = (self.engine.source.clone(), self.session.clone());
        self.projector().driver().capture(
            self.db()?,
            &source,
            &config,
            &session,
            run,
            provider.as_deref(),
        )
    }

    /// Decodes the current run's complete lines from the cursor to `to`, or
    /// the end of its stdout, up to one that has to wait (see
    /// [`crate::merge`]). Returns the unterminated rest and its offset, if
    /// any, and whether a line waits.
    fn read(
        &mut self,
        run: RunSeq,
        to: Option<u64>,
        ended: bool,
    ) -> Result<(Option<(u64, RecordBuf)>, bool), String> {
        let from = self.projector().cursor().offset;
        let mut splitter = LineSplitter::at(from);
        let mut lines = Vec::new();
        let (source, session) = (self.engine.source.clone(), self.session.clone());
        let read = source.read_out(&session, run, from, to, &mut |_, chunk| {
            splitter.push(chunk, |offset, r| lines.push((offset, r.to_buf())));
            for (offset, record) in lines.drain(..) {
                if !self
                    .apply(offset, record.as_record(), ended)
                    .map_err(io::Error::other)?
                {
                    return Err(io::Error::other(Waits));
                }
            }
            Ok(())
        });
        let waiting = match read {
            Ok(_) => false,
            Err(e) if e.get_ref().is_some_and(|e| e.is::<Waits>()) => true,
            Err(e) => return Err(format!("cannot read run {run} from {from}: {e}")),
        };
        let tail = splitter.tail().map(|(offset, r)| (offset, r.to_buf()));
        Ok((tail, waiting))
    }

    fn io_mut(&mut self, run: RunSeq) -> &mut RunIo {
        if self.io.as_ref().is_none_or(|io| io.run != run) {
            self.io = Some(RunIo::new(run));
        }
        self.io.as_mut().unwrap()
    }

    /// Decodes the record at `offset` of the current run, after the writes
    /// before it, and the writes after it that a live run can pass. A
    /// record without its `\n`, which only an ended run has, takes the time
    /// of the run's last `out.idx` record. Returns `false` if a line of a live run
    /// has to wait (see [`crate::merge`]); a later line, the write's outcome
    /// or the run's end decodes it.
    fn apply(&mut self, offset: u64, record: Record<'_>, ended: bool) -> Result<bool, String> {
        let run = self.projector().cursor().run.expect("a run");
        let mut io = self
            .io
            .take()
            .filter(|io| io.run == run)
            .unwrap_or_else(|| RunIo::new(run));
        if let Record::Line(line) = record {
            self.usage_due |= crate::spent::may_report(line) || crate::pace::ends_turn(line);
        }
        let end = offset + record.len();
        let time = if record.terminated() {
            self.time(&mut io, end, ended)
        } else {
            Ok((io.last_ms, None))
        };
        let (at_ms, obs_seq) = match time {
            Ok(time) => time,
            Err(e) => {
                self.io = Some(io);
                return Err(e);
            }
        };
        let source = self.engine.source.clone();
        let session = self.session.clone();
        // Read after `out.idx`: a write numbered before a line seen there
        // is in `in.log` by then. Opened before the projector is borrowed.
        let read = read_in_log(&mut io, &source, &session).and_then(|()| self.db().map(drop));
        if let Err(e) = read {
            self.io = Some(io);
            return Err(e);
        }
        let mode = if ended { Mode::Final } else { Mode::Live };
        // A rewind keeps the run's evidence before its prompt's write: the
        // writes before that, then nothing. A final line without a number
        // is past the last one passed.
        if let Some(cut) = self.cuts.cut(run).map(|c| c.seq)
            && match obs_seq {
                Some(n) => n >= cut,
                None => ended,
            }
        {
            let writes = io.merge.after(cut.saturating_sub(1), Mode::Final);
            let db = self.db.as_ref().unwrap();
            let projector = self.projector.as_mut().expect("loaded");
            let changes = inputs(projector, &writes, &mut |event, via| {
                attribute(event, &mut io, &source, &session, db, via)
            });
            self.io = Some(io);
            self.collect(&changes);
            return Ok(false);
        }
        let Some(mut writes) = io.merge.before(obs_seq, mode) else {
            self.io = Some(io);
            self.waiting = true;
            return Ok(false);
        };
        self.waiting = false;
        io.passed(end);
        let after = match mode {
            // No rewind cut it: it would have ended there ([`Self::reach`]).
            Mode::Live => io.merge.after(u64::MAX, mode),
            Mode::Final => Vec::new(),
        };
        if writes.iter().any(is_prompt) {
            self.io = Some(io);
            self.feed(&std::mem::take(&mut writes));
            io = self.io.take().expect("fed from");
        }
        let running = self.turn_runs();
        let db = self.db.as_ref().unwrap();
        let projector = self.projector.as_mut().expect("loaded");
        let mut attribute = |event: &mut CanonicalEvent, via: Option<u128>| {
            attribute(event, &mut io, &source, &session, db, via)
        };
        let mut changes = inputs(projector, &writes, &mut attribute);
        changes.extend(match record {
            Record::Line(line) => projector.line(offset, line, at_ms, obs_seq, &mut attribute),
            Record::Oversized { len, .. } => {
                eprintln!(
                    "chasmd: session {session}: skipped a {len}-byte line of run {run} at {offset}"
                );
                projector.oversized(offset, len, at_ms, obs_seq)
            }
        });
        self.io = Some(io);
        self.collect(&changes);
        if running && !self.turn_runs() && std::mem::take(&mut self.steered) {
            // A prompt sent during the turn may start the next: a rewind
            // to it keeps all of this one.
            if let Some(obs_seq) = obs_seq {
                self.mark(MarkAt::before(run, obs_seq + 1));
            }
        }
        self.feed(&after);
        if mode == Mode::Live {
            self.repo_changes(&changes);
        }
        self.record_provider();
        self.uncommitted += 1;
        if self.uncommitted >= CATCH_UP_LINES {
            self.commit();
        }
        Ok(true)
    }

    /// Decodes the writes to the current run's agent after its last line
    /// that `mode` lets through (see [`Merge::after`]).
    fn writes(&mut self, mode: Mode) -> Result<(), String> {
        let Some(run) = self.projector().cursor().run else {
            return Ok(());
        };
        let source = self.engine.source.clone();
        let session = self.session.clone();
        self.db()?;
        let mut io = self
            .io
            .take()
            .filter(|io| io.run == run)
            .unwrap_or_else(|| RunIo::new(run));
        if let Err(e) = read_in_log(&mut io, &source, &session) {
            self.io = Some(io);
            return Err(e);
        }
        let limit = self
            .cuts
            .cut(run)
            .map_or(u64::MAX, |c| c.seq.saturating_sub(1));
        let writes = io.merge.after(limit, mode);
        self.io = Some(io);
        if !writes.is_empty() {
            self.feed(&writes);
            self.uncommitted += 1;
        }
        Ok(())
    }

    /// Decodes the writes `writes` to the current run's agent, with a mark
    /// before each prompt, for a rewind to it.
    fn feed(&mut self, writes: &[Write]) {
        for write in writes {
            if is_prompt(write) {
                let run = self.projector().cursor().run.expect("a run");
                self.mark(MarkAt::before(run, write.obs_seq));
                self.steered |= self.turn_runs();
            }
            let mut io = self.io.take().expect("the run's");
            let (source, session) = (self.engine.source.clone(), self.session.clone());
            let db = self.db.as_ref().unwrap();
            let projector = self.projector.as_mut().expect("loaded");
            let changes = inputs(projector, std::slice::from_ref(write), &mut |event, via| {
                attribute(event, &mut io, &source, &session, db, via)
            });
            self.io = Some(io);
            self.collect(&changes);
        }
    }

    fn turn_runs(&self) -> bool {
        matches!(self.projector().live().turn, TurnState::Running { .. })
    }

    /// The time of the line ending at `end` and its number: its `out.idx`
    /// record's. A live run's record may lag its line briefly; an ended
    /// run's never comes if it isn't there, and the time of the record
    /// before stands in. The record stays queued until
    /// [`RunIo::passed`].
    fn time(
        &mut self,
        io: &mut RunIo,
        end: u64,
        ended: bool,
    ) -> Result<(i64, Option<u64>), String> {
        let deadline = Instant::now() + IDX_LAG;
        loop {
            while let Some(&(at, ms, _)) = io.idx.front()
                && at < end
            {
                io.last_ms = ms;
                io.idx.pop_front();
            }
            match io.idx.front() {
                Some(&(at, ms, obs_seq)) if at == end => return Ok((ms, Some(obs_seq))),
                Some(_) => return Ok((io.last_ms, None)),
                None => {}
            }
            let before = io.idx_pos;
            io.refill(&self.engine.source, &self.session)?;
            if io.idx_pos == before {
                if ended || Instant::now() >= deadline {
                    return Ok((io.last_ms, None));
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Takes the changes the projector made: final items wait for the
    /// next commit, and every change is published.
    /// Has the worktree's git state and pull request read again where
    /// the agent's new notices say it changed the repository.
    fn repo_changes(&mut self, changes: &[ItemChange]) {
        let engine = self.engine.clone();
        let session = self.session.clone();
        for change in changes {
            let ItemChange::Upsert { item, .. } = change else {
                continue;
            };
            let cwd = match &item.body {
                ItemBody::Notice {
                    notice: chasm_model::Notice::Vcs { cwd, .. },
                } => cwd.clone(),
                ItemBody::Notice {
                    notice: chasm_model::Notice::Published { provider, url, .. },
                } => {
                    if provider == "github-enterprise"
                        && let Some(host) =
                            (url.strip_prefix("https://")).and_then(|rest| rest.split('/').next())
                    {
                        self.engine.settings.hosts().learn(host);
                    }
                    None
                }
                _ => continue,
            };
            let cwd = cwd.or_else(|| {
                let db = self.db().ok()?;
                crate::session_row::cwd(db, &session).ok()
            });
            if let Some(cwd) = cwd {
                engine.repo_changed(Path::new(&cwd));
            }
        }
    }

    fn collect(&mut self, changes: &[ItemChange]) {
        self.record_close_evidence(self.projector().live());
        for change in changes {
            if let ItemChange::Upsert { seq, item } = change {
                if item.status == ItemStatus::Streaming {
                    self.pending.remove(seq);
                } else {
                    if !crate::images::of(item).is_empty() {
                        crate::images::Images::new(&self.engine.paths.data_dir)
                            .keep(&self.session, item);
                    }
                    self.pending.insert(*seq, item.clone());
                }
            }
        }
        if !changes.is_empty() && self.projector.is_some() {
            // Gathering the items not committed yet costs a walk of them
            // all, a line's worth of work each line during a rebuild.
            if self.publish.follows_timeline() {
                if let Some((publish, items)) = self.split() {
                    publish.changes(changes, &items);
                }
            } else {
                self.publish.unfollowed(changes);
            }
        }
    }

    /// When to commit what a running turn did since the last commit, if
    /// there is anything and no item is streaming. Between turns it is
    /// committed as it comes.
    fn commit_due(&self) -> Option<Instant> {
        let p = self.projector.as_ref()?;
        let held = (self.dirty || self.uncommitted > 0 || !self.pending.is_empty())
            && p.at_watermark()
            && matches!(p.live().turn, TurnState::Running { .. });
        held.then_some(self.committed_at? + COMMIT_EVERY)
    }

    /// Commits the items since the last commit with a checkpoint, if no
    /// item is streaming.
    fn commit(&mut self) {
        self.commit_as(None);
    }

    /// Commits as [`Self::commit`] does, keeping where the session stands
    /// as the mark at `at`, if a rewind can take it back there.
    fn mark(&mut self, at: MarkAt) {
        let p = self.projector();
        if p.cursor().ended || p.can_be_cut() {
            self.commit_as(Some(at));
        }
    }

    fn commit_as(&mut self, mark: Option<MarkAt>) {
        self.settle();
        let Some(p) = &self.projector else { return };
        let cursor = p.cursor();
        let (Some(run), true) = (cursor.run, p.at_watermark()) else {
            return;
        };
        if mark.is_none() && !self.dirty && self.uncommitted == 0 && self.pending.is_empty() {
            return;
        }
        let mark = mark.map(|at| (at, p.next_item()));
        let checkpoint = Checkpoint {
            run,
            offset: cursor.offset,
            ended: cursor.ended,
            state: p.checkpoint(),
        };
        let rows: cache::Batch = Arc::new(std::mem::take(&mut self.pending).into_iter().collect());
        let settled = self.in_flight.is_empty();
        let answer =
            self.engine
                .writer
                .commit(&self.session, rows.clone(), checkpoint, mark, settled);
        self.in_flight.push_back(InFlight { answer, rows });
        self.uncommitted = 0;
        self.dirty = false;
        self.committed_at = Some(Instant::now());
    }

    /// Takes the answers to commits. A failed commit's rows, and those of
    /// every later one, which the writer refuses after it, go back to
    /// pending, to be committed with the next checkpoint.
    fn settle(&mut self) {
        while let Some(front) = self.in_flight.front() {
            let error = match front.answer.try_recv() {
                Ok(Ok(())) => {
                    self.in_flight.pop_front();
                    continue;
                }
                Ok(Err(e)) => e,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => "the cache writer has stopped".into(),
            };
            eprintln!(
                "chasmd: cannot write the cache of session {}: {error}",
                self.session
            );
            let mut rows = BTreeMap::new();
            for commit in self.in_flight.drain(..) {
                rows.extend(Arc::unwrap_or_clone(commit.rows));
            }
            rows.append(&mut self.pending);
            self.pending = rows;
            self.dirty = true;
            return;
        }
    }

    fn timeline(
        &mut self,
        after: Option<ItemSeq>,
        limit: usize,
    ) -> Result<Vec<(ItemSeq, Item)>, String> {
        self.catch_up()?;
        self.commit();
        self.cache()?;
        let cache = self.cache.as_ref().unwrap();
        let newer = (self.uncommitted())
            .filter(|(seq, _)| after.is_none_or(|after| *seq > after))
            .collect();
        cache::items(cache, &self.session, after, limit, PAGE_BYTES, newer)
    }

    fn last_work(&mut self, spans: &[Span]) -> Result<Vec<Option<i64>>, String> {
        self.catch_up()?;
        self.commit();
        self.cache()?;
        let cache = self.cache.as_ref().unwrap();
        let page = |after: Option<ItemSeq>, limit| {
            let newer = (self.uncommitted())
                .filter(|(seq, _)| after.is_none_or(|after| *seq > after))
                .collect();
            cache::items(cache, &self.session, after, limit, PAGE_BYTES, newer)
        };
        (spans.iter())
            .map(|&(start, until)| crate::worktree_history::last_work(page, start, until))
            .collect()
    }

    fn user_messages(&mut self) -> Result<Vec<Item>, String> {
        self.catch_up()?;
        self.commit();
        self.cache()?;
        let cache = self.cache.as_ref().unwrap();
        let found = cache::user_messages(cache, &self.session, self.uncommitted().collect())?;
        Ok(found.into_iter().map(|(_, item)| item).collect())
    }

    /// What isn't committed yet, the newest last: items final since the last
    /// commit and items that may still change.
    fn uncommitted(&self) -> impl Iterator<Item = (ItemSeq, &Item)> {
        self.in_flight
            .iter()
            .flat_map(|c| c.rows.iter().map(|(seq, item)| (*seq, item)))
            .chain(self.pending.iter().map(|(seq, item)| (*seq, item)))
            .chain(self.projector().open_items())
    }
}

/// How a run ended, from its recorded end and why chasm stopped it, if it
/// did ([`seal::stopped_by_chasm`]). A run killed by a signal the stop
/// doesn't send died of something else on the way. `detail` is what was
/// recorded of why a run failed to start ([`seal::detail`]).
pub(crate) fn outcome(
    end: End,
    by_chasm: Option<seal::ChasmStop>,
    detail: Option<String>,
    harness: Harness,
) -> RunOutcome {
    let term = chasm_core::os::Signal::Terminate.raw();
    match end {
        End::Exited { status, signal }
            if cfg!(unix)
                && by_chasm == Some(seal::ChasmStop::Requested)
                && harness == Harness::OpenCode
                // OpenCode can report SIGTERM as the shell-style exit code.
                && (signal == Some(term) || signal.is_none() && status == Some(128 + term)) =>
        {
            RunOutcome::Stopped {}
        }
        End::Exited { signal, .. }
            if signal.is_none_or(|s| s == term || s == chasm_core::os::Signal::Kill.raw())
                && by_chasm == Some(seal::ChasmStop::Restart) =>
        {
            RunOutcome::Restarted {}
        }
        End::Exited { signal, .. }
            if signal.is_none_or(|s| s == term || s == chasm_core::os::Signal::Kill.raw())
                && by_chasm == Some(seal::ChasmStop::Idle) =>
        {
            RunOutcome::IdleStopped {}
        }
        End::Exited { status, signal } => RunOutcome::Exited { status, signal },
        End::Interrupted(reason) => RunOutcome::Interrupted { reason },
        End::SpawnFailed => RunOutcome::SpawnFailed {
            message: detail
                .filter(|d| d != recovery::NEVER_STARTED)
                .unwrap_or_else(|| "the agent never started".to_owned()),
        },
    }
}

/// Whether the report of `end`, the latest end of `turn`, is still to be
/// made or was recorded with what became of it ([`crate::finish`]). One made
/// before chasmd recorded that leaves the finish as it was: unread.
pub(crate) fn finish_open(
    db: &Connection,
    session: SessionId,
    turn: &crate::report::Turn,
    end: TurnId,
) -> bool {
    let open = || {
        let recorded = crate::finish::read(db, &session.to_string())?;
        if recorded.is_some_and(|(at, _)| at == end) {
            return Ok(true);
        }
        Ok::<_, rusqlite::Error>(!crate::report::told(db, session, turn, end)?)
    };
    open().unwrap_or_else(|e| {
        eprintln!("chasmd: session {session}: cannot read its reports: {e}");
        false
    })
}

/// Fills in the chasm action that wrote a user message or answered a
/// request (see the module docs): the one behind write `via` if the event
/// was decoded from it. A user message chasm sent with attachments then
/// shows them, and the text typed rather than the pasted texts the agent
/// got with it; one that carried a rewind's catch-up, or went by file,
/// shows the text typed too.
fn attribute(
    event: &mut CanonicalEvent,
    io: &mut RunIo,
    source: &RunSource,
    session: &str,
    db: &Connection,
    via: Option<u128>,
) {
    attribute_action(event, io, source, session, db, via);
    if let CanonicalEvent::ItemCompleted { item } = event
        && let ItemBody::UserMessage {
            text,
            action: Some(action),
            attachments,
            source,
            ..
        } = &mut item.body
        && attachments.is_empty()
        && source.is_none()
    {
        match sent_prompt(db, session, *action) {
            Ok(Some(sent)) => {
                if !sent.attachments.is_empty()
                    || sent.caught_up
                    || chasm_model::by_file(&sent.text, &[]).text
                    || !crate::skill::prompt_prefix(&sent.text).is_empty()
                {
                    *text = sent.text;
                    *attachments = sent.attachments;
                }
                *source = sent.source;
            }
            Ok(None) => {}
            Err(e) => eprintln!("chasmd: cannot look up the prompt of {action}: {e}"),
        }
    }
}

/// What chasm recorded of a prompt it sent, beyond what the agent echoes.
struct SentPrompt {
    text: String,
    attachments: Vec<Attachment>,
    source: Option<PromptSource>,
    /// It carried a rewind's catch-up, or notes of stopped commands,
    /// ahead of its text.
    caught_up: bool,
}

/// The prompt as submitted, before adding context or expanding a command.
fn sent_prompt(
    db: &Connection,
    session: &str,
    action: ActionId,
) -> rusqlite::Result<Option<SentPrompt>> {
    db.query_row(
        "SELECT text, attachments, source, catch_up IS NOT NULL OR notes <> 0 FROM prompts \
         WHERE session_id = ?1 AND action_id = ?2",
        [session, &action.to_string()],
        |r| {
            Ok(SentPrompt {
                text: r.get(0)?,
                attachments: crate::attach::from_json(&r.get::<_, String>(1)?),
                source: r
                    .get::<_, Option<String>>(2)?
                    .as_deref()
                    .and_then(crate::prompts::source),
                caught_up: r.get(3)?,
            })
        },
    )
    .optional()
}

fn attribute_action(
    event: &mut CanonicalEvent,
    io: &mut RunIo,
    source: &RunSource,
    session: &str,
    db: &Connection,
    via: Option<u128>,
) {
    enum Key<'a> {
        User(&'a str),
        Answer(&'a str),
        Via(u128),
    }
    let (key, slot) = match event {
        CanonicalEvent::ItemCompleted { item } => match &mut item.body {
            ItemBody::UserMessage { action, .. } if action.is_none() => {
                match (via, item.id.as_str().strip_prefix("user:")) {
                    (Some(via), _) => (Key::Via(via), action),
                    (None, Some(uuid)) => (Key::User(uuid), action),
                    (None, None) => return,
                }
            }
            _ => return,
        },
        CanonicalEvent::RequestResolved { id, how } => match how {
            Resolution::Approved { action, .. }
            | Resolution::Denied { action, .. }
            | Resolution::Answered { action, .. } => match via {
                Some(via) => (Key::Via(via), action),
                None => (Key::Answer(&id.provider), action),
            },
            Resolution::Refused {} | Resolution::Cancelled {} | Resolution::Expired {} => return,
        },
        _ => return,
    };
    let lookup = |io: &RunIo| match key {
        Key::User(uuid) => io.users.get(uuid).copied(),
        Key::Answer(request) => io.answers.get(request).copied(),
        Key::Via(req_id) => Some(req_id),
    };
    let req_id = match lookup(io) {
        Some(req_id) => Some(req_id),
        None => {
            if let Err(e) = read_in_log(io, source, session) {
                eprintln!("chasmd: {e}");
            }
            lookup(io)
        }
    };
    let Some(req_id) = req_id else { return };
    let action = match io.actions.get(&req_id) {
        Some(action) => *action,
        None => match crate::outbox::action(db, req_id) {
            Ok(action) => *io.actions.entry(req_id).or_insert(action),
            Err(e) => {
                eprintln!("chasmd: cannot look up the action of {req_id:032x}: {e}");
                None
            }
        },
    };
    *slot = action;
}

/// Reads the run's new `in.log` records into the attribution maps and the
/// merge.
fn read_in_log(io: &mut RunIo, source: &RunSource, session: &str) -> Result<(), String> {
    let (users, answers, merge) = (&mut io.users, &mut io.answers, &mut io.merge);
    let read = source.visit_in(session, io.run, &mut io.in_log, io.in_pos, &mut |record| {
        let json = match &record {
            InRecord::Accepted { payload, .. } => {
                serde_json::from_slice::<serde_json::Value>(payload.trim_ascii_end()).ok()
            }
            _ => None,
        };
        let req_id = record.req_id();
        merge.record(record);
        let Some(json) = json else {
            return;
        };
        match json["type"].as_str() {
            Some("user") => {
                if let Some(uuid) = json["uuid"].as_str() {
                    users.entry(uuid.to_owned()).or_insert(req_id);
                }
            }
            Some("control_response") => {
                if let Some(request) = json["response"]["request_id"].as_str() {
                    answers.entry(request.to_owned()).or_insert(req_id);
                }
            }
            _ => {}
        }
    });
    let end = read.map_err(|e| format!("cannot read in.log of run {}: {e}", io.run))?;
    io.in_pos = end.valid_len;
    Ok(())
}

/// Stops reading a run's stdout at a line that waits.
#[derive(Debug)]
struct Waits;

impl std::fmt::Display for Waits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a line waits for earlier evidence")
    }
}

impl std::error::Error for Waits {}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "01M91M5TCT9HJRT52DHQ2HS1QE";

    /// An engine of a throwaway channel in `home`.
    fn engine(home: &Path) -> Arc<Engine> {
        let channel = chasm_core::channel::Channel::parse("test-engine").unwrap();
        let paths = ChannelPaths::new(channel, home, 501);
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        crate::db::open(&paths.data_dir.join(crate::db::DB_FILE)).unwrap();
        let source = Arc::new(crate::source::RunSource::new(paths.clone()));
        let out = Outlets {
            global: mpsc::channel().0,
            scheduler: mpsc::channel().0,
            titles: mpsc::channel().0,
            reports: mpsc::channel().0,
            catalog: mpsc::channel().0,
            prs: mpsc::channel().0,
            turn_ends: mpsc::channel().0,
        };
        Engine::start(paths, source, out, Arc::default(), Arc::default()).unwrap()
    }

    fn actor(engine: &Arc<Engine>) -> Actor {
        let backlog = Arc::new(Backlog {
            bytes: AtomicUsize::new(0),
            behind: AtomicBool::new(false),
        });
        Actor::new(
            engine.clone(),
            SESSION.parse().unwrap(),
            SESSION.into(),
            backlog,
        )
    }

    fn index_frame(out_offset: u64, obs_seq: u64) -> Vec<u8> {
        chasm_shim_protocol::encode_msg(&chasm_run::session_dir::IdxRecord {
            out_offset,
            obs_seq,
            wall_ms: obs_seq,
            mono_ns: obs_seq,
        })
        .unwrap()
    }

    #[test]
    fn secret_checks_consume_backlogged_evidence() {
        use chasm_run::session_dir::{OUT, OUT_IDX};
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let mut a = actor(&engine);
        let run = RunSeq(1);
        let dir = engine.source.dir(SESSION, run);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(OUT), "{}\n").unwrap();
        std::fs::write(dir.join(OUT_IDX), index_frame(3, 1)).unwrap();
        a.written(run).unwrap();
        std::fs::write(dir.join(OUT), "{}\n{}\n").unwrap();
        std::fs::write(
            dir.join(OUT_IDX),
            [index_frame(3, 1), index_frame(6, 2)].concat(),
        )
        .unwrap();
        a.backlog.behind.store(true, Ordering::Relaxed);
        a.current_secret_turn();
        assert_eq!(a.projector().cursor().offset, 6);
    }

    /// A running turn's work waits up to [`COMMIT_EVERY`] for its commit,
    /// and its end doesn't.
    #[test]
    fn a_running_turn_is_committed_now_and_then_and_its_end_at_once() {
        use chasm_run::session_dir::{OUT, OUT_IDX};
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let mut a = actor(&engine);
        let run = RunSeq(1);
        let dir = engine.source.dir(SESSION, run);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut out, mut idx, mut lines) = (String::new(), Vec::new(), 0);
        let mut say = |a: &mut Actor, line: &str| {
            out += &format!("{line}\n");
            lines += 1;
            idx.extend(index_frame(out.len() as u64, lines));
            std::fs::write(dir.join(OUT), &out).unwrap();
            std::fs::write(dir.join(OUT_IDX), &idx).unwrap();
            a.read(run, None, false).unwrap();
            assert_eq!(a.projector().cursor().offset, out.len() as u64);
        };
        let prompt = r#"{"type":"user","message":{"role":"user","content":"go"},"session_id":"p","parent_tool_use_id":null,"uuid":"00000001-0000-4000-8000-000000000001","isReplay":true}"#;
        let reply = |n: u32| {
            format!(
                r#"{{"type":"assistant","message":{{"id":"m{n}","type":"message","role":"assistant","content":[{{"type":"text","text":"{n}"}}]}},"parent_tool_use_id":null,"session_id":"p","uuid":"u{n}"}}"#
            )
        };
        a.reach(run, false).unwrap();
        say(
            &mut a,
            r#"{"type":"system","subtype":"init","session_id":"p"}"#,
        );
        say(&mut a, prompt);
        say(&mut a, &reply(1));
        assert!(matches!(
            a.projector().live().turn,
            TurnState::Running { .. }
        ));
        a.commit();
        assert_eq!(a.commit_due(), None);
        let before = Instant::now();
        say(&mut a, &reply(2));
        let due = a.commit_due().expect("work to commit");
        assert!(due <= before + COMMIT_EVERY);
        a.commit();
        say(&mut a, &reply(3));
        assert!(a.commit_due().is_some());
        say(
            &mut a,
            r#"{"type":"result","subtype":"success","is_error":false}"#,
        );
        assert!(matches!(a.projector().live().turn, TurnState::Idle {}));
        assert_eq!(a.commit_due(), None);
        assert!(a.uncommitted > 0);
    }

    #[test]
    fn warm_checkpoint_between_write_and_outcome_across_batches() {
        replay_across_write(3 * IDX_BATCH as u64);
    }

    fn replay_across_write(n: u64) {
        use chasm_run::session_dir::{IN_LOG, OUT, OUT_IDX};
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let run = RunSeq(1);
        let dir = engine.source.dir(SESSION, run);
        std::fs::create_dir_all(&dir).unwrap();
        let boundary = IDX_BATCH as u64;
        std::fs::write(dir.join(OUT), "{}\n".repeat(n as usize)).unwrap();
        let idx: Vec<_> = (1..=n)
            .flat_map(|i| index_frame(i * 3, i + u64::from(i > boundary)))
            .collect();
        std::fs::write(dir.join(OUT_IDX), idx).unwrap();
        let mut log = chasm_shim_protocol::encode_msg(&InRecord::Accepted {
            req_id: 7,
            epoch: 1,
            out_offset: boundary * 3,
            obs_seq: boundary + 1,
            wall_ms: 10,
            payload: b"{}".to_vec(),
        })
        .unwrap();
        std::fs::write(dir.join(IN_LOG), &log).unwrap();
        let mut live = actor(&engine);
        live.written(run).unwrap();
        assert_eq!(live.projector().cursor().obs_seq, boundary);
        assert!(live.waiting);
        log.extend(
            chasm_shim_protocol::encode_msg(&InRecord::Written {
                req_id: 7,
                obs_seq: n + 2,
            })
            .unwrap(),
        );
        std::fs::write(dir.join(IN_LOG), log).unwrap();
        live.read(run, Some((boundary + 1) * 3), false).unwrap();
        assert_eq!(live.projector().cursor().obs_seq, boundary + 2);
        live.commit();
        let mut restored = actor(&engine);
        restored.load().unwrap();
        assert_eq!(restored.projector().cursor(), live.projector().cursor());
        let io = restored.io.as_ref().unwrap();
        assert!(io.idx_peak <= IDX_BATCH);
        assert_eq!(io.merge.peak, 2);
        restored.written(run).unwrap();
        let io = restored.io.as_ref().unwrap();
        assert!(io.idx_peak <= IDX_BATCH);
        assert_eq!(io.merge.peak, 2);
        assert_eq!(restored.projector().cursor().obs_seq, n + 1);
        record_end(&mut restored, 1);
        restored.catch_up().unwrap();
        engine.writer.clear(SESSION).unwrap();
        let mut rebuilt = actor(&engine);
        rebuilt.catch_up().unwrap();
        assert_eq!(
            rebuilt.projector().checkpoint(),
            restored.projector().checkpoint()
        );
    }

    #[test]
    fn live_torn_index_at_batch_boundary_blocks_later_writes_until_retry_or_end() {
        use chasm_run::session_dir::{IN_LOG, OUT, OUT_IDX};
        let case = |complete: bool| {
            let home = tempfile::tempdir().unwrap();
            let engine = engine(home.path());
            let run = RunSeq(1);
            let dir = engine.source.dir(SESSION, run);
            std::fs::create_dir_all(&dir).unwrap();
            let n = IDX_BATCH as u64 + 1;
            let line =
                r#"{"type":"user","isReplay":true,"uuid":"last","message":{"content":"last"}}"#;
            let ping = "{\"type\":\"keep_alive\"}\n";
            let out = format!("{}{line}\n", ping.repeat(IDX_BATCH));
            let end = out.len() as u64;
            std::fs::write(dir.join(OUT), out).unwrap();
            let mut idx: Vec<_> = (1..n)
                .flat_map(|i| index_frame(i * ping.len() as u64, i))
                .collect();
            idx.extend(index_frame(end, n));
            std::fs::write(dir.join(OUT_IDX), &idx[..idx.len() - 1]).unwrap();
            let log: Vec<_> = [
                InRecord::Accepted {
                    req_id: 7,
                    epoch: 1,
                    out_offset: end,
                    obs_seq: n + 1,
                    wall_ms: 10,
                    payload: b"{}".to_vec(),
                },
                InRecord::Written {
                    req_id: 7,
                    obs_seq: n + 2,
                },
            ]
            .iter()
            .flat_map(|r| chasm_shim_protocol::encode_msg(r).unwrap())
            .collect();
            std::fs::write(dir.join(IN_LOG), log).unwrap();
            let mut live = actor(&engine);
            live.written(run).unwrap();
            assert!(live.waiting);
            assert_eq!(live.projector().cursor().obs_seq, n - 1);
            if complete {
                std::fs::write(dir.join(OUT_IDX), idx).unwrap();
                live.written(run).unwrap();
                assert_eq!(live.projector().cursor().obs_seq, n + 1);
            }
            record_end(&mut live, 1);
            let items = live.timeline(None, 100).unwrap();
            assert_eq!(live.projector().cursor().offset, end);
            assert_eq!(live.projector().cursor().obs_seq, n + 1);
            let times: Vec<_> = items.iter()
                .filter(|(_, i)| matches!(&i.body, ItemBody::UserMessage { text, .. } if text == "last"))
                .map(|(_, i)| i.at_ms)
                .collect();
            assert_eq!(times, [if complete { n } else { n - 1 } as i64]);
        };
        // Side by side, as each waits out [`IDX_LAG`].
        std::thread::scope(|scope| {
            for complete in [true, false] {
                scope.spawn(move || case(complete));
            }
        });
    }

    #[test]
    fn final_tail_uses_last_intact_index_time_beyond_stdout() {
        use chasm_run::session_dir::{OUT, OUT_IDX};
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let dir = engine.source.dir(SESSION, RunSeq(1));
        std::fs::create_dir_all(&dir).unwrap();
        let tail = r#"{"type":"user","isReplay":true,"uuid":"tail","message":{"content":"tail"}}"#;
        std::fs::write(dir.join(OUT), format!("{{}}\n{tail}")).unwrap();
        let n = IDX_BATCH as u64 * 3;
        let mut idx: Vec<_> = (1..=n + 1).flat_map(|i| index_frame(i * 100, i)).collect();
        idx.pop();
        std::fs::write(dir.join(OUT_IDX), idx).unwrap();
        let mut reader = actor(&engine);
        record_end(&mut reader, 1);
        let items = reader.timeline(None, 100).unwrap();
        let item = items
            .iter()
            .find(|(_, i)| matches!(&i.body,ItemBody::UserMessage{text,..} if text=="tail"))
            .unwrap();
        assert_eq!(item.1.at_ms, n as i64);
        let io = reader.io.as_ref().unwrap();
        assert!(io.idx_peak <= IDX_BATCH);
        assert_eq!(io.merge.peak, 0);
    }

    fn checkpoint() -> Checkpoint {
        Checkpoint {
            run: RunSeq(1),
            offset: 0,
            ended: false,
            state: "{}".into(),
        }
    }

    fn record_end(actor: &mut Actor, run: u32) {
        let end = End::Exited {
            status: Some(0),
            signal: None,
        };
        seal::record_end(
            actor.db().unwrap(),
            SESSION,
            &run.to_string(),
            end,
            None,
            run.into(),
        )
        .unwrap();
    }

    #[test]
    fn catch_up_stops_before_an_unended_run_even_when_the_current_directory_is_missing() {
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let mut actor = actor(&engine);
        actor.catch_up().unwrap();
        assert_eq!(actor.projector().cursor().run, None);

        actor.written(RunSeq(1)).unwrap();
        let current = actor.projector().cursor();
        assert_eq!(current.run, Some(RunSeq(1)));
        record_end(&mut actor, 1);
        for run in [2, 3] {
            std::fs::create_dir_all(engine.source.dir(SESSION, RunSeq(run))).unwrap();
        }
        record_end(&mut actor, 3);
        actor.catch_up().unwrap();
        assert_eq!(actor.projector().cursor(), current);

        record_end(&mut actor, 2);
        actor.catch_up().unwrap();
        assert_eq!(actor.projector().cursor().run, Some(RunSeq(3)));
        assert!(actor.projector().cursor().ended);
        assert!(crate::transcripts::is_recorded(actor.db().unwrap(), SESSION, "1").unwrap());
    }

    #[test]
    fn catch_up_from_a_partial_checkpoint_matches_a_rebuild_with_a_rewind() {
        use chasm_run::session_dir::{IdxRecord, OUT, OUT_IDX};

        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let mut live = actor(&engine);
        let db = live.db().unwrap();
        db.execute(
            "INSERT INTO session_rewinds (action_id, session_id, prompt_action, prompt_text, \
             cut_run, cut_seq, after_run, files, created_at) \
             VALUES ('01JEB6Q9X1Y2Z3A4B5C6D7E8H1', ?1, 'p', 'text', '1', 2, '2', '{\"Kept\":{}}', 2)",
            [SESSION],
        )
        .unwrap();
        let prompt = |text: &str| {
            serde_json::json!({
                "type": "user", "isReplay": true, "uuid": text, "message": {"content": text}
            })
            .to_string()
        };
        for run in 1..=3 {
            let dir = engine.source.dir(SESSION, RunSeq(run));
            std::fs::create_dir_all(&dir).unwrap();
            let mut out = String::new();
            let mut idx = Vec::new();
            let mut line = |text: &str, obs_seq| {
                out.push_str(&prompt(text));
                out.push('\n');
                let record = IdxRecord {
                    out_offset: out.len() as u64,
                    wall_ms: run.into(),
                    mono_ns: run.into(),
                    obs_seq,
                };
                idx.extend(chasm_shim_protocol::encode_msg(&record).unwrap());
            };
            line(&format!("line {run}"), 1);
            if run == 1 {
                for seq in 2..=2 * IDX_BATCH as u64 {
                    line("cut here", seq);
                }
            }
            out.push_str(&prompt(&format!("tail {run}")));
            std::fs::write(dir.join(OUT_IDX), idx).unwrap();
            std::fs::write(dir.join(OUT), out).unwrap();
        }
        record_end(&mut live, 1);
        // Live delivery discovers run 1 and skips run 2 despite its missing end.
        live.written(RunSeq(3)).unwrap();
        let listings = engine.source.listings.load(Ordering::Relaxed);
        live.written(RunSeq(3)).unwrap();
        assert_eq!(engine.source.listings.load(Ordering::Relaxed), listings);
        let messages = |items: &[(ItemSeq, Item)]| {
            items
                .iter()
                .filter_map(|(_, item)| match &item.body {
                    ItemBody::UserMessage { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let partial = live.timeline(None, 100).unwrap();
        assert_eq!(messages(&partial), ["line 1", "line 3"]);
        let cursor = live.projector().cursor();
        assert!(!cursor.ended && cursor.offset > 0);

        engine.writer.clear(SESSION).unwrap();
        let mut resumed = actor(&engine);
        resumed.catch_up().unwrap();
        assert_eq!(resumed.projector().cursor().run, Some(RunSeq(1)));
        resumed.written(RunSeq(3)).unwrap();
        assert_eq!(resumed.timeline(None, 100).unwrap(), partial);
        assert_eq!(resumed.projector().cursor(), cursor);
        assert_eq!(resumed.projector().live(), live.projector().live());

        let mut restored = actor(&engine);
        restored.load().unwrap();
        assert_eq!(restored.projector().cursor(), cursor);
        record_end(&mut restored, 3);
        let expected = restored.timeline(None, 100).unwrap();
        assert_eq!(messages(&expected), ["line 1", "line 3", "tail 3"]);
        assert!(restored.projector().cursor().ended);

        engine.writer.clear(SESSION).unwrap();
        let mut rebuilt = actor(&engine);
        assert_eq!(rebuilt.timeline(None, 100).unwrap(), expected);
        assert_eq!(rebuilt.projector().cursor(), restored.projector().cursor());
        assert_eq!(rebuilt.projector().live(), restored.projector().live());
        assert_eq!(
            rebuilt.projector().checkpoint(),
            restored.projector().checkpoint()
        );
    }

    /// A session's evidence as its shims write it, one step at a time.
    struct Script {
        dir: PathBuf,
        out: u64,
        seq: u64,
    }

    impl Script {
        fn run(engine: &Engine, run: u32) -> Self {
            let dir = engine.source.dir(SESSION, RunSeq(run));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                dir,
                out: 0,
                seq: 0,
            }
        }

        fn append(&self, file: &str, bytes: &[u8]) {
            use std::io::Write as _;
            let path = self.dir.join(file);
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            file.write_all(bytes).unwrap();
        }

        /// The agent prints `line`: its `obs_seq`.
        fn line(&mut self, line: serde_json::Value) -> u64 {
            use chasm_run::session_dir::{OUT, OUT_IDX};
            let line = format!("{line}\n");
            self.append(OUT, line.as_bytes());
            self.out += line.len() as u64;
            self.seq += 1;
            self.append(OUT_IDX, &index_frame(self.out, self.seq));
            self.seq
        }

        /// The prompt `text` is written to the agent: its `obs_seq`.
        fn prompt(&mut self, text: &str) -> u64 {
            use chasm_run::session_dir::IN_LOG;
            let payload = serde_json::json!({
                "type": "user", "uuid": text,
                "message": {"role": "user", "content": text},
            });
            let at = self.seq + 1;
            let records = [
                InRecord::Accepted {
                    req_id: at.into(),
                    epoch: 1,
                    out_offset: self.out,
                    obs_seq: at,
                    wall_ms: at,
                    payload: format!("{payload}\n").into_bytes(),
                },
                InRecord::Written {
                    req_id: at.into(),
                    obs_seq: at + 1,
                },
            ];
            for r in &records {
                self.append(IN_LOG, &chasm_shim_protocol::encode_msg(r).unwrap());
            }
            self.seq += 2;
            at
        }

        fn echo(&mut self, text: &str) {
            self.line(serde_json::json!({
                "type": "user", "isReplay": true, "uuid": text, "message": {"content": text}
            }));
        }

        fn init(&mut self) {
            self.line(serde_json::json!({
                "type": "system", "subtype": "init", "cwd": "/work", "session_id": "s-1",
                "tools": [], "model": "claude-haiku-5-5", "permissionMode": "default",
            }));
        }

        fn call(&mut self, id: &str) {
            self.line(serde_json::json!({
                "type": "assistant", "parent_tool_use_id": null,
                "message": {"id": format!("m-{id}"), "role": "assistant", "content": [
                    {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": "ls"}},
                ]},
            }));
        }

        fn result(&mut self, id: &str) {
            self.line(serde_json::json!({
                "type": "user", "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": id, "content": "a"},
                ]},
            }));
        }

        fn done(&mut self) -> u64 {
            self.line(serde_json::json!({
                "type": "result", "subtype": "success", "is_error": false, "result": "",
                "num_turns": 1, "session_id": "s-1",
            }))
        }
    }

    /// Two runs of a session, projected as they go on: plain turns, a
    /// prompt that joins a turn, one that starts the turn after the one it
    /// was sent in, and a tool call its turn leaves open. Returns where a
    /// rewind to each prompt cuts.
    fn two_runs(engine: &Arc<Engine>, live: &mut Actor) -> Vec<(u32, u64)> {
        two_runs_with(engine, live, &mut || {})
    }

    /// [`two_runs`], with `step` called after each step is projected.
    fn two_runs_with(
        engine: &Arc<Engine>,
        live: &mut Actor,
        step: &mut dyn FnMut(),
    ) -> Vec<(u32, u64)> {
        let mut cuts = Vec::new();
        for run in 1..=2 {
            let mut s = Script::run(engine, run);
            let mut show = |s: &mut Script| {
                live.written(RunSeq(run)).unwrap();
                live.commit();
                step();
                s.seq
            };
            let name = |n: u32| format!("p{run}-{n}");
            cuts.push((run, s.prompt(&name(1))));
            show(&mut s);
            s.init();
            s.echo(&name(1));
            s.call(&name(1));
            show(&mut s);
            s.result(&name(1));
            s.done();
            show(&mut s);

            cuts.push((run, s.prompt(&name(2))));
            s.echo(&name(2));
            s.call(&name(2));
            show(&mut s);
            cuts.push((run, s.prompt(&name(3))));
            show(&mut s);
            s.echo(&name(3));
            s.result(&name(2));
            // Sent before the turn's end, it starts the next.
            s.prompt(&name(4));
            show(&mut s);
            cuts.push((run, s.done() + 1));
            show(&mut s);
            s.echo(&name(4));
            s.call(&name(4));
            s.done();
            show(&mut s);

            cuts.push((run, s.prompt(&name(5))));
            s.echo(&name(5));
            s.done();
            show(&mut s);
            if run == 1 {
                record_end(live, run);
                live.catch_up().unwrap();
            }
        }
        cuts
    }

    /// Records rewind `n` of the session, which cuts at `at`.
    fn insert_rewind(actor: &mut Actor, n: u32, (run, seq): (u32, u64)) {
        let id = ActionId(ulid::Ulid(u128::from(n)));
        (actor.db().unwrap())
            .execute(
                "INSERT INTO session_rewinds (action_id, session_id, prompt_action, prompt_text, \
                 cut_run, cut_seq, after_run, files, created_at) \
                 VALUES (?1, ?2, 'p', 'text', ?3, ?4, '2', '{\"Kept\":{}}', 5000)",
                rusqlite::params![id.to_string(), SESSION, run.to_string(), seq as i64],
            )
            .unwrap();
    }

    fn delete_rewind(actor: &mut Actor, n: u32) {
        let id = ActionId(ulid::Ulid(u128::from(n)));
        (actor.db().unwrap())
            .execute(
                "DELETE FROM session_rewinds WHERE action_id = ?1",
                [id.to_string()],
            )
            .unwrap();
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let to = to.join(entry.file_name());
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                copy_dir(&entry.path(), &to);
            } else if kind.is_file() {
                std::fs::copy(entry.path(), to).unwrap();
            }
        }
    }

    type Shown = (Vec<(ItemSeq, Item)>, LiveState, Option<Checkpoint>);

    fn shown(actor: &mut Actor) -> Shown {
        let items = actor.timeline(None, 1000).unwrap();
        actor.commit();
        actor.engine.writer.flush();
        let kept = cache::checkpoint(actor.cache().unwrap(), SESSION).unwrap();
        (items, actor.projector().live().clone(), kept)
    }

    /// What a projection of the session in `home` made from nothing shows.
    fn from_scratch(home: &Path) -> Shown {
        let copy = tempfile::tempdir().unwrap();
        copy_dir(home, copy.path());
        let engine = engine(copy.path());
        engine.writer.clear(SESSION).unwrap();
        let mut actor = actor(&engine);
        actor.catch_up().unwrap();
        actor.written(RunSeq(2)).unwrap();
        shown(&mut actor)
    }

    /// Rewound to any prompt, in either run, and undone, in one step or
    /// several, the session shows what decoding all of it anew does.
    #[test]
    fn a_session_taken_back_shows_what_it_does_decoded_from_scratch() {
        let count = {
            let home = tempfile::tempdir().unwrap();
            let engine = engine(home.path());
            two_runs(&engine, &mut actor(&engine)).len()
        };
        for at in 0..count {
            let home = tempfile::tempdir().unwrap();
            let engine = engine(home.path());
            let mut live = actor(&engine);
            let cuts = two_runs(&engine, &mut live);
            record_end(&mut live, 2);
            live.catch_up().unwrap();
            let whole = shown(&mut live);
            assert_eq!(whole, from_scratch(home.path()));

            let (run, seq) = cuts[at];
            insert_rewind(&mut live, 1, (run, seq));
            // Straight from the mark before the prompt.
            engine.writer.flush();
            let place = MarkAt::before(RunSeq(run), seq);
            let mark = cache::mark_for(live.cache().unwrap(), SESSION, place).unwrap();
            assert_eq!(mark.map(|m| m.at), Some(place), "{:?}", cuts[at]);
            live.reproject().unwrap();
            let once = shown(&mut live);
            assert_eq!(once, from_scratch(home.path()), "to {:?}", cuts[at]);

            // Further back, by one that only a reload finds.
            if let Some(before) = at.checked_sub(1) {
                insert_rewind(&mut live, 2, cuts[before]);
                live = actor(&engine);
                assert_eq!(shown(&mut live), from_scratch(home.path()));
                delete_rewind(&mut live, 2);
                live.reproject().unwrap();
                assert_eq!(shown(&mut live), once);
            }
            delete_rewind(&mut live, 1);
            live.reproject().unwrap();
            assert_eq!(shown(&mut live), whole, "undone from {:?}", cuts[at]);
        }
    }

    /// The timeline shows the cut while the agent still exits, and drops
    /// what it prints then; its transcript is recorded once it is gone.
    #[test]
    fn a_cut_shows_before_its_agent_exits() {
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let mut live = actor(&engine);
        let cuts = two_runs(&engine, &mut live);
        let recorded = |actor: &mut Actor| {
            crate::transcripts::is_recorded(actor.db().unwrap(), SESSION, "2").unwrap()
        };
        insert_rewind(&mut live, 1, *cuts.last().unwrap());
        live.reproject().unwrap();
        let early = shown(&mut live);
        assert!(matches!(
            early.1.run,
            RunState::Ended {
                run: RunSeq(2),
                outcome: RunOutcome::Rewound { .. },
                ..
            }
        ));
        assert!(!recorded(&mut live));

        let dir = engine.source.dir(SESSION, RunSeq(2));
        let mut late = Script {
            out: std::fs::metadata(dir.join(chasm_run::session_dir::OUT))
                .unwrap()
                .len(),
            dir,
            seq: 1000,
        };
        late.call("late");
        live.written(RunSeq(2)).unwrap();
        assert_eq!(shown(&mut live), early);
        // chasmd restarts before it is gone.
        let mut live = actor(&engine);
        live.catch_up().unwrap();
        assert!(!recorded(&mut live));
        record_end(&mut live, 2);
        live.handle(Msg::Ended { run: RunSeq(2) });
        assert!(recorded(&mut live));
        assert_eq!(shown(&mut live), early);
        assert_eq!(from_scratch(home.path()), early);
    }

    /// What the actor of a chasmd started again hears of first.
    #[derive(Clone, Copy, Debug)]
    enum First {
        /// Someone asks for the timeline.
        Asked,
        /// The run going on is attached to, with its output since the
        /// checkpoint, if any.
        Attached,
        /// The run going on had a write settled.
        Written,
    }

    /// What a chasmd started again in a copy of `home` with the cache
    /// `cached` shows while run 2 goes on.
    fn started_again(home: &Path, cached: Option<&Path>, first: First) -> Shown {
        use chasm_run::session_dir::OUT;

        let copy = tempfile::tempdir().unwrap();
        copy_dir(home, copy.path());
        let data = |home: &Path| {
            let channel = chasm_core::channel::Channel::parse("test-engine").unwrap();
            ChannelPaths::new(channel, home, 501).data_dir
        };
        for suffix in ["", "-wal", "-shm"] {
            let name = format!("{}{suffix}", cache::CACHE_FILE);
            let _ = std::fs::remove_file(data(copy.path()).join(&name));
            if let Some(cached) = cached
                && cached.join(&name).exists()
            {
                std::fs::copy(cached.join(&name), data(copy.path()).join(&name)).unwrap();
            }
        }
        let engine = engine(copy.path());
        let mut actor = actor(&engine);
        let run = RunSeq(2);
        match first {
            First::Asked => {}
            First::Written => actor.written(run).unwrap(),
            First::Attached => {
                if let Some(from) = engine.resume(&(SESSION.into(), run.to_string())) {
                    let out = std::fs::read(engine.source.dir(SESSION, run).join(OUT)).unwrap();
                    let mut offset = from as usize;
                    for line in out[offset..].split_inclusive(|b| *b == b'\n') {
                        actor.line(run, offset as u64, Record::Line(line)).unwrap();
                        offset += line.len();
                    }
                }
                actor.written(run).unwrap();
            }
        }
        shown(&mut actor)
    }

    /// chasmd stops at any step of a rewind or of its undo and starts again
    /// while the agent still exits, with the cache as it was then, as it was
    /// at any time before, or lost: it shows what it would have without
    /// that, whatever it hears of first.
    #[test]
    fn a_rewind_and_its_undo_show_after_a_crash_while_the_agent_exits() {
        let count = {
            let home = tempfile::tempdir().unwrap();
            let engine = engine(home.path());
            two_runs(&engine, &mut actor(&engine)).len()
        };
        for at in 0..count {
            let home = tempfile::tempdir().unwrap();
            let engine = engine(home.path());
            let data = engine.leases.cache_path.parent().unwrap().to_owned();
            let mut live = actor(&engine);
            let caches = std::cell::RefCell::new(Vec::new());
            let keep = |what: &str| {
                engine.writer.flush();
                let dir = tempfile::tempdir().unwrap();
                for suffix in ["", "-wal", "-shm"] {
                    let name = format!("{}{suffix}", cache::CACHE_FILE);
                    if data.join(&name).exists() {
                        std::fs::copy(data.join(&name), dir.path().join(&name)).unwrap();
                    }
                }
                caches.borrow_mut().push((what.to_owned(), dir));
            };
            let mut step = 0;
            let cuts = two_runs_with(&engine, &mut live, &mut || {
                step += 1;
                keep(&format!("step {step}"));
            });
            let whole = shown(&mut live);

            insert_rewind(&mut live, 1, cuts[at]);
            // Its agent isn't gone: the run it stopped has no end yet.
            let rewound_home = tempfile::tempdir().unwrap();
            copy_dir(home.path(), rewound_home.path());
            live.reproject().unwrap();
            let rewound = shown(&mut live);
            keep("rewound");

            delete_rewind(&mut live, 1);
            let undone_home = tempfile::tempdir().unwrap();
            copy_dir(home.path(), undone_home.path());
            live.reproject().unwrap();
            assert_eq!(shown(&mut live), whole);

            let caches = caches.into_inner();
            let caches = (caches
                .iter()
                .map(|(what, dir)| (what.as_str(), Some(dir.path()))))
            .chain([("lost", None)]);
            for (n, (what, cached)) in caches.enumerate() {
                // What it hears of first takes turns over the cases.
                let firsts = [First::Asked, First::Attached, First::Written];
                let first = firsts[(at + n) % 3];
                let case = format!("{:?}, cache {what}, {first:?}", cuts[at]);
                assert_eq!(
                    started_again(rewound_home.path(), cached, first),
                    rewound,
                    "rewound to {case}"
                );
                // Going on, the run shows once it is attached to.
                if !matches!(first, First::Asked) {
                    assert_eq!(
                        started_again(undone_home.path(), cached, first),
                        whole,
                        "undone from {case}"
                    );
                }
            }
        }
    }

    /// Catching up on dropped lines with the session unloaded, as a failed
    /// reprojection leaves it, loads it first instead of panicking.
    #[test]
    fn catching_up_live_lines_unloaded_loads_the_session() {
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let mut actor = actor(&engine);
        assert!(actor.projector.is_none());
        actor.catch_up_live().unwrap();
        assert!(actor.projector.is_some());
    }

    #[test]
    fn close_evidence_sees_an_acp_reply_without_more_stdout() {
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let mut actor = actor(&engine);
        let mut projector = Projector::new(crate::harness::driver(Harness::Agy));
        projector.begin_run(RunSeq(1));
        let session = "3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915";
        let new = chasm_acp::wire::new_session(1.into(), "/work").to_line();
        projector.input(1, &new, 1, 1, &mut |_, _| {});
        let opened = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"sessionId\":\"{session}\"}}}}\n"
        );
        projector.line(0, opened.as_bytes(), 2, Some(2), &mut |_, _| {});
        let prompt = chasm_acp::wire::prompt(2.into(), session, "go", None).to_line();
        projector.input(2, &prompt, 3, 3, &mut |_, _| {});
        let request = br#"{"jsonrpc":"2.0","id":"permit","method":"session/request_permission","params":{"toolCall":{"toolCallId":"c","title":"list files"},"options":[{"optionId":"yes","kind":"allow_once","name":"Yes"}]}}"#;
        let changes = projector.line(opened.len() as u64, request, 4, Some(4), &mut |_, _| {});
        actor.projector = Some(projector);
        actor.collect(&changes);
        assert!(matches!(
            engine.close_evidence()[SESSION].activity,
            Some(ProjectCloseActivity::Waiting { .. })
        ));

        let response = chasm_acp::wire::permission_selected("permit".into(), "yes").to_line();
        let changes = actor
            .projector
            .as_mut()
            .unwrap()
            .input(3, &response, 5, 5, &mut |_, _| {});
        actor.collect(&changes);
        assert!(matches!(
            engine.close_evidence()[SESSION].activity,
            Some(ProjectCloseActivity::Working { .. })
        ));
    }

    /// A discarded session's cache rows go, and a commit its stopping actor
    /// sends after is dropped.
    #[test]
    fn discarding_a_session_clears_its_cache() {
        let home = tempfile::tempdir().unwrap();
        let engine = engine(home.path());
        let committed = |engine: &Engine| {
            let reader = cache::open_reader(&engine.leases.cache_path).unwrap();
            cache::checkpoint(&reader, SESSION).unwrap().is_some()
        };
        let commit = |engine: &Engine| {
            (engine.writer)
                .commit(SESSION, Arc::default(), checkpoint(), None, true)
                .recv()
                .unwrap()
                .unwrap();
        };
        commit(&engine);
        assert!(committed(&engine));
        engine.discarded(SESSION);
        assert!(!committed(&engine));
        commit(&engine);
        assert!(!committed(&engine));
        // Another session's commits still land.
        let other = "01M91M5TCT9HJRT52DHQ2HS1QF";
        (engine.writer)
            .commit(other, Arc::default(), checkpoint(), None, true)
            .recv()
            .unwrap()
            .unwrap();
        let reader = cache::open_reader(&engine.leases.cache_path).unwrap();
        assert!(cache::checkpoint(&reader, other).unwrap().is_some());
    }

    /// A run chasm stopped to restart reads as restarted, unless a signal
    /// the stop doesn't send ended it, or chasm never meant to restart it.
    #[cfg(unix)]
    #[test]
    fn a_restarted_run_reads_as_restarted_unless_something_else_killed_it() {
        let exited = |status, signal| End::Exited { status, signal };
        for end in [
            exited(None, Some(chasm_core::os::Signal::Terminate.raw())),
            exited(None, Some(chasm_core::os::Signal::Kill.raw())),
            exited(Some(0), None),
        ] {
            assert_eq!(
                outcome(end, Some(seal::ChasmStop::Restart), None, Harness::Claude),
                RunOutcome::Restarted {},
                "{end:?}"
            );
            assert_eq!(
                outcome(end, Some(seal::ChasmStop::Idle), None, Harness::Claude),
                RunOutcome::IdleStopped {},
                "{end:?}"
            );
        }
        assert_eq!(
            outcome(
                exited(None, Some(libc::SIGSEGV)),
                Some(seal::ChasmStop::Idle),
                None,
                Harness::Claude,
            ),
            RunOutcome::Exited {
                status: None,
                signal: Some(libc::SIGSEGV)
            }
        );
        assert_eq!(
            outcome(
                exited(None, Some(chasm_core::os::Signal::Terminate.raw())),
                None,
                None,
                Harness::Claude,
            ),
            RunOutcome::Exited {
                status: None,
                signal: Some(chasm_core::os::Signal::Terminate.raw())
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn requested_opencode_stop_preserves_other_failures() {
        let requested = Some(seal::ChasmStop::Requested);
        for (status, signal) in [(Some(2), None), (None, Some(libc::SIGSEGV))] {
            let end = End::Exited { status, signal };
            assert_eq!(
                outcome(end, requested, None, Harness::OpenCode),
                RunOutcome::Exited { status, signal }
            );
        }
        let reason = recovery::InterruptReason::ShimCrash;
        assert_eq!(
            outcome(End::Interrupted(reason), requested, None, Harness::OpenCode),
            RunOutcome::Interrupted { reason }
        );
    }
}
