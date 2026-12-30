//! Pull requests of worktree branches, read from GitHub with `gh` on a
//! thread of its own and published on their worktree rows.
//!
//! The catalog hands over each project's worktrees as it lists them. A
//! branch that pushes to GitHub (see [`chasm_catalog::github`]) is looked up
//! at once, unless the stored answer of an earlier chasmd is fresh: stored
//! answers are published first, before `gh` runs. Lookups due together are
//! read with one `gh` run per project.
//!
//! A lookup is read again after an interval set by what it found: soon
//! while checks are pending, more slowly for an open pull request, and
//! slowly for none, a merged or a closed one. Each answer that changes
//! nothing doubles the interval, up to a cap. One whose comments somebody has
//! on screen is read at the first interval meanwhile. Every [`PROBE`] the
//! repository's refs are read locally; a remote-tracking ref that moved, as
//! a push moves it, makes its lookup due. So does an app window becoming
//! active, for lookups not tried for a while that aren't backing off.
//!
//! A failed read, of refs or from `gh`, keeps the last answer and is retried
//! with backoff. With no
//! `gh`, no lookup runs for a while and worktrees show no pull request,
//! which is not an error, until `gh` answers again. With `gh` not signed in
//! to a profile's account on a host, the same holds for that profile's
//! lookups on that host only.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use chasm_catalog::Tools;
use chasm_catalog::github::{self, GhError, Lookup, Refs};
use chasm_protocol::{
    CheckCounts, Checks, PrCheck, PrReviewer, PrState, ProjectId, PullRequest, Review, WorktreeRef,
};
use rusqlite::{Connection, OptionalExtension, params};

use super::global::GlobalMsg;
use super::inbox::InboxMsg;

/// Overrides the `gh` chasmd runs; by default it is the first on `PATH`.
pub const GH_BIN_ENV: &str = "CHASM_GH_BIN";

/// The `gh` chasmd runs.
pub(crate) fn gh_bin() -> PathBuf {
    std::env::var_os(GH_BIN_ENV).map_or_else(|| "gh".into(), PathBuf::from)
}
/// How often a project's refs are read to notice pushes.
const PROBE: Duration = Duration::from_secs(20);
pub(crate) const REFS_TIMEOUT: Duration = Duration::from_secs(5);
/// The wait before reading again refs that failed to read, doubling with
/// each failure up to [`REFS_RETRY_MAX`].
const REFS_RETRY: Duration = Duration::from_secs(5);
const REFS_RETRY_MAX: Duration = Duration::from_secs(300);
pub(crate) const GH_TIMEOUT: Duration = Duration::from_secs(20);
/// Lookups per `gh` run.
pub(crate) const BATCH: usize = 20;
/// A lookup due this soon joins a run for its project.
const PIGGYBACK: Duration = Duration::from_secs(60);
/// A push takes GitHub a moment to show on the pull request.
pub(crate) const PUSH_DELAY: Duration = Duration::from_secs(5);
/// A window becoming active makes due the lookups not tried for this long.
const FOCUS_STALE: Duration = Duration::from_secs(60);
/// A window becoming active reads refs not read for this long.
const FOCUS_PROBE: Duration = Duration::from_secs(5);

/// `d` in the schedule's time: as given, unless `CHASM_TEST_PR_UNIT_MS`
/// sets how many milliseconds stand for its second, so that tests wait out
/// the push delay, the focus probe, the intervals and the retries sooner.
/// Refs are still read every [`PROBE`], so a test can tell a focus from a
/// probe; `CHASM_TEST_PR_PROBE_MS` shortens that on its own.
pub(crate) fn scaled(d: Duration) -> Duration {
    static UNIT_MS: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    let unit = UNIT_MS.get_or_init(|| {
        std::env::var("CHASM_TEST_PR_UNIT_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
            .filter(|&ms| ms > 0)
    });
    unit.map_or(d, |ms| d * ms / 1000)
}

/// How long no lookup runs once `gh` is missing or not signed in.
const PAUSE: Duration = Duration::from_secs(10 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(60);
pub(crate) fn retry(n: u32) -> Duration {
    scaled(FIRST_RETRY)
        .saturating_mul(1 << n.saturating_sub(1).min(10))
        .min(scaled(MAX_RETRY))
}
const MAX_RETRY: Duration = Duration::from_secs(30 * 60);
/// The longest interval of a pushed branch that a run of an automation left
/// to merge: its next run, and the removal of its worktree, wait for that.
const RUN_WAITS: Duration = Duration::from_secs(45);
/// Stored answers older than this are dropped when chasmd starts.
const FORGET_MS: i64 = 30 * 24 * 3600 * 1000;

/// The first interval and the cap of a lookup that found `pr`.
fn intervals(pr: Option<&PullRequest>) -> (Duration, Duration) {
    let min = |m: u64| Duration::from_secs(m * 60);
    let (first, cap) = match pr {
        Some(pr) if matches!(pr.state, PrState::Open | PrState::Draft) => {
            if pr.checks == Some(Checks::Pending) {
                (Duration::from_secs(30), Duration::from_secs(30))
            } else {
                (min(2), min(15))
            }
        }
        _ => (min(10), min(60)),
    };
    (scaled(first), scaled(cap))
}

/// When each lookup is read next, and its last answer.
pub struct Schedule<K> {
    entries: HashMap<K, Entry>,
    paused_until: Option<Instant>,
}

struct Entry {
    due: Instant,
    interval: Duration,
    /// The last answer: `Some(None)` for no pull request.
    known: Option<Option<PullRequest>>,
    failures: u32,
    tried: Option<Instant>,
    /// Not read before this, even with other lookups: a push takes GitHub
    /// a moment to show.
    hold: Option<Instant>,
    /// Not read before this, nor brought forward: `gh` isn't signed in to
    /// the lookup's account.
    paused: Option<Instant>,
    /// Why the last read failed; `None` once one didn't.
    error: Option<GhError>,
    /// Somebody has the comments of its pull request on screen.
    watched: bool,
}

impl Entry {
    /// When it is read next: sooner than `due` while it is watched.
    fn next(&self) -> Instant {
        match (&self.known, self.tried) {
            (Some(Some(pr)), Some(tried))
                if self.watched
                    && self.failures == 0
                    && matches!(pr.state, PrState::Open | PrState::Draft) =>
            {
                self.due.min(tried + intervals(Some(pr)).0)
            }
            _ => self.due,
        }
    }
}

impl<K: Clone + Eq + Hash> Default for Schedule<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            paused_until: None,
        }
    }
}

impl<K: Clone + Eq + Hash> Schedule<K> {
    /// Starts scheduling `key`, due now unless `stored` gives an answer and
    /// its age fresher than its interval. Does nothing to a known key.
    pub fn track(
        &mut self,
        key: K,
        now: Instant,
        stored: impl FnOnce() -> Option<(Option<PullRequest>, Duration)>,
    ) {
        self.entries.entry(key).or_insert_with(|| match stored() {
            Some((pr, age)) => {
                let interval = intervals(pr.as_ref()).0;
                Entry {
                    due: now + interval.saturating_sub(age),
                    interval,
                    known: Some(pr),
                    failures: 0,
                    tried: now.checked_sub(age),
                    hold: None,
                    paused: None,
                    error: None,
                    watched: false,
                }
            }
            None => Entry {
                due: now,
                interval: intervals(None).0,
                known: None,
                failures: 0,
                tried: None,
                hold: None,
                paused: None,
                error: None,
                watched: false,
            },
        });
    }

