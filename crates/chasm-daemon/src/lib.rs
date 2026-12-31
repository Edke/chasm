//! chasmd: the restartable controller of a channel's shims.
//!
//! chasmd holds no state that matters only in memory. Every start, whether
//! after an upgrade, a crash or `kill -9`, runs the same path:
//!
//! 1. take `chasmd.lock` ([`singleton`]); a second chasmd on the channel stops
//!    here;
//! 2. migrate `chasm.sqlite` and raise the epoch ([`db`]);
//! 3. publish `chasmd.sock` and serve the sync protocol ([`publish`]),
//!    including `chasm ctl`'s requests ([`ctl`]);
//! 4. scan every run, attach to live shims with the new epoch, fold and
//!    reconcile the outbox ([`recovery`]);
//! 5. interrupt the worktree operations a previous chasmd stopped during,
//!    stopping their hooks ([`worktree`]);
//! 6. enable the scheduler once the scan has finished with no scan or
//!    database error. A blocked run keeps only its own session from taking
//!    new work ([`live`]).
//!
//! It then starts runs ([`launch`]), follows each agent run's output
//! into the [`session::Engine`] and stops the runs the user asked to
//! ([`stop`]).

// Children start through chasm_core::spawn (see clippy.toml), except in tests.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

// Before every other module, so that all of them log through it.
#[macro_use]
mod stderr;

pub mod account;
pub mod agy_usage;
mod asks;
pub mod attach;
pub mod auto_continue;
mod automation;
pub mod cache;
pub(crate) mod carry;
mod changes;
pub(crate) mod checkpoints;
pub mod claude_jsonl;
pub mod claude_usage;
mod cleanup;
pub mod command;
mod config;
mod create;
mod curl;
mod patch_cache;
pub use chasm_protocol::ctl;
mod ci;
pub mod db;
mod devices;
mod direnv;
pub(crate) mod discard;
mod disk;
pub mod disposition;
mod failures;
pub(crate) mod finish;
pub mod fold;
pub(crate) mod folder;
pub(crate) mod fork;
#[cfg(all(unix, not(target_os = "macos")))]
mod freedesktop_trash;
mod fs_watch;
mod git_lease;
mod github_inbox;
pub(crate) mod handover;
mod harness;
mod history;
mod history_delete;
mod history_owners;
mod history_watch;
mod idle;
pub mod idle_compact;
pub mod idle_stop;
mod images;
pub(crate) mod import;
mod jobs;
mod last_pick;
pub mod launch;
pub mod layout;
mod listing;
mod live;
mod mcp;
pub(crate) mod merge;
mod merge_removal;
mod moves;
mod oneshot;
pub mod outbox;
pub mod ownership;
pub mod plugin;
mod pool;
pub mod power;
pub(crate) mod profile;
mod project_files;
mod project_icon;
pub(crate) mod project_name;
pub mod projector;
pub mod prompts;
pub mod prune;
pub mod publish;
pub(crate) mod queue_edit;
pub mod recovery;
mod remote;
mod remote_launch;
mod removal;
mod repos;
mod request_guard;
pub mod resume;
mod review;
pub(crate) mod rewind;
mod role;
pub mod schedule;
pub mod scheduler;
pub mod seal;
mod secrets;
pub mod session;
mod session_info;
mod session_row;
#[cfg(unix)]
pub mod shell_env;
#[cfg(unix)]
mod shell_integration;
pub(crate) mod side_chat;
pub(crate) mod sidebar;
mod signin;
pub mod singleton;
pub mod sink;

pub use chasm_core::skill;
mod pace;
mod packed;
mod refs_memo;
pub mod report;
mod script;
pub(crate) mod slash;
mod slim;
pub mod source;
mod spent;
pub mod spool;
mod status_bar;
pub mod stop;
pub(crate) mod stop_job;
pub mod terminal;
#[cfg(test)]
mod test_daemon;
pub mod titles;
mod transcripts;
pub(crate) mod transfer;
mod usage;
pub(crate) mod watches;
pub mod worktree;
mod worktree_history;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use chasm_core::channel::ChannelPaths;
use chasm_core::test_time;
use chasm_protocol::DaemonPhase;
use rusqlite::Connection;

use crate::ctl::{OutboxCounts, OutboxEntry, OutboxPage, Phase, RunState, RunStatus, Status};
use crate::live::{Link, Retry};
use crate::publish::Publisher;
use crate::publish::global::GlobalMsg;
use crate::session::Engine;
use crate::singleton::{DaemonLock, SocketGuard};
use crate::sink::{LineFeed, RunKey};
use crate::source::RunSource;