    /// The keys `which` accepts, and no others, have their pull request's
    /// comments on screen. Their intervals go on growing beneath that.
    pub fn watch(&mut self, mut which: impl FnMut(&K) -> bool) {
        for (key, e) in &mut self.entries {
            e.watched = which(key);
        }
    }

    /// Stops scheduling the keys `keep` rejects.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.entries.retain(|k, _| keep(k));
    }

    /// The last answer for `key`.
    pub fn known(&self, key: &K) -> Option<&Option<PullRequest>> {
        self.entries.get(key)?.known.as_ref()
    }

    /// Why the last read of `key` failed.
    pub fn error(&self, key: &K) -> Option<&GhError> {
        self.entries.get(key)?.error.as_ref()
    }

    /// The last read of the keys `which` accepts failed with `error`;
    /// returns whether that is news of any.
    pub fn blame(&mut self, error: &GhError, mut which: impl FnMut(&K) -> bool) -> bool {
        let mut news = false;
        for (_, e) in self.entries.iter_mut().filter(|(k, _)| which(k)) {
            news |= e.error.as_ref() != Some(error);
            e.error = Some(error.clone());
        }
        news
    }

    /// The keys due by `by`; none while paused at `now`.
    pub fn due(&self, now: Instant, by: Instant) -> Vec<K> {
        if self.paused_until.is_some_and(|t| t > now) {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|(_, e)| e.next() <= by && e.hold.is_none_or(|h| h <= now))
            .filter(|(_, e)| e.paused.is_none_or(|p| p <= now))
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// When the next key falls due.
    pub fn next(&self) -> Option<Instant> {
        let due = self
            .entries
            .values()
            .map(|e| {
                [e.hold, e.paused]
                    .into_iter()
                    .flatten()
                    .fold(e.next(), Instant::max)
            })
            .min()?;
        Some(self.paused_until.map_or(due, |p| p.max(due)))
    }

    /// Records an answer; returns whether it differs from the last one, or
    /// follows a failure.
    pub fn answered(&mut self, key: &K, pr: Option<PullRequest>, now: Instant) -> bool {
        let Some(e) = self.entries.get_mut(key) else {
            return false;
        };
        let (first, cap) = intervals(pr.as_ref());
        let changed = e.known.as_ref() != Some(&pr);
        // Its update time moves with every comment: that alone is news to
        // show, not a reason to read sooner.
        let timeless = |pr: &Option<PullRequest>| {
            pr.clone().map(|pr| PullRequest {
                updated_ms: None,
                ..pr
            })
        };
        let moved = changed && e.known.as_ref().map(timeless) != Some(timeless(&pr));
        e.interval = if moved || e.tried.is_none() {
            first
        } else {
            (e.interval * 2).clamp(first, cap)
        };
        e.due = now + e.interval;
        e.known = Some(pr);
        e.failures = 0;
        e.tried = Some(now);
        e.hold = None;
        e.paused = None;
        self.paused_until = None;
        e.error.take().is_some() || changed
    }

    /// Has `key` read again within `wait` of its last answer, unless it is
    /// known to be merged or backs off from failures.
    fn within(&mut self, key: &K, now: Instant, wait: Duration) {
        let merged = |pr: &PullRequest| pr.state == PrState::Merged;
        if let Some(e) = self.entries.get_mut(key)
            && e.failures == 0
            && !e.known.iter().flatten().any(merged)
        {
            let at = e.tried.map_or(now, |tried| now.max(tried + wait));
            e.due = e.due.min(at);
        }
    }

    /// A read of `key` failed: it is retried with backoff.
    pub fn failed(&mut self, key: &K, now: Instant) {
        if let Some(e) = self.entries.get_mut(key) {
            e.failures += 1;
            e.due = now + retry(e.failures);
            e.tried = Some(now);
        }
    }

    /// No key is read before `PAUSE` from `now`.
    pub fn pause(&mut self, now: Instant) {
        self.paused_until = Some(now + PAUSE);
        for e in self.entries.values_mut() {
            e.tried = Some(now);
        }
    }

    /// No key `which` accepts is read before `PAUSE` from `now`.
    pub fn pause_some(&mut self, now: Instant, mut which: impl FnMut(&K) -> bool) {
        for (_, e) in self.entries.iter_mut().filter(|(k, _)| which(k)) {
            e.paused = Some(now + PAUSE);
            e.tried = Some(now);
        }
    }

    /// The answers for the keys `which` accepts are unknown.
    pub fn forget(&mut self, mut which: impl FnMut(&K) -> bool) {
        for (_, e) in self.entries.iter_mut().filter(|(k, _)| which(k)) {
            e.known = None;
        }
    }

    /// The keys failing to be read are due now, afresh.
    pub fn retry_failing(&mut self, now: Instant) {
        for e in self.entries.values_mut().filter(|e| e.failures > 0) {
            e.due = now;
            e.failures = 0;
        }
    }

    /// The keys `which` accepts are due now, afresh.
    pub fn renew(&mut self, now: Instant, mut which: impl FnMut(&K) -> bool) {
        for (_, e) in self.entries.iter_mut().filter(|(k, _)| which(k)) {
            e.due = now;
            e.failures = 0;
            e.paused = None;
            e.hold = None;
        }
    }

    /// `key` is read now, whatever holds it back.
    pub fn ask(&mut self, key: &K, now: Instant) {
        self.paused_until = None;
        self.renew(now, |k| k == key);
    }

    /// `key`'s branch was pushed: it is read shortly, at its first interval
    /// again.
    pub fn pushed(&mut self, key: &K, now: Instant) {
        if let Some(e) = self.entries.get_mut(key) {
            e.interval = intervals(e.known.as_ref().and_then(Option::as_ref)).0;
            e.due = e.due.min(now + scaled(PUSH_DELAY));
            e.hold = Some(now + scaled(PUSH_DELAY));
        }
    }

    /// A window became active: keys not tried for [`FOCUS_STALE`] are due,
    /// unless they are backing off from failures.
    pub fn focused(&mut self, now: Instant) {
        for e in self.entries.values_mut() {
            if e.failures == 0 && e.tried.is_none_or(|t| now.duration_since(t) >= FOCUS_STALE) {
                e.due = e.due.min(now);
            }
        }
    }
}

/// What the PR thread is told.
pub enum PrMsg {
    Ci,
    /// A project's worktrees as the catalog listed them: path and branch.
    Worktrees {
        project: ProjectId,
        root: PathBuf,
        git_dir: PathBuf,
        worktrees: Vec<(String, Option<String>)>,
    },
    /// An app window became active.
    Focused,
    /// An agent pushed from, or published a pull request of, the worktree
    /// holding `path`: its refs are read now and its pull request shortly.
    Changed {
        path: PathBuf,
    },
    /// A project moved to another profile: what the other's accounts
    /// found is forgotten, and its pull requests are read again now with
    /// this one's.
    Moved {
        project: ProjectId,
    },
    /// The config changed: lookups failing, as for a project with no
    /// profile, are read again now.
    Reconfigured,
    /// The pull request of `worktree`'s branch is read now, and told to the
    /// reviews whatever the answer.
    Look {
        worktree: WorktreeRef,
    },
    /// The worktrees whose pull request's comments are on screen.
    Watched(HashSet<WorktreeRef>),
}