#[derive(Debug)]
pub enum StartError {
    /// Another chasmd holds the channel's lock.
    AlreadyRunning,
    Other(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another chasmd is running on this channel"),
            Self::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for StartError {}

/// A started chasmd. Dropping it closes its shim connections, leaving the
/// shims running, and unlinks `chasmd.sock` if it is still ours.
pub struct Daemon {
    shared: Arc<Shared>,
    // Fields drop in order: the socket goes before the locks, so whoever
    // finds the lock free also finds no stale socket of ours, and the
    // runtime directory's lock before the data directory's, so the next
    // chasmd that takes the latter also gets the former.
    socket: SocketGuard,
    /// The same lock in the runtime directory, which doesn't depend on
    /// HOME: a chasmd of the same channel and uid under another HOME would
    /// otherwise take its own data directory's lock and replace this one's
    /// sockets.
    /// Taken by [`Self::recover`], which starts the [`schedule`] thread.
    schedule_inbox: Mutex<Option<mpsc::Receiver<()>>>,
    _runtime_lock: DaemonLock,
    _lock: DaemonLock,
}

/// State shared by recovery, shim connections and the ctl server.
///
/// # Lock ordering
///
/// Whenever more than one lock is held simultaneously, acquire them in this
/// partial order:
///
/// 1. `worktree_ops.runs` -> `db` -> `worktree_ops.held` (`worktree::Hold::add`).
/// 2. `Link::write_lock` (`live::Writer`) -> `db` -> `state` (`live::dispatch`,
///    `recovery` attach/reconciliation), and `Link::write_lock` -> an
///    individual `LineFeed` (`recovery` replay). Callers that start from
///    `state` (`live::kick`, `live::signal`, `live::signal_foreground`) clone
///    the `Arc<Link>`, release `state`, and only then lock `Link::write_lock`.
/// 3. `patches` slot `read` lock -> `steps` / `db` (`changes::cached_patch`).
/// 4. `Shared::db` -> `Shared::state` -> `resuming` / `worktree_ops.held` /
///    `steps` / `engine.close_evidence` / `engine.secrets.state` / `awake` /
///    `Engine::db` (the engine's separate SQLite handle, acquired by
///    `engine.control_changed` via `Engine::exists` in `recovery`; verified in
///    `command`, `live::send_raw`, `recovery`, `scheduler`, `side_chat`,
///    `idle_stop`, `auto_continue`, `history_delete`, `secrets`,
///    `Shared::status`).
/// 5. Leaf locks — never held while acquiring another `Shared` lock, doing
///    blocking I/O, or waiting synchronously on an actor:
///    - `feeds` (map lock dropped before `engine.resume` and before locking a
///      single `LineFeed`)
///    - `resuming` (brief set membership checks; `resume::Permit` holds the
///      entry, not the mutex)
///    - `sizes`, `unlisted`, `limited`, and those within `listing`
///    - `continue_pace` (`Pace::state` mutex is a leaf lock, released before
///      DB/actor work; however, `Pace::begin` waits on `in_flight` while
///      another pass runs DB/actor I/O, so `auto_continue::pass` must never be
///      called while holding `db`, `state`, or inside an actor)
///    - `pools` (`pool::Pool` mutex released before running or cancelling jobs;
///      `Pools::is_closed` is a lock-free atomic read safe under `watches.state`)
///    - `retries` (`live::RetryTimer` mutex released before checking `state` or
///      submitting to `pools.retries`)
///
/// Synchronous actor waits (`engine.live`, `engine.resume`, `engine.timeline`,
/// `GlobalMsg::Fence`, catalog/jobs replies) must be made without holding `db`,
/// `state`, `feeds`, or `continue_pace`. Pure channel sends (`publish`,
/// `wake_stop`, `wake_schedule`) are safe under any lock.
pub struct Shared {
    router: Mutex<jobs::Service>,
    scripts: script::Running,
    pub paths: ChannelPaths,
    pub epoch: u64,
    pub store_id: String,
    pub instance: chasm_protocol::InstanceId,
    db: Mutex<Connection>,
    state: Mutex<State>,
    /// Where every agent run's lines go.
    engine: Arc<Engine>,
    /// Each agent run's position in its output.
    feeds: Mutex<HashMap<RunKey, Arc<Mutex<LineFeed>>>>,
    publisher: Publisher,
    /// Worktree operations running now.
    worktree_ops: worktree::Running,
    /// The detached actions running ([`command::act_detached`]).
    pub(crate) detached: command::Detached,
    /// The project paths being made ([`create::create`]).
    pub(crate) making: create::Making,
    /// Sessions being resumed, one resume each ([`resume::Permit`]).
    resuming: Mutex<HashSet<String>>,
    /// Sessions the scheduler is looking at on a thread of their own.
    pub(crate) scheduling: scheduler::Busy,
    /// The watch checks running now.
    pub(crate) watch_checks: watches::sched::Running,
    /// Wakes the [`stop`] worker.
    stops: Sender<stop::Wake>,
    /// Wakes the [`schedule`] deadline thread early.
    schedule_wake: Sender<()>,
    /// Indexes and searches every harness's past sessions.
    history: history::History,
    /// What agents used, in chasm and outside.
    pub(crate) usage: usage::Usage,
    /// The config file's settings in force.
    pub(crate) settings: Arc<config::Settings>,
    /// The lease the git this daemon runs on worktrees' files holds open
    /// ([`git_lease`]), taken by [`Daemon::recover`].
    /// The file steps rewinds and undos took ([`rewind::Steps`]).
    pub(crate) steps: rewind::Steps,
    /// Active turns per checkout and in-flight end-of-turn snapshots.
    pub(crate) checkpoints: Arc<checkpoints::Tracker>,
    lease: OnceLock<Option<Arc<std::fs::File>>>,
    /// The machine kept awake while agents work.
    pub(crate) awake: power::Assertion,
    /// When the idle sweep first saw runs waiting.
    pub(crate) idle_seen: idle_stop::Seen,
    /// Recently merged worktree paths, for skipping idle compaction.
    pub(crate) idle_compacts: idle_compact::Merged,
    pub(crate) purging: automation::Purging,
    pub(crate) trees: automation::tree::Trees,
    /// When the next session may be continued after a rate limit.
    pub(crate) continue_pace: auto_continue::Pace,
    /// The sessions a rate limit failed a turn of.
    pub(crate) limited: auto_continue::Waiting,
    /// Bounded worker pools for fetch and ctl scheduling domains.
    pub(crate) pools: pool::Pools,
    /// Single deadline timer thread for refused shim writes.
    pub(crate) retries: Arc<live::RetryTimer>,
    /// The patches of the scopes read lately.
    pub(crate) patches: patch_cache::PatchCache,
    /// What worktrees' histories keep between reads.
    pub(crate) histories: worktree_history::Cache,
    /// What git told of worktrees' branches lately.
    pub(crate) refs: refs_memo::Refs,
    /// Checkout sizes measured lately, by checkout.
    pub(crate) sizes: Mutex<cleanup::Sizes>,
    /// Held while files of runs that ended are deleted ([`prune`]) or
    /// replaced ([`slim`]).
    pub(crate) pruning: Mutex<()>,
    /// The disk the data is on is full ([`disk`]).
    pub(crate) disk_full: std::sync::atomic::AtomicBool,
    /// The projects' folders, found lately.
    pub(crate) project_folders: project_files::Kept,
    /// The projects whose worktrees git can't list, and why, as logged.
    pub(crate) unlisted: Mutex<failures::Failures>,
    /// Projects being asked for their worktrees.
    pub(crate) listing: listing::Listing,
    /// What apps show, and the merge-removal checker's wake-up.
    pub(crate) merge_removals: merge_removal::State,
    /// The worktrees clients wait on for their files to change.
    pub(crate) watches: Arc<fs_watch::Watches>,
    /// Whether each profile's harnesses are signed in.
    pub(crate) logins: Arc<signin::Logins>,
    /// Per-request serialization and cancellation for durable remote launches.
    pub(crate) launches: request_guard::RequestGuard<chasm_model::ActionId>,
    /// Per-transfer serialization and cancellation for durable file transfers.
    pub(crate) transfers: request_guard::RequestGuard<String>,
    /// The simulators worktrees have.
    pub(crate) devices: devices::Devices,
}

#[derive(Default)]
struct State {
    /// The startup scan has finished.
    recovered: bool,
    /// The runs the startup scan has recovered, and how many it found.
    recovering: (u64, u64),
    /// When it finished.
    recovered_at: Option<i64>,
    /// What recovery or a shim connection couldn't do, which a restart has
    /// to retry.
    errors: Vec<String>,
    /// By `(session_id, run_id)`.
    runs: BTreeMap<(String, String), RunStatus>,
    /// Pending `req_id`s written on a current connection, whose outcome the
    /// shim will acknowledge.
    awaiting: HashSet<u128>,
    /// Pending `req_id`s the shim refused as `Unavailable`, until written
    /// again.
    retry: HashMap<u128, Retry>,
    /// Per run, the write sent on its current connection that the shim
    /// hasn't answered; no other row goes out meanwhile.
    unaccepted: HashMap<RunKey, u128>,
    /// Per run, how many `Hello`s this chasmd sent and gave up on before
    /// the shim answered. A shim that was held up may still serve each of
    /// them, which fences the connection that came after.
    abandoned: HashMap<RunKey, u32>,
    /// Controller connections by `(session_id, run_id)`, closed when the
    /// daemon stops.
    conns: HashMap<RunKey, Arc<Link>>,
    /// Set when the daemon stops; nothing acts on a run after that.
    closing: bool,
    /// Set once `Shutdown` is accepted.
    stopping: bool,
    /// Agent launches between their start and their run's record or
    /// failure ([`launch::launch_run`]).
    launching: usize,
}

impl State {
    /// What holds work up: [`Self::global_blockers`], and each blocked run,
    /// which holds up only its own session.
    fn blockers(&self) -> Vec<String> {
        let mut blockers = self.global_blockers();
        for run in self.runs.values() {
            if run.state == RunState::Blocked {
                blockers.push(blocked_run(run));
            }
        }
        blockers
    }

    /// What keeps the scheduler off for every session: recovery still
    /// running, a scan or database error, or a stop.
    fn global_blockers(&self) -> Vec<String> {
        let mut blockers = Vec::new();
        if !self.recovered {
            blockers.push("recovery is running".to_owned());
        }
        if self.stopping {
            blockers.push("chasmd is stopping".to_owned());
        }
        blockers.extend(self.errors.iter().cloned());
        blockers
    }

    /// Why no action is taken now, if none is: the rejection to answer it
    /// with. Some exactly when [`Self::global_blockers`] isn't empty.
    fn rejection(&self) -> Option<chasm_protocol::Rejection> {
        use chasm_protocol::Rejection;
        if self.stopping {
            Some(Rejection::NotReady {})
        } else if !self.errors.is_empty() {
            Some(Rejection::DaemonFailed {})
        } else if !self.recovered {
            Some(Rejection::NotReady {})
        } else {
            None
        }
    }

    /// What keeps `session` from taking new work: the global blockers and
    /// its blocked runs.
    fn session_blockers(&self, session: &str) -> Vec<String> {
        let mut blockers = self.global_blockers();
        for run in self.runs.values() {
            if run.session_id == session && run.state == RunState::Blocked {
                blockers.push(blocked_run(run));
            }
        }
        blockers
    }
}

fn blocked_run(run: &RunStatus) -> String {
    format!(
        "run {} of session {} is blocked: {}",
        run.run_id, run.session_id, run.detail
    )
}

impl Daemon {
    /// Steps 1 to 3 of the startup path: the lock, the epoch and the socket.
    pub fn start(paths: ChannelPaths) -> Result<Self, StartError> {
        let other =
            |what: &str, e: &dyn std::fmt::Display| StartError::Other(format!("{what}: {e}"));
        chasm_core::daemon::ensure_data_dir(&paths.data_dir)
            .map_err(|e| other("cannot create the data directory", &e))?;
        let lock = DaemonLock::try_acquire(&paths.data_dir)
            .map_err(|e| other("cannot lock chasmd.lock", &e))?
            .ok_or(StartError::AlreadyRunning)?;
        let runtime_dir = paths
            .ensure_runtime_dir()
            .map_err(|e| other("cannot create the runtime directory", &e))?;
        let runtime_lock = DaemonLock::try_acquire(runtime_dir)
            .map_err(|e| other("cannot lock the runtime directory's chasmd.lock", &e))?
            .ok_or_else(|| {
                StartError::Other(format!(
                    "another chasmd serves channel {} from another home directory",
                    paths.channel
                ))
            })?;
        #[cfg(target_os = "linux")]
        lock.record_runtime(&runtime_lock, runtime_dir)
            .map_err(|e| other("cannot record the runtime directory", &e))?;
        remote::on_server();
        let mut conn = db::open(&paths.data_dir.join(db::DB_FILE))
            .map_err(|e| other("cannot open the database", &e))?;
        let store_id = db::store_id(&conn).map_err(|e| other("cannot read store_id", &e))?;
        let instance = chasm_protocol::InstanceId(ulid::Ulid::generate());
        let epoch = db::bump_epoch(&conn).map_err(|e| other("cannot raise the epoch", &e))?;
        // Read first: the engine and History resolve profiles from it.
        let settings = Arc::new(config::Settings::load(paths.channel.as_str()));
        // No check can be running yet: a claim still open is a previous
        // chasmd's.
        let found = |tx: &rusqlite::Connection, session: &str| {
            watches::wake::found_in(tx, &settings.config(), &paths, session)
        };
        watches::store::recover(&mut conn, now_ms(), &found)
            .map_err(|e| other("cannot recover watch checks", &e))?;
        let socket = SocketGuard::publish(&paths, &lock)
            .map_err(|e| other("cannot publish chasmd.sock", &e))?;
        let source = Arc::new(RunSource::new(paths.clone()));
        // Every actor's queue exists before the engine and `Shared`, so a
        // message sent while chasmd starts waits for its actor.
        let (publisher, inboxes) = Publisher::channels();
        let (scheduler_tx, scheduler_rx) = mpsc::channel();
        let (titles_tx, titles_rx) = mpsc::channel();
        let (reports_tx, reports_rx) = mpsc::channel();
        let (turn_ends_tx, turn_ends_rx) = mpsc::channel();
        let (stops, stops_rx) = mpsc::channel();
        let (schedule_wake, schedule_rx) = mpsc::channel();
        let checkpoints = Arc::new(checkpoints::Tracker::default());
        let outlets = session::Outlets {
            global: publisher.global.clone(),
            scheduler: scheduler_tx,
            titles: titles_tx,
            reports: reports_tx,
            catalog: publisher.catalog.clone(),
            prs: publisher.prs.clone(),
            turn_ends: turn_ends_tx,
        };
        let engine = Engine::start(
            paths.clone(),
            source,
            outlets,
            settings.clone(),
            checkpoints.clone(),
        )
        .map_err(|e| other("cannot start the session engine", &e))?;
        let history = history::History::start(&paths, settings.clone());
        let devices = devices::Devices::new(&paths, epoch).map_err(StartError::Other)?;
        let shared = Arc::new(Shared {
            router: Mutex::default(),
            scripts: Default::default(),
            paths,
            epoch,
            store_id,
            instance,
            db: Mutex::new(conn),
            state: Mutex::new(State::default()),
            engine,
            feeds: Mutex::default(),
            publisher,
            worktree_ops: worktree::Running::default(),
            detached: Default::default(),
            making: Default::default(),
            resuming: Mutex::default(),
            stops,
            schedule_wake,
            history,
            usage: usage::Usage::new(),
            settings,
            steps: Default::default(),
            checkpoints,
            lease: OnceLock::new(),
            awake: power::Assertion::default(),
            idle_seen: idle_stop::Seen::default(),
            idle_compacts: idle_compact::Merged::default(),
            purging: automation::Purging::default(),
            trees: automation::tree::Trees::default(),
            scheduling: scheduler::Busy::default(),
            watch_checks: Default::default(),
            continue_pace: auto_continue::Pace::default(),
            limited: auto_continue::Waiting::default(),
            pools: pool::Pools::default(),
            retries: Arc::default(),
            patches: Default::default(),
            histories: Default::default(),
            refs: Default::default(),
            sizes: Mutex::default(),
            pruning: Mutex::default(),
            disk_full: Default::default(),
            project_folders: Default::default(),
            unlisted: Mutex::default(),
            listing: Default::default(),
            merge_removals: merge_removal::State::default(),
            watches: Arc::default(),
            logins: Arc::default(),
            launches: Default::default(),
            transfers: Default::default(),
            devices,
        });
        shared.engine.secrets.start(Arc::downgrade(&shared));
        inboxes
            .start(&shared)
            .map_err(|e| other("cannot start the publisher", &e))?;
        shared
            .retries
            .start(Arc::downgrade(&shared))
            .map_err(|e| other("cannot start the retry timer", &e))?;
        config::watch(Arc::downgrade(&shared));
        scheduler::spawn(Arc::downgrade(&shared), scheduler_rx);
        stop::spawn(Arc::downgrade(&shared), stops_rx);
        titles::spawn(Arc::downgrade(&shared), titles_rx);
        report::spawn(Arc::downgrade(&shared), reports_rx);
        checkpoints::spawn(Arc::downgrade(&shared), turn_ends_rx);
        Ok(Self {
            shared,
            schedule_inbox: Mutex::new(Some(schedule_rx)),
            socket,
            _runtime_lock: runtime_lock,
            _lock: lock,
        })
    }

    pub fn epoch(&self) -> u64 {
        self.shared.epoch
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Steps 4 to 6: recovers every run and worktree operation. Returns what
    /// keeps the scheduler off for every session: a scan or database error.
    /// A run left blocked, which a background attach may still clear, holds
    /// up only its own session ([`Self::status`] lists it).
    pub fn recover(&self) -> Vec<String> {
        // Before any git recovery runs on a worktree.
        self.shared.take_lease();
        let mut errors = recovery::recover_all(&self.shared);
        errors.extend(worktree::reconcile(&self.shared));
        let _ = chasm_worktree::HALFWAY.set(kill_point);
        worktree::git::recover(&self.shared);
        errors.extend(remote_launch::reconcile(&self.shared));
        errors.extend(transfer::reconcile(&self.shared));
        // After worktree removals settle: theirs is recorded in snapshots.
        merge_removal::reconcile(&self.shared);
        // After reconciling: an interrupted removal's worktree is in the
        // trash only once its snapshot is taken.
        worktree::sweep_trash(&self.shared);
        if errors.is_empty() {
            match discard::sweep_on_start(&self.shared) {
                Ok(0) => {}
                Ok(n) => eprintln!("chasmd: discarded {n} untouched blank sessions"),
                Err(e) => eprintln!("chasmd: cannot discard untouched blank sessions: {e}"),
            }
        }
        match side_chat::unfence_stranded(&self.shared) {
            Ok(0) => {}
            Ok(n) => eprintln!("chasmd: brought back {n} side chats a delete left half done"),
            Err(e) => eprintln!("chasmd: cannot bring back half-deleted side chats: {e}"),
        }
        let steps = rewind::left(&self.shared);
        // For a test to have the runs' output read while the scheduler is
        // still off.
        delay_env("CHASM_TEST_RECOVERED_DELAY_MS");
        let mut st = self.shared.state();
        st.errors.extend(errors);
        st.recovered = true;
        st.recovered_at = Some(now_ms());
        let blockers = st.global_blockers();
        drop(st);
        self.shared.publish(GlobalMsg::Phase);
        // Once the runs are recovered: a rewind's step waits for its run
        // to have ended, and checks the other sessions there.
        rewind::recover(&self.shared, steps);
        report::reconcile_obligations(&self.shared);
        automation::tree::recover(&self.shared);
        self.shared.engine.poke_all();
        self.shared.wake_stop(stop::Wake::All);
        let config = self.shared.settings.config();
        let plugins = self.shared.engine().plugins();
        plugins.set_devices(devices::turned_on(&config.devices));
        self.shared
            .devices
            .start(&config.devices, Arc::downgrade(&self.shared));
        prune::spawn(Arc::downgrade(&self.shared));
        slim::spawn(Arc::downgrade(&self.shared));
        disk::spawn(Arc::downgrade(&self.shared));
        idle_stop::spawn(Arc::downgrade(&self.shared));
        auto_continue::spawn(Arc::downgrade(&self.shared));
        merge_removal::spawn(Arc::downgrade(&self.shared));
        worktree::resume_merged(&self.shared);
        // Wakes sent before this wait in the queue; the thread's first pass
        // runs at once anyway.
        if let Some(inbox) = self
            .schedule_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            schedule::spawn(Arc::downgrade(&self.shared), inbox);
        }
        // Last: indexing reads gigabytes, behind everything recovery woke.
        let shared = Arc::downgrade(&self.shared);
        let weak = shared.clone();
        let hidden = move || {
            let shared = shared.upgrade()?;
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
            let config = shared.settings.config();
            Some(
                config
                    .history
                    .hidden_sources(|v| std::env::var_os(v), &home),
            )
        };
        // What runs reported since the last sync is recorded first.
        let mut reports_cache = claude_jsonl::ReportsCache::default();
        let owners = move || {
            let shared = weak.upgrade()?;
            let source = shared.engine().source().clone();
            if let Err(e) = claude_jsonl::record_reports_cached(
                &shared.db,
                source.as_ref(),
                &shared.settings,
                &mut reports_cache,
            ) {
                eprintln!("chasmd: {e}");
            }
            let config = shared.settings.config();
            let db = shared.db();
            let claude = claude_jsonl::history_roots(&db, &config);
            Some(history_owners::Owners::of(&db, &config, claude))
        };
        self.shared.history.index(hidden, owners);
        self.shared.usage.start(&self.shared);
        blockers
    }

    pub fn status(&self) -> Status {
        self.shared.status()
    }

    /// See [`Shared::outbox`].
    pub fn outbox(&self, after: i64, limit: u32) -> rusqlite::Result<OutboxPage> {
        self.shared.outbox(after, limit)
    }

    /// Serves `chasmd.sock` in the background. A client stopping chasmd
    /// sends on `shutdown`.
    pub fn serve(&self, shutdown: Sender<()>) -> io::Result<()> {
        let listener = self.socket.listener.try_clone()?;
        publish::serve(&self.shared, listener, shutdown)
    }

    /// Ends the runs and sends on `shutdown` once no app has been
    /// connected and no real agent has run for `after` ([`idle`]).
    pub fn exit_when_idle(&self, after: std::time::Duration, shutdown: Sender<()>) {
        idle::watch(self.shared.clone(), after, shutdown);
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Ends beside the rest, and is waited for last.
        let items_ended = self.shared.status_bar().stop();
        self.shared.stop_jobs();
        watches::sched::stop(&*self.shared);
        self.shared.pools.shutdown();
        self.shared.scripts.shutdown();
        self.shared.devices.leave();
        self.shared.engine.secrets.shutdown();
        let links: Vec<Arc<Link>> = {
            let mut st = self.shared.state();
            st.closing = true;
            st.conns.values().cloned().collect()
        };
        for link in links {
            link.shutdown();
        }
        self.shared.retries.shutdown();
        items_ended.wait();
    }
}

impl Shared {
    /// Waits for the git a previous chasmd left, then takes the lease the
    /// git this one runs holds open. Once; later calls do nothing.
    pub(crate) fn take_lease(&self) {
        self.lease
            .get_or_init(|| git_lease::take(&self.paths.data_dir));
    }

    /// `tools`, whose git that writes worktrees' files holds the lease.
    pub(crate) fn leased(&self, mut tools: chasm_catalog::Tools) -> chasm_catalog::Tools {
        tools.worktree = self.settings.config().worktree.defaults.clone();
        tools.lease = self.lease.get().cloned().flatten();
        tools
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap()
    }

    /// Records an error that keeps the scheduler off until a restart.
    fn error(&self, e: String) {
        eprintln!("chasmd: {e}");
        self.state().errors.push(e);
        self.publish(GlobalMsg::Phase);
    }

    /// The feed of run `key`'s output, starting where the engine resumes.
    fn feed(&self, key: &RunKey) -> Arc<Mutex<LineFeed>> {
        if let Some(feed) = self.feeds.lock().unwrap().get(key) {
            return feed.clone();
        }
        // Asked without the map locked: the engine may take its time.
        let feed = self
            .engine
            .resume(key)
            .map_or_else(LineFeed::off, LineFeed::at);
        self.feeds
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(feed)))
            .clone()
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Sends `msg` to the global actor.
    pub fn publish(&self, msg: GlobalMsg) {
        let _ = self.publisher.global.send(msg);
    }

    /// Has the catalog thread load a project's rows.
    fn load(&self, load: publish::catalog::Load) {
        let _ = self.publisher.catalog.send(load);
    }

    fn stop_jobs(&self) {
        self.jobs(jobs::JobsMsg::Shutdown);
        *self.router.lock().unwrap() = jobs::Service::Disabled;
    }

    /// Tells the [`jobs`] thread `msg`.
    pub(crate) fn jobs(&self, msg: jobs::JobsMsg) {
        let _ = self.publisher.jobs.send(msg);
    }

    /// The pull request of `worktree`'s branch is looked up now, and the
    /// answer told to the [`review`] thread.
    pub(crate) fn look_for_pull(&self, worktree: chasm_protocol::WorktreeRef) {
        let _ = (self.publisher.prs).send(publish::pr::PrMsg::Look { worktree });
    }

    /// Has the pull requests of `worktrees` looked for often, as their
    /// comments are on screen, and no others.
    pub(crate) fn watch_pulls(
        &self,
        worktrees: std::collections::HashSet<chasm_protocol::WorktreeRef>,
    ) {
        let _ = (self.publisher.prs).send(publish::pr::PrMsg::Watched(worktrees));
    }

    /// The [`review`] thread.
    pub(crate) fn reviews(&self) -> &review::Reviews {
        &self.publisher.reviews
    }

    /// The [`status_bar`] thread.
    pub(crate) fn status_bar(&self) -> &status_bar::StatusBar {
        &self.publisher.status_bar
    }

    /// `project` moved to another profile: its row says so, and its pull
    /// requests are read again with that profile's accounts.
    pub(crate) fn project_moved(&self, project: chasm_protocol::ProjectId) {
        self.publish(GlobalMsg::Profiles);
        let _ = self.publisher.prs.send(publish::pr::PrMsg::Moved {
            project: project.clone(),
        });
        self.inbox(publish::inbox::InboxMsg::Changed {
            project,
            forget: true,
        });
    }

    /// The profiles changed: the rows of profiles config.yaml no longer
    /// sets are hidden and those of ones it sets again shown, and pull
    /// requests that couldn't be read are read again now.
    pub(crate) fn profiles_changed(&self) {
        self.publish(GlobalMsg::Profiles);
        self.publish(GlobalMsg::Workspace);
        let _ = self.publisher.prs.send(publish::pr::PrMsg::Reconfigured);
        self.inbox(publish::inbox::InboxMsg::Reconfigured);
    }

    /// An app window became active: stale pull requests are read again.
    pub fn focused(&self) {
        let _ = self.publisher.prs.send(publish::pr::PrMsg::Focused);
        self.inbox(publish::inbox::InboxMsg::Focused);
        self.upstreams(publish::upstream::UpstreamMsg::Focused);
        self.reviews().tell(review::Msg::Focused);
    }

    /// Tells the inbox thread `msg`.
    pub(crate) fn inbox(&self, msg: publish::inbox::InboxMsg) {
        let _ = self.publisher.inbox.send(msg);
    }

    /// Tells the thread that checks main checkouts for new commits `msg`.
    pub(crate) fn upstreams(&self, msg: publish::upstream::UpstreamMsg) {
        let _ = self.publisher.upstreams.send(msg);
    }

    /// Whether any session is being resumed.
    pub(crate) fn any_resuming(&self) -> bool {
        !self
            .resuming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Whether a resume of `session` is under way.
    pub(crate) fn resuming(&self, session: &str) -> bool {
        self.resuming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(session)
    }

    /// Has the [`stop`] worker look at the stops `wake` names.
    pub fn wake_stop(&self, wake: stop::Wake) {
        let _ = self.stops.send(wake);
    }

    /// Has the wake-up deadline thread look again now.
    pub fn wake_schedule(&self) {
        let _ = self.schedule_wake.send(());
    }

    /// Has the scheduler look at `session`'s prompts.
    pub fn poke(&self, session: &str) {
        self.engine.poke(session);
    }

    /// Marks chasmd as stopping; returns `true` on the first transition.
    pub(crate) fn begin_stop(&self) -> bool {
        let mut st = self.state();
        if st.stopping {
            false
        } else {
            st.stopping = true;
            true
        }
    }

    /// Finishes the stop side effects after [`Self::begin_stop`].
    pub(crate) fn finish_stop(&self) {
        // The daemon's drop waits for them.
        self.status_bar().stop();
        self.stop_jobs();
        watches::sched::stop(self);
        self.engine.secrets.shutdown();
        self.publish(GlobalMsg::Phase);
    }

    /// Stops taking work, for a `Shutdown` or an upgrade.
    pub fn stop(&self) {
        self.begin_stop();
        self.finish_stop();
    }

    /// When the startup scan finished, if it has: what it found was there
    /// before this chasmd.
    pub fn recovered_at(&self) -> Option<i64> {
        self.state().recovered_at
    }

    /// The phase clients see.
    pub fn daemon_phase(&self) -> DaemonPhase {
        Self::phase_of(&self.state())
    }

    fn phase_of(st: &State) -> DaemonPhase {
        if st.stopping {
            DaemonPhase::ShuttingDown {}
        } else if st.global_blockers().is_empty() {
            DaemonPhase::Ready {}
        } else if !st.errors.is_empty() {
            DaemonPhase::Failed {
                errors: st.errors.clone(),
            }
        } else {
            let (done, total) = st.recovering;
            DaemonPhase::Recovering { done, total }
        }
    }

    /// Read-only host and daemon identity metadata.
    ///
    /// Reflects in-memory daemon lifecycle state (same phase calculation as
    /// [`Self::daemon_phase`]) without touching SQLite on the caller's thread.
    pub fn host_info(&self) -> chasm_protocol::HostInfo {
        let phase = Self::phase_of(&self.state());
        let scheduler_enabled = matches!(phase, DaemonPhase::Ready {});
        chasm_protocol::HostInfo {
            store_id: self.store_id.clone(),
            channel: self.paths.channel.to_string(),
            instance: self.instance,
            protocol: chasm_protocol::PROTOCOL,
            build_id: chasm_build::BUILD_ID.to_owned(),
            build_seq: chasm_build::BUILD_SEQ,
            hostname: remote::hostname(),
            platform: Some(remote::platform()),
            home: chasm_core::os::home_dir().and_then(|h| h.into_os_string().into_string().ok()),
            phase,
            scheduler_enabled,
            remote_launch: true,
            remote_browse: true,
            remote_transfer: true,
        }
    }

    /// Runs `f` on the database. For tests and tools that seed or inspect
    /// it while the daemon runs.
    pub fn with_db<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        f(&self.db())
    }

    pub fn status(&self) -> Status {
        let counts = outbox::counts(&self.db());
        let st = self.state();
        let mut blockers = st.blockers();
        if let Err(e) = &counts {
            blockers.push(format!("cannot count the outbox: {e}"));
        }
        let phase = if st.stopping {
            Phase::ShuttingDown
        } else if !st.errors.is_empty() || counts.is_err() {
            Phase::Failed
        } else if !st.recovered {
            Phase::Recovering
        } else {
            Phase::Ready
        };
        let mut blocked_sessions: Vec<String> = st
            .runs
            .values()
            .filter(|r| r.state == RunState::Blocked)
            .map(|r| r.session_id.clone())
            .collect();
        blocked_sessions.dedup();
        Status {
            pid: std::process::id(),
            channel: self.paths.channel.to_string(),
            epoch: self.epoch,
            store_id: self.store_id.clone(),
            instance: Some(self.instance),
            protocol: chasm_protocol::PROTOCOL,
            build_seq: chasm_build::BUILD_SEQ,
            phase,
            scheduler_enabled: st.global_blockers().is_empty() && counts.is_ok(),
            build_id: Some(chasm_build::BUILD_ID.to_owned()),
            blockers,
            blocked_sessions,
            stopping: st.stopping,
            keeping_awake: self.awake.held(),
            path: std::env::var("PATH")
                .ok()
                .map(|path| launch::with_cli_dir(Some(&path)).unwrap_or(path)),
            runs: st.runs.values().cloned().collect(),
            outbox: counts.unwrap_or_default().into_iter().fold(
                OutboxCounts::default(),
                |mut c, (status, n)| {
                    *match status {
                        outbox::Status::Pending => &mut c.pending,
                        outbox::Status::Written => &mut c.written,
                        outbox::Status::Uncertain => &mut c.uncertain,
                        outbox::Status::Failed => &mut c.failed,
                        outbox::Status::Unsent => &mut c.unsent,
                    } = n;
                    if status == outbox::Status::Pending {
                        c.awaiting_ack = st.awaiting.len() as u64;
                    }
                    c
                },
            ),
        }
    }

    /// Outbox rows enqueued after the position `after`, a page of at most
    /// `limit`, capped at [`ctl::OUTBOX_PAGE`].
    pub fn outbox(&self, after: i64, limit: u32) -> rusqlite::Result<OutboxPage> {
        let limit = limit.clamp(1, ctl::OUTBOX_PAGE) as usize;
        let mut rows = outbox::summaries_after(&self.db(), after, limit + 1)?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = more.then(|| rows.last().map(|(seq, _)| *seq)).flatten();
        let st = self.state();
        let entries = rows
            .into_iter()
            .map(|(_, row)| OutboxEntry {
                awaiting_ack: row.status == outbox::Status::Pending
                    && st.awaiting.contains(&row.req_id),
                intent_id: row.intent_id,
                session_id: row.session_id,
                run_id: row.run_id,
                status: row.status,
            })
            .collect();
        Ok(OutboxPage { entries, next })
    }
}

/// Waits the milliseconds environment variable `name` says, for a test to
/// act meanwhile. Debug builds only.
fn delay_env(name: &str) {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var(name).ok().and_then(|ms| ms.parse().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Ends chasmd at once, as `kill -9` would, at the point `name` when
/// `CHASM_TEST_KILL_AT` names it: a test's stand-in for a crash there.
/// Debug builds only.
#[cfg(windows)]
fn kill_point(name: &str) {
    if cfg!(debug_assertions) && std::env::var_os("CHASM_TEST_KILL_AT").is_some_and(|v| v == name) {
        std::process::exit(1)
    }
}
#[cfg(unix)]
fn kill_point(name: &str) {
    if cfg!(debug_assertions) && std::env::var_os("CHASM_TEST_KILL_AT").is_some_and(|v| v == name) {
        eprintln!("chasmd: killed at {name}");
        // SAFETY: a signal to this process.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        // The signal may land after kill returns: nothing more of this
        // thread runs meanwhile.
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

/// The user a test's channel paths are for.
#[cfg(test)]
pub(crate) fn test_uid() -> u32 {
    #[cfg(unix)]
    // SAFETY: no preconditions.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    uid
}

pub(crate) use chasm_core::clock::now_ms;