/// A lookup, for one project.
type Key = (ProjectId, Lookup);

struct Project {
    root: PathBuf,
    git_dir: PathBuf,
    worktrees: Vec<(String, Option<String>)>,
    /// Each worktree's target, by path.
    targets: HashMap<String, (String, github::Target)>,
    /// Object IDs of the targets' tracking refs as last read.
    oids: HashMap<String, Option<String>>,
    on_github: bool,
    probed: Instant,
    /// Reads of the refs that failed since the last that didn't.
    failures: u32,
    /// The repository last sent to the inbox thread.
    inbox_repo: Option<github::Repo>,
    /// Lightweight metadata fingerprint of git config and ref files at the
    /// last successful [`Refs::read`], so idle periodic probes skip spawning git.
    refs_fingerprint: Option<u64>,
}

impl Project {
    /// When the refs are next read: after a backoff once they failed to
    /// read, else every [`PROBE`] for a project on GitHub, and never for one
    /// known to be elsewhere.
    fn next_probe(&self) -> Option<Instant> {
        if self.failures > 0 {
            let doublings = (self.failures - 1).min(16);
            let wait = (REFS_RETRY * 2u32.pow(doublings)).min(REFS_RETRY_MAX);
            Some(self.probed + scaled(wait))
        } else if self.on_github {
            Some(self.probed + crate::test_time::or_env("CHASM_TEST_PR_PROBE_MS", PROBE))
        } else {
            None
        }
    }
}

/// Lightweight metadata fingerprint of the git config and ref files that
/// `Refs::read` observes (`config`, `packed-refs`, `reftable/tables.list`,
/// `refs/heads`, `refs/remotes`). Returns `None` if anything cannot be read
/// so the caller falls back to running git.
fn refs_fingerprint(git_dir: &Path) -> Option<u64> {
    use chasm_core::os::MetadataExt;
    use std::collections::hash_map::DefaultHasher;

    fn hash_meta(h: &mut DefaultHasher, meta: &std::fs::Metadata) {
        meta.dev().hash(h);
        meta.ino().hash(h);
        meta.len().hash(h);
        meta.ctime().hash(h);
        meta.ctime_nsec().hash(h);
        if let Ok(m) = meta.modified() {
            m.hash(h);
        }
    }

    fn hash_opt_file(h: &mut DefaultHasher, tag: &str, path: &Path) -> Option<()> {
        tag.hash(h);
        match std::fs::metadata(path) {
            Ok(meta) => {
                1u8.hash(h);
                hash_meta(h, &meta);
                Some(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                0u8.hash(h);
                Some(())
            }
            Err(_) => None,
        }
    }

    fn hash_dir_tree(h: &mut DefaultHasher, dir: &Path) -> Option<()> {
        let entries = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                0u8.hash(h);
                return Some(());
            }
            Err(_) => return None,
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.ok()?;
            names.push((entry.file_name(), entry.path()));
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        names.len().hash(h);
        for (name, path) in names {
            name.hash(h);
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.is_dir() {
                2u8.hash(h);
                hash_dir_tree(h, &path)?;
            } else {
                1u8.hash(h);
                hash_meta(h, &meta);
            }
        }
        Some(())
    }

    let mut h = DefaultHasher::new();
    hash_opt_file(&mut h, "config", &git_dir.join("config"))?;
    hash_opt_file(&mut h, "packed-refs", &git_dir.join("packed-refs"))?;
    hash_opt_file(
        &mut h,
        "reftable",
        &git_dir.join("reftable").join("tables.list"),
    )?;
    hash_dir_tree(&mut h, &git_dir.join("refs").join("heads"))?;
    hash_dir_tree(&mut h, &git_dir.join("refs").join("remotes"))?;
    Some(h.finish())
}

/// The branch of the worktree at `path`, what is looked up for it, and
/// whether it is on its remote, by a project's `targets` and `oids`.
fn aim<'a>(
    targets: &'a HashMap<String, (String, github::Target)>,
    oids: &HashMap<String, Option<String>>,
    path: &str,
) -> Option<(&'a str, &'a Lookup, bool)> {
    let (branch, target) = targets.get(path)?;
    let pushed = oids.get(&target.tracking).is_some_and(Option::is_some);
    Some((branch, &target.lookup, pushed))
}

struct Worker {
    ci: crate::ci::Polls,
    gh_state: Arc<Gh>,
    settings: Arc<crate::config::Settings>,
    tools: Tools,
    gh: PathBuf,
    db: Connection,
    global: Sender<GlobalMsg>,
    inbox: Sender<InboxMsg>,
    shared: std::sync::Weak<crate::Shared>,
    schedule: Schedule<Key>,
    projects: HashMap<ProjectId, Project>,
    /// The projects whose refs can't be read, and why, as logged.
    unread: crate::failures::Failures,
    /// The last failure logged, so a repeated one isn't.
    logged: Option<String>,
    /// Hosts that don't answer the card's fields.
    summary_hosts: github::SummaryHosts,
    /// The worktrees whose pull request was asked for with [`PrMsg::Look`]
    /// and isn't told yet.
    asked: Vec<WorktreeRef>,
    /// As [`PrMsg::Watched`] told last.
    watched: HashSet<WorktreeRef>,
}

/// Where `gh` can't answer, as the poller last found: missing, or not
/// signed in to a profile's account on a host, by profile and host. A
/// lookup it can't answer shows no pull request, and its stored answer
/// isn't evidence for removing anything meanwhile.
#[derive(Default)]
pub struct Unavailable {
    missing: bool,
    signed_out: Vec<(String, String)>,
}

/// [`Unavailable`], shared by the poller that finds it and what reads it.
pub type Gh = std::sync::Mutex<Unavailable>;

fn unavailable(gh: &Gh) -> std::sync::MutexGuard<'_, Unavailable> {
    gh.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The profile of `project`, whose accounts `gh` reads its pull requests
/// with; `None` for one with none yet.
fn account(db: &Connection, project: &ProjectId) -> Option<String> {
    db.query_row(
        "SELECT profile_id FROM projects WHERE project_id = ?1",
        [&project.0],
        |r| r.get(0),
    )
    .ok()
    .flatten()
}

/// Whether `gh` can't answer `project`'s lookups on `host`
/// ([`Unavailable`]).
fn answers_unavailable(gh: &Gh, db: &Connection, project: &ProjectId, host: &str) -> bool {
    let (missing, signed_out) = {
        let unavailable = unavailable(gh);
        (unavailable.missing, unavailable.signed_out.clone())
    };
    missing
        || (signed_out.iter().any(|(_, h)| h == host)
            && account(db, project).is_some_and(|a| signed_out.contains(&(a, host.to_owned()))))
}

/// The account and tools `gh` and git run with for `project`: its
/// profile's, or without profiles chasmd's `own`, its tokens included.
pub(crate) fn tools_of(
    db: &Connection,
    config: &chasm_config::Config,
    own: &Tools,
    project: &ProjectId,
) -> Result<(String, Tools), String> {
    let profile = crate::profile::of_project_in(db, config, project);
    let account = profile.as_ref().map(|p| p.id.clone()).unwrap_or_default();
    let tools = profile.and_then(|profile| match profile.is_configured() {
        true => crate::worktree::profile_tools(&profile),
        false => Ok(own.clone()),
    })?;
    Ok((account, tools))
}

/// Starts the PR thread, which reads and writes `chasm.sqlite` at `db_path`
/// and takes the messages sent to `rx`.
pub fn spawn(
    shared: std::sync::Weak<crate::Shared>,
    db_path: PathBuf,
    global: Sender<GlobalMsg>,
    inbox: Sender<InboxMsg>,
    settings: Arc<crate::config::Settings>,
    gh_state: Arc<Gh>,
    rx: Receiver<PrMsg>,
) {
    thread::spawn(move || {
        let db = match crate::db::open(&db_path) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("chasmd: the pull request reader cannot open the database: {e}");
                return;
            }
        };
        if let Err(e) = db.execute(
            "DELETE FROM pull_requests WHERE checked_at < ?1",
            [crate::now_ms() - FORGET_MS],
        ) {
            eprintln!("chasmd: cannot forget old pull requests: {e}");
        }
        let mut worker = Worker {
            ci: Default::default(),
            gh_state,
            settings,
            tools: Tools::inherit(),
            gh: gh_bin(),
            db,
            global,
            inbox,
            shared: shared.clone(),
            schedule: Schedule::default(),
            projects: HashMap::new(),
            unread: Default::default(),
            logged: None,
            summary_hosts: Default::default(),
            asked: Vec::new(),
            watched: HashSet::new(),
        };
        if let Some(shared) = shared.upgrade() {
            let _ = worker.ci.pass(&shared, &worker.db);
        }
        loop {
            let now = Instant::now();
            let wake = worker
                .projects
                .values()
                .filter_map(Project::next_probe)
                .chain(worker.schedule.next())
                .chain(worker.ci.next())
                .min();
            let msg = match wake {
                Some(at) => rx.recv_timeout(at.saturating_duration_since(now)),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match msg {
                Ok(msg) => worker.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Ok(msg) = rx.try_recv() {
                worker.handle(msg);
            }
            worker.probe_due();
            if let Some(shared) = shared.upgrade()
                && let Err(e) = worker.ci.pass(&shared, &worker.db)
            {
                worker.log(&e)
            }
            worker.read_due();
            worker.answer_asked();
        }
    });
}

impl Worker {
    /// Publishes what is known now of the worktrees asked for, news or not.
    fn answer_asked(&mut self) {
        for worktree in std::mem::take(&mut self.asked) {
            self.publish(&worktree.project, |path| path == worktree.path);
        }
    }

    fn handle(&mut self, msg: PrMsg) {
        match msg {
            PrMsg::Ci => {}
            PrMsg::Worktrees {
                project,
                root,
                git_dir,
                worktrees,
            } => {
                let now = Instant::now();
                let entry = self.projects.entry(project.clone()).or_insert(Project {
                    root: root.clone(),
                    git_dir: git_dir.clone(),
                    worktrees: Vec::new(),
                    targets: HashMap::new(),
                    oids: HashMap::new(),
                    on_github: false,
                    probed: now,
                    failures: 0,
                    inbox_repo: None,
                    refs_fingerprint: None,
                });
                entry.root = root;
                entry.git_dir = git_dir;
                entry.worktrees = worktrees;
                self.probe(&project, true, true);
            }
            PrMsg::Changed { path } => self.changed(&path),
            PrMsg::Moved { project } => {
                self.schedule.renew(Instant::now(), |(p, _)| *p == project);
                self.schedule.forget(|(p, _)| *p == project);
                if let Err(e) = self.db.execute(
                    "DELETE FROM pull_requests WHERE project_id = ?1",
                    [&project.0],
                ) {
                    eprintln!("chasmd: cannot forget a moved project's pull requests: {e}");
                }
                self.publish(&project, |_| true);
            }
            PrMsg::Look { worktree } => {
                let project = self.projects.get(&worktree.project);
                if let Some((_, target)) = project.and_then(|p| p.targets.get(&worktree.path)) {
                    let key = (worktree.project.clone(), target.lookup.clone());
                    self.schedule.ask(&key, Instant::now());
                }
                self.asked.push(worktree);
            }
            PrMsg::Watched(watched) => {
                self.watched = watched;
                self.watch();
            }
            PrMsg::Reconfigured => self.schedule.retry_failing(Instant::now()),
            PrMsg::Focused => {
                let now = Instant::now();
                self.schedule.focused(now);
                let ids: Vec<ProjectId> = self
                    .projects
                    .iter()
                    .filter(|(_, p)| {
                        p.on_github
                            && p.failures == 0
                            && now.duration_since(p.probed) >= scaled(FOCUS_PROBE)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    self.probe(&id, false, true);
                }
            }
        }
    }

    /// Has the schedule know the lookups of what is watched.
    fn watch(&mut self) {
        let keys: Vec<Key> = (self.watched.iter())
            .filter_map(|w| {
                let (_, target) = self.projects.get(&w.project)?.targets.get(&w.path)?;
                Some((w.project.clone(), target.lookup.clone()))
            })
            .collect();
        self.schedule.watch(|key| keys.contains(key));
    }

    /// [`PrMsg::Changed`].
    fn changed(&mut self, path: &std::path::Path) {
        let found = (self.projects.iter())
            .flat_map(|(id, p)| p.worktrees.iter().map(move |(w, _)| (id, w)))
            .filter(|(_, w)| path.starts_with(w))
            .max_by_key(|(_, w)| w.len())
            .map(|(id, w)| (id.clone(), w.clone()));
        let Some((id, worktree)) = found else {
            return;
        };
        self.probe(&id, false, true);
        let target = (self.projects.get(&id))
            .and_then(|p| p.targets.get(&worktree))
            .map(|(_, t)| t.lookup.clone());
        if let Some(lookup) = target {
            self.ci.pushed(&id, &lookup.branch, Instant::now());
            self.schedule.pushed(&(id, lookup), Instant::now());
        }
    }

    fn probe_due(&mut self) {
        let now = Instant::now();
        let due: Vec<ProjectId> = self
            .projects
            .iter()
            .filter(|(_, p)| p.next_probe().is_some_and(|at| at <= now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            self.probe(&id, false, false);
        }
    }

    /// Reads `id`'s refs: its worktrees' targets, and the pushes since the
    /// last probe. Publishes every worktree's known pull request when
    /// `publish`, else those whose target changed or whose branch is on its
    /// remote now or no longer, which [`Self::unanswered`] goes by.
    fn probe(&mut self, id: &ProjectId, publish: bool, force: bool) {
        let now = Instant::now();
        let fp = {
            let Some(project) = self.projects.get_mut(id) else {
                return;
            };
            let fp = refs_fingerprint(&project.git_dir);
            if !force
                && !publish
                && project.failures == 0
                && fp.is_some()
                && project.refs_fingerprint == fp
            {
                project.probed = now;
                return;
            }
            fp
        };
        // Read with the profile's tools, so the GitHub hosts its remotes
        // are on are the ones its gh knows.
        let tools = self.tools_of(id).map(|(_, tools)| tools);
        let Some(project) = self.projects.get_mut(id) else {
            return;
        };
        project.probed = now;
        let refs = match tools.and_then(|tools| {
            Refs::read(&tools, self.settings.hosts(), &project.root, REFS_TIMEOUT)
        }) {
            Ok(refs) => refs,
            Err(e) => {
                // A project that can't be read keeps what it showed, and
                // is read again later, timed from when this read gave up.
                project.failures = project.failures.saturating_add(1);
                project.probed = Instant::now();
                project.refs_fingerprint = None;
                let why = format!("cannot read the refs of {}: {e}", project.root.display());
                if self.unread.is_news(&id.0, &why) {
                    eprintln!("chasmd: {why}");
                }
                return;
            }
        };
        project.failures = 0;
        project.refs_fingerprint = fp;
        self.unread.clear(&id.0);
        project.on_github = refs.on_github();
        let repo = refs.base().map(|(_, repo)| repo.clone());
        if project.inbox_repo != repo {
            project.inbox_repo.clone_from(&repo);
            let _ = self.inbox.send(InboxMsg::Repo {
                project: id.clone(),
                repo,
            });
        }
        let mut targets = HashMap::new();
        for (path, branch) in &project.worktrees {
            if let Some(branch) = branch
                && let Some(target) = refs.target(branch)
            {
                targets.insert(path.clone(), (branch.clone(), target));
            }
        }
        let mut pushed = Vec::new();
        let mut oids = HashMap::new();
        for (_, target) in targets.values() {
            let oid = refs.oid(&target.tracking).map(str::to_owned);
            if let Some(old) = project.oids.get(&target.tracking)
                && *old != oid
            {
                pushed.push(target.lookup.clone());
            }
            oids.insert(target.tracking.clone(), oid);
        }
        let was = (
            std::mem::replace(&mut project.targets, targets),
            std::mem::replace(&mut project.oids, oids),
        );
        let is = (&project.targets, &project.oids);
        let changed: Vec<String> = project
            .worktrees
            .iter()
            .map(|(path, _)| path)
            .filter(|path| publish || aim(&was.0, &was.1, path) != aim(is.0, is.1, path))
            .cloned()
            .collect();
        for (_, target) in project.targets.values() {
            let key = (id.clone(), target.lookup.clone());
            let oid = project.oids.get(&target.tracking).cloned().flatten();
            let db = &self.db;
            self.schedule.track(key.clone(), now, || {
                let (pr, age, stored_oid) = stored(db, &key)?;
                // Pushed since it was read: read again now.
                Some((
                    pr,
                    if stored_oid == oid {
                        age
                    } else {
                        Duration::MAX
                    },
                ))
            });
        }
        for lookup in pushed {
            self.ci.pushed(id, &lookup.branch, now);
            self.schedule.pushed(&(id.clone(), lookup), now);
        }
        let projects = &self.projects;
        self.schedule.retain(|(p, lookup)| {
            projects
                .get(p)
                .is_some_and(|p| p.targets.values().any(|(_, t)| &t.lookup == lookup))
        });
        self.watch();
        for lookup in self.runs_wait(id) {
            let key = (id.clone(), lookup);
            self.schedule.within(&key, now, scaled(RUN_WAITS));
        }
        self.publish(id, |path| changed.contains(&path.to_owned()));
    }

    /// Sends the known pull request of `id`'s worktrees `which` accepts:
    /// none for one with no target, or no answer yet, or while `gh` is
    /// unavailable.
    fn publish(&self, id: &ProjectId, which: impl Fn(&str) -> bool) {
        let Some(project) = self.projects.get(id) else {
            return;
        };
        let mut pulls = Vec::new();
        let prs: Vec<_> = project
            .worktrees
            .iter()
            .filter(|(path, _)| which(path))
            .map(|(path, branch)| {
                let target = project.targets.get(path).map(|(_, target)| target);
                let known = target.and_then(|t| {
                    self.schedule
                        .known(&(id.clone(), t.lookup.clone()))
                        .cloned()
                        .flatten()
                });
                // The last found even where `gh` can't answer now: the
                // review says that itself.
                let found = match (&known, target) {
                    (None, Some(target)) => self.unanswered(id, target).map_or(Ok(None), Err),
                    _ => Ok(known.clone()),
                };
                pulls.push((path.clone(), found));
                let pr = known.filter(|_| {
                    target.is_some_and(|t| {
                        !answers_unavailable(&self.gh_state, &self.db, id, &t.lookup.head.host)
                    })
                });
                (path.clone(), branch.clone(), pr)
            })
            .collect();
        if let Some(shared) = self.shared.upgrade() {
            shared.reviews().tell(crate::review::Msg::Pulls {
                project: id.clone(),
                pulls,
            });
        }
        if !prs.is_empty() {
            let _ = self.global.send(GlobalMsg::Prs {
                project: id.clone(),
                prs,
            });
        }
    }

    /// Why it isn't known whether `target`'s branch has a pull request,
    /// where it may have one: a branch that was never pushed has none. A
    /// failure that passes by itself doesn't cast doubt on an answer that
    /// there is none.
    fn unanswered(&self, id: &ProjectId, target: &github::Target) -> Option<GhError> {
        let key = (id.clone(), target.lookup.clone());
        let host = &target.lookup.head.host;
        let error = match self.schedule.error(&key) {
            Some(error) => error.clone(),
            // Not even tried, as others were in vain.
            None if unavailable(&self.gh_state).missing => GhError::Missing,
            None if answers_unavailable(&self.gh_state, &self.db, id, host) => {
                GhError::Unauthenticated(host.clone())
            }
            None => return None,
        };
        let lasts = matches!(
            error,
            GhError::Missing
                | GhError::Unauthenticated(_)
                | GhError::NoAccess(_)
                | GhError::OrgSignIn(..)
        );
        let pushed =
            (self.projects.get(id)?.oids.get(&target.tracking)).is_some_and(Option::is_some);
        (pushed && (lasts || self.schedule.known(&key).is_none())).then_some(error)
    }

    /// Publishes the worktrees of `ids`, whose pull requests couldn't be
    /// read. While `gh` ran, a branch can have gone from its remote, or the
    /// remote from GitHub, and then there is nothing to say of it: the refs
    /// are read first.
    fn publish_failure(&mut self, ids: &[ProjectId]) {
        for id in ids {
            if (self.projects.get(id)).is_some_and(|p| !p.targets.is_empty()) {
                self.probe(id, false, true);
            }
            self.publish(id, |_| true);
        }
    }

    /// Publishes every project's worktrees.
    fn publish_all(&self) {
        for id in self.projects.keys() {
            self.publish(id, |_| true);
        }
    }

    /// The projects in profile `account` chasm polls.
    fn projects_of(&self, profile: &str) -> Vec<ProjectId> {
        (self.projects.keys())
            .filter(|id| account(&self.db, id).as_deref() == Some(profile))
            .cloned()
            .collect()
    }

    /// The object ID of `lookup`'s tracking ref in `id`, as last probed.
    fn oid(&self, id: &ProjectId, lookup: &Lookup) -> Option<String> {
        let project = self.projects.get(id)?;
        let (_, target) = project
            .targets
            .values()
            .find(|(_, t)| &t.lookup == lookup)?;
        project.oids.get(&target.tracking).cloned().flatten()
    }

    /// The pushed branches of `id` that a run of an automation waits for to
    /// be merged.
    fn runs_wait(&self, id: &ProjectId) -> Vec<Lookup> {
        let Some(project) = self.projects.get(id) else {
            return Vec::new();
        };
        let pushed = (project.targets.iter())
            .filter(|(_, (_, t))| project.oids.get(&t.tracking).is_some_and(Option::is_some));
        pushed
            .filter(|(path, _)| {
                crate::automation::tree::waits(&self.db, path).unwrap_or_else(|e| {
                    eprintln!("chasmd: {path}: cannot read its run: {e}");
                    false
                })
            })
            .map(|(_, (_, t))| t.lookup.clone())
            .collect()
    }

    /// [`tools_of`] for `project`.
    fn tools_of(&self, project: &ProjectId) -> Result<(String, Tools), String> {
        tools_of(&self.db, &self.settings.config(), &self.tools, project)
    }

    /// Reads the due lookups, one `gh` run per project and batch.
    fn read_due(&mut self) {
        let now = Instant::now();
        let due = self.schedule.due(now, now);
        if due.is_empty() {
            return;
        }
        let soon = self.schedule.due(now, now + PIGGYBACK);
        let mut by_project: HashMap<ProjectId, Vec<Lookup>> = HashMap::new();
        // Profiles and hosts `gh` was found signed out of this time.
        let mut signed_out: Vec<(String, String)> = Vec::new();
        for (project, lookup) in soon {
            if due.iter().any(|(p, _)| *p == project) {
                by_project.entry(project).or_default().push(lookup);
            }
        }
        // Who asked isn't kept waiting for the others, each of which can
        // take until its time is out.
        let asked: HashSet<ProjectId> = self.asked.iter().map(|w| w.project.clone()).collect();
        let mut by_project: Vec<_> = by_project.into_iter().collect();
        by_project.sort_by_key(|(project, _)| !asked.contains(project));
        for (project, mut lookups) in by_project {
            if !asked.contains(&project) {
                self.answer_asked();
            }
            lookups.sort_by(|a, b| a.head.host.cmp(&b.head.host).then_with(|| a.cmp(b)));
            let (account, tools) = match self.tools_of(&project) {
                Ok(found) => found,
                Err(e) => {
                    self.log(&e);
                    for lookup in &lookups {
                        self.schedule
                            .failed(&(project.clone(), lookup.clone()), now);
                    }
                    self.blame(&project, &lookups, &GhError::Failed(e));
                    continue;
                }
            };
            // One `gh` run reads one host.
            let batches = lookups
                .chunk_by(|a, b| a.head.host == b.head.host)
                .flat_map(|same| same.chunks(BATCH));
            for batch in batches {
                let host = &batch[0].head.host;
                if signed_out.iter().any(|(a, h)| *a == account && h == host) {
                    continue;
                }
                let summary_only = self.summary_hosts.contains(host);
                let answers = github::pull_requests(
                    &tools,
                    &self.gh,
                    &mut self.summary_hosts,
                    batch,
                    GH_TIMEOUT,
                )
                .map_err(|e| e.with_reset(&tools, &self.gh, host, GH_TIMEOUT));
                if !summary_only && self.summary_hosts.contains(host) {
                    self.log(&format!(
                        "{host} has no pull request card fields; reading summaries only"
                    ));
                }
                let now = Instant::now();
                let answers = match answers {
                    Ok(answers) => answers,
                    Err(e) => {
                        self.log(&e.to_string());
                        if matches!(e, GhError::Missing) {
                            self.schedule.pause(now);
                            self.schedule.blame(&e, |_| true);
                            if !std::mem::replace(&mut unavailable(&self.gh_state).missing, true) {
                                let ids: Vec<_> = self.projects.keys().cloned().collect();
                                self.publish_failure(&ids);
                            }
                            return;
                        }
                        // Only this profile's account on this host is signed
                        // out: its lookups there wait, and the others read
                        // on.
                        if matches!(e, GhError::Unauthenticated(_)) {
                            let host = host.clone();
                            signed_out.push((account.clone(), host.clone()));
                            let ids = self.projects_of(&account);
                            let theirs = |(p, l): &Key| l.head.host == host && ids.contains(p);
                            self.schedule.pause_some(now, theirs);
                            self.schedule.blame(&e, theirs);
                            let first = {
                                let mut unavailable = unavailable(&self.gh_state);
                                let signed_out = (account.clone(), host);
                                let first = !unavailable.signed_out.contains(&signed_out);
                                if first {
                                    unavailable.signed_out.push(signed_out);
                                }
                                first
                            };
                            if first {
                                self.publish_failure(&ids);
                            }
                            continue;
                        }
                        for lookup in batch {
                            self.schedule
                                .failed(&(project.clone(), lookup.clone()), now);
                        }
                        self.blame(&project, batch, &e);
                        continue;
                    }
                };
                self.logged = None;
                let (missing, signed_in) = {
                    let mut unavailable = unavailable(&self.gh_state);
                    let before = unavailable.signed_out.len();
                    unavailable
                        .signed_out
                        .retain(|(a, h)| *a != account || h != host);
                    (
                        std::mem::take(&mut unavailable.missing),
                        unavailable.signed_out.len() != before,
                    )
                };
                // Signed in again: the account's other lookups there are
                // read now, not when their pause ends.
                if signed_in {
                    let ids = self.projects_of(&account);
                    self.schedule
                        .renew(now, |(p, l)| l.head.host == *host && ids.contains(p));
                }
                let recovered = missing || signed_in;
                let mut changed = Vec::new();
                let mut unanswered = Vec::new();
                for (lookup, answer) in batch.iter().zip(answers) {
                    let key = (project.clone(), lookup.clone());
                    let Some(pr) = answer else {
                        self.schedule.failed(&key, now);
                        unanswered.push(lookup.clone());
                        continue;
                    };
                    let pr = pr.map(convert);
                    let oid = self.oid(&project, lookup);
                    if let Err(e) = store(&self.db, &key, pr.as_ref(), oid.as_deref()) {
                        eprintln!("chasmd: cannot store a pull request: {e}");
                    }
                    if self.schedule.answered(&key, pr, now) {
                        changed.push(lookup.clone());
                    }
                }
                let partly =
                    GhError::Failed("GitHub answered only a part of what was asked".into());
                if !unanswered.is_empty() {
                    self.blame(&project, &unanswered, &partly);
                }
                if recovered {
                    self.publish_all();
                } else if !changed.is_empty() {
                    let Some(p) = self.projects.get(&project) else {
                        continue;
                    };
                    let paths: Vec<String> = p
                        .targets
                        .iter()
                        .filter(|(_, (_, t))| changed.contains(&t.lookup))
                        .map(|(path, _)| path.clone())
                        .collect();
                    self.publish(&project, |path| paths.iter().any(|p| p == path));
                }
            }
        }
    }

    /// `lookups` of `project` couldn't be read, which their worktrees are
    /// told unless they know.
    fn blame(&mut self, project: &ProjectId, lookups: &[Lookup], error: &GhError) {
        let news = (self.schedule).blame(error, |(p, l)| p == project && lookups.contains(l));
        if news {
            self.publish_failure(std::slice::from_ref(project));
        }
    }

    fn log(&mut self, e: &str) {
        if self.logged.as_deref() != Some(e) {
            eprintln!("chasmd: no pull requests from GitHub: {e}");
            self.logged = Some(e.to_owned());
        }
    }
}

pub(crate) fn checks(c: github::Checks) -> Checks {
    match c {
        github::Checks::Passing => Checks::Passing,
        github::Checks::Failing => Checks::Failing,
        github::Checks::Pending => Checks::Pending,
    }
}

pub(crate) fn state(state: github::PrState) -> PrState {
    match state {
        github::PrState::Open => PrState::Open,
        github::PrState::Draft => PrState::Draft,
        github::PrState::Merged => PrState::Merged,
        github::PrState::Closed => PrState::Closed,
    }
}

fn convert(pr: github::PullRequest) -> PullRequest {
    PullRequest {
        watch: None,
        number: pr.number,
        url: pr.url,
        state: state(pr.state),
        checks: pr.checks.map(checks),
        review: pr.review.map(review),
        head_sha: Some(pr.head_sha).filter(|s| !s.is_empty()),
        base: pr.base.map(|(repo, branch)| chasm_protocol::PrBase {
            owner: repo.owner,
            name: repo.name,
            branch,
        }),
        title: Some(pr.title).filter(|t| !t.is_empty()),
        head_branch: Some(pr.head_branch).filter(|b| !b.is_empty()),
        updated_ms: pr.updated_ms,
        mergeable: pr.mergeable,
        check_counts: pr
            .check_counts
            .map(|[passing, failing, pending]| CheckCounts {
                passing,
                failing,
                pending,
            }),
        check_runs: (pr.check_runs.into_iter())
            .map(|c| PrCheck {
                name: c.name,
                state: checks(c.state),
                url: c.url,
            })
            .collect(),
        reviewers: (pr.reviewers.into_iter())
            .map(|(name, r)| PrReviewer {
                name,
                review: review(r),
            })
            .collect(),
    }
}

fn review(r: github::Review) -> Review {
    match r {
        github::Review::Approved => Review::Approved,
        github::Review::ChangesRequested => Review::ChangesRequested,
        github::Review::Required => Review::Required,
    }
}

/// The pull request last found for `lookup` of `project`, as stored;
/// none while `gh` can't answer for it.
pub(crate) fn answer(
    gh: &Gh,
    db: &Connection,
    project: &ProjectId,
    lookup: &Lookup,
) -> Option<PullRequest> {
    if answers_unavailable(gh, db, project, &lookup.head.host) {
        return None;
    }
    stored(db, &(project.clone(), lookup.clone()))?.0
}

/// The branches open pull requests of `project`'s worktrees target, as
/// stored, each with a pull request's number.
pub(crate) fn open_bases(db: &Connection, project: &ProjectId) -> Vec<(String, u64)> {
    let read = || -> rusqlite::Result<Vec<String>> {
        let mut stmt =
            db.prepare("SELECT pr FROM pull_requests WHERE project_id = ?1 AND pr IS NOT NULL")?;
        stmt.query_map([&project.0], |r| r.get(0))?.collect()
    };
    let rows = read().unwrap_or_else(|e| {
        eprintln!("chasmd: cannot read stored pull requests: {e}");
        Vec::new()
    });
    let mut bases: Vec<(String, u64)> = rows
        .iter()
        .filter_map(|json| chasm_protocol::wire::from_json_str::<PullRequest>(json).ok())
        .filter(|pr| matches!(pr.state, PrState::Open | PrState::Draft))
        .filter_map(|pr| Some((pr.base?.branch, pr.number)))
        .collect();
    bases.sort();
    bases.dedup_by(|a, b| a.0 == b.0);
    bases
}

/// `lookup`'s bases as stored.
fn bases(lookup: &Lookup) -> String {
    let bases: Vec<String> = lookup.bases.iter().map(ToString::to_string).collect();
    bases.join(" ")
}

/// The stored answer for `key`, its age and the tracking ref's object ID
/// it was read at.
fn stored(db: &Connection, key: &Key) -> Option<(Option<PullRequest>, Duration, Option<String>)> {
    let (project, lookup) = key;
    let row: Option<(Option<String>, i64, Option<String>)> = db
        .query_row(
            "SELECT pr, checked_at, oid FROM pull_requests \
             WHERE project_id = ?1 AND head = ?2 AND branch = ?3 AND bases = ?4",
            params![
                project.0,
                lookup.head.to_string(),
                lookup.branch,
                bases(lookup)
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .unwrap_or_else(|e| {
            eprintln!("chasmd: cannot read a stored pull request: {e}");
            None
        });
    let (pr, checked_at, oid) = row?;
    let pr = match pr {
        Some(json) => Some(chasm_protocol::wire::from_json_str(&json).ok()?),
        None => None,
    };
    let age = Duration::from_millis((crate::now_ms() - checked_at).max(0) as u64);
    Some((pr, age, oid))
}

fn store(
    db: &Connection,
    key: &Key,
    pr: Option<&PullRequest>,
    oid: Option<&str>,
) -> rusqlite::Result<()> {
    let (project, lookup) = key;
    let json =
        pr.map(|pr| chasm_protocol::wire::to_json_string(pr).expect("a pull request serializes"));
    db.execute(
        "INSERT INTO pull_requests (project_id, head, branch, bases, pr, oid, checked_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT (project_id, head, branch, bases) \
         DO UPDATE SET pr = excluded.pr, oid = excluded.oid, checked_at = excluded.checked_at",
        params![
            project.0,
            lookup.head.to_string(),
            lookup.branch,
            bases(lookup),
            json,
            oid,
            crate::now_ms()
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(state: PrState, checks: Option<Checks>) -> PullRequest {
        PullRequest {
            number: 7,
            url: "https://github.com/acme/widget/pull/7".into(),
            state,
            checks,
            review: None,
            head_sha: None,
            base: None,
            ..Default::default()
        }
    }

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn refs_that_failed_to_read_are_read_again_with_backoff() {
        let t0 = Instant::now();
        let mut p = Project {
            root: PathBuf::new(),
            git_dir: PathBuf::new(),
            worktrees: Vec::new(),
            targets: HashMap::new(),
            oids: HashMap::new(),
            on_github: false,
            probed: t0,
            failures: 0,
            inbox_repo: None,
            refs_fingerprint: None,
        };
        // Known not to be on GitHub: never read on a timer.
        assert_eq!(p.next_probe(), None);
        let waits: Vec<Duration> = (1..=8)
            .map(|failures| {
                p.failures = failures;
                p.next_probe().unwrap() - t0
            })
            .collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300].map(S).to_vec());
        p.failures = u32::MAX;
        assert_eq!(p.next_probe(), Some(t0 + S(300)));
        // On GitHub: backing off while failing, then every probe interval.
        p.on_github = true;
        assert_eq!(p.next_probe(), Some(t0 + S(300)));
        p.failures = 0;
        assert_eq!(p.next_probe(), Some(t0 + PROBE));
    }

    #[test]
    fn unchanged_answers_back_off_to_a_cap_and_a_change_resets() {
        let mut t = Instant::now();
        let mut s = Schedule::default();
        s.track("k", t, || None);
        let open = pr(PrState::Open, Some(Checks::Passing));
        assert!(s.answered(&"k", Some(open.clone()), t));
        let mut gaps = Vec::new();
        for _ in 0..5 {
            let next = s.next().unwrap();
            gaps.push(next - t);
            t = next;
            assert!(!s.answered(&"k", Some(open.clone()), t));
        }
        assert_eq!(gaps, vec![S(120), S(240), S(480), S(900), S(900)]);
        // A new update time is news, but keeps the interval.
        let commented = PullRequest {
            updated_ms: Some(1),
            ..open
        };
        assert!(s.answered(&"k", Some(commented), t));
        assert_eq!(s.next().unwrap() - t, S(900));
        // Checks start: read every 30 seconds while they run.
        let pending = pr(PrState::Open, Some(Checks::Pending));
        assert!(s.answered(&"k", Some(pending.clone()), t));
        assert_eq!(s.next().unwrap() - t, S(30));
        assert!(!s.answered(&"k", Some(pending), t));
        assert_eq!(s.next().unwrap() - t, S(30));
        // Merged: idle, up to an hour apart.
        assert!(s.answered(&"k", Some(pr(PrState::Merged, None)), t));
        assert_eq!(s.next().unwrap() - t, S(600));
        for _ in 0..4 {
            assert!(!s.answered(&"k", Some(pr(PrState::Merged, None)), t));
        }
        assert_eq!(s.next().unwrap() - t, S(3600));
    }

    /// Only what is watched stays at its first interval, and only meanwhile.
    #[test]
    fn a_watched_pull_request_is_not_backed_off() {
        let t = Instant::now();
        let mut s = Schedule::default();
        let open = pr(PrState::Open, None);
        for key in ["k", "other"] {
            s.track(key, t, || Some((Some(open.clone()), S(0))));
            for _ in 0..4 {
                s.answered(&key, Some(open.clone()), t);
            }
        }
        assert_eq!(s.next(), Some(t + S(900)));
        s.watch(|k| *k == "k");
        assert_eq!(s.next(), Some(t + S(120)));
        assert_eq!(s.due(t + S(899), t + S(899)), ["k"]);
        let now = t + S(120);
        s.answered(&"k", Some(open.clone()), now);
        assert_eq!(s.next(), Some(now + S(120)));
        // Failures back off all the same.
        s.failed(&"k", now);
        s.failed(&"k", now);
        s.watch(|k| *k == "k");
        assert_eq!(s.next(), Some(now + S(120)));
        s.failed(&"k", now);
        s.watch(|k| *k == "k");
        assert_eq!(s.next(), Some(now + S(240)));
        // Nobody looks: it is as far apart as it had grown, at once.
        s.answered(&"k", Some(open), now);
        assert_eq!(s.next(), Some(now + S(120)));
        s.watch(|_| false);
        assert_eq!(s.due(now + S(899), now + S(899)), ["other"]);
        // One merged has nothing to look at so often.
        s.watch(|k| *k == "k");
        s.answered(&"k", Some(pr(PrState::Merged, None)), now);
        s.answered(&"k", Some(pr(PrState::Merged, None)), now);
        assert_eq!(s.due(now + S(1199), now + S(1199)), ["other"]);
    }

    #[test]
    fn what_a_run_waits_for_is_read_within_a_minute_however_long_it_stays() {
        let mut t = Instant::now();
        let mut s = Schedule::default();
        s.track("k", t, || None);
        let open = pr(PrState::Open, Some(Checks::Passing));
        // It may have backed off before the run was over.
        for _ in 0..5 {
            s.answered(&"k", Some(open.clone()), t);
        }
        for _ in 0..5 {
            s.within(&"k", t + S(20), RUN_WAITS);
            assert_eq!(s.next().unwrap() - t, RUN_WAITS);
            t = s.next().unwrap();
            s.answered(&"k", Some(open.clone()), t);
        }
        s.failed(&"k", t);
        s.within(&"k", t, RUN_WAITS);
        assert_eq!(s.next().unwrap() - t, S(60));
        s.answered(&"k", Some(pr(PrState::Merged, None)), t);
        s.within(&"k", t, RUN_WAITS);
        assert_eq!(s.next().unwrap() - t, S(600));
        // One read by an earlier chasmd.
        let mut s = Schedule::default();
        s.track("k", t, || Some((None, S(100))));
        s.within(&"k", t, RUN_WAITS);
        assert_eq!(s.due(t, t), ["k"]);
    }

    #[test]
    fn failures_back_off_and_keep_the_last_answer() {
        let t = Instant::now();
        let mut s = Schedule::default();
        s.track("k", t, || Some((Some(pr(PrState::Draft, None)), S(9999))));
        let mut gaps = Vec::new();
        for _ in 0..7 {
            s.failed(&"k", t);
            gaps.push(s.next().unwrap() - t);
        }
        assert_eq!(
            gaps,
            vec![S(60), S(120), S(240), S(480), S(960), S(1800), S(1800)]
        );
        assert_eq!(s.known(&"k"), Some(&Some(pr(PrState::Draft, None))));
    }

    #[test]
    fn a_signed_out_account_pauses_only_its_own_lookups() {
        let t = Instant::now();
        let mut s = Schedule::default();
        for k in ["work", "personal"] {
            s.track(k, t, || None);
        }
        s.pause_some(t, |k| *k == "work");
        assert_eq!(s.due(t, t), vec!["personal"]);
        s.answered(&"personal", None, t);
        // Neither a push nor focus reads it before the pause ends.
        s.pushed(&"work", t + S(10));
        s.focused(t + S(120));
        assert!(!s.due(t + S(599), t + S(599)).contains(&"work"));
        assert!(s.due(t + S(600), t + S(600)).contains(&"work"));
        // A move to another account reads it now.
        s.pause_some(t, |k| *k == "work");
        s.renew(t + S(1), |k| *k == "work");
        assert_eq!(s.due(t + S(1), t + S(1)), vec!["work"]);
    }

    #[test]
    fn a_pushed_lookup_waits_even_when_others_are_read() {
        let t = Instant::now();
        let mut s = Schedule::default();
        s.track("pushed", t, || None);
        s.track("other", t, || None);
        s.answered(&"pushed", None, t);
        s.pushed(&"pushed", t + S(30));
        // A run for "other" now doesn't take it along, nor does focus.
        s.focused(t + S(90));
        assert_eq!(s.due(t + S(30), t + S(90)), vec!["other"]);
        assert_eq!(s.next(), Some(t));
        s.answered(&"other", None, t + S(30));
        assert_eq!(s.next(), Some(t + S(35)));
    }
}
