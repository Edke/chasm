//! How far each project's main checkout is behind the remote branch its
//! branch tracks, checked on a thread of its own, one project at a time.
//!
//! A project the sidebar lists is fetched every [`EVERY`], by
//! [`chasm_worktree::fetch`], so without asking anyone for a password or a
//! key. In between, the commits are counted again whenever its branches
//! move, which asks no remote. A failed check is said in chasmd's log alone
//! and retried with backoff; meanwhile no count is published, as nothing
//! says the last one still holds.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use chasm_catalog::Tools;
use chasm_catalog::upstream::{self, Upstream};
use chasm_core::clock::system_ms;
use chasm_protocol::{ProjectId, UpstreamRow};
use chasm_worktree::fetch::{self, Ask};
use chasm_worktree::hooks::{FailKind, StepCtx};
use rusqlite::Connection;

use super::global::GlobalMsg;
use super::pr;

/// What the thread is told.
pub enum UpstreamMsg {
    /// A project was loaded, or its branches, refs or git config moved.
    Moved { project: ProjectId, main: Main },
    /// `project`'s remote was asked just now, and answered.
    Fetched(ProjectId),
    /// What the sidebar lists may have changed: a project listed since it
    /// was looked at is checked now.
    Listed,
    /// An app window became active: what failed is tried again.
    Focused,
}

/// A project's main checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Main {
    pub root: PathBuf,
    /// The repository's common git directory.
    pub git_dir: PathBuf,
    /// `None` for a detached HEAD.
    pub branch: Option<String>,
}

/// What is published of a project's main checkout while it is on the
/// branch. Written by the thread, read by the global actor.
pub type UpstreamState = Mutex<HashMap<ProjectId, (String, UpstreamRow)>>;

/// What `project`'s main checkout says while on `branch`.
pub(crate) fn of(
    state: &UpstreamState,
    project: &ProjectId,
    branch: Option<&str>,
) -> Option<UpstreamRow> {
    let state = state.lock().unwrap_or_else(PoisonError::into_inner);
    let (on, row) = state.get(project)?;
    (Some(on.as_str()) == branch).then(|| row.clone())
}

/// Between two checks of a project.
const EVERY: Duration = Duration::from_secs(5 * 60);
/// Between two fetches, so that those of many projects spread out.
const PACE: Duration = Duration::from_secs(2);
/// When a project the sidebar doesn't list is looked at again.
const RELOOK: Duration = Duration::from_secs(60);
/// A window that becomes active tries what failed again after this long.
const RETRY: Duration = Duration::from_secs(60);
/// The longest wait: the clock waited on stops while the machine sleeps.
const MAX_WAIT: Duration = Duration::from_secs(30);
/// How long git may take to count.
const COUNT: Duration = Duration::from_secs(10);

const CHECK: Ask = Ask {
    limit: Duration::from_secs(30),
    fresh: Duration::from_secs(60),
    rest: Duration::ZERO,
};

fn ms(d: Duration) -> i64 {
    pr::scaled(d).as_millis() as i64
}

struct Entry {
    main: Main,
    /// Wall-clock times, so that sleep counts towards the wait.
    due_ms: i64,
    tried_ms: i64,
    failures: u32,
    /// When the remote last answered for `of`.
    checked_ms: Option<i64>,
    /// The remote branch it was last checked against.
    of: Option<upstream::Tracked>,
    /// The sidebar didn't list it when last looked at.
    unlisted: bool,
}

struct Worker {
    settings: Arc<crate::config::Settings>,
    tools: Tools,
    db: Connection,
    global: Sender<GlobalMsg>,
    state: Arc<UpstreamState>,
    entries: HashMap<ProjectId, Entry>,
    paced_until: i64,
    /// The last failure logged of each project, so a repeated one isn't.
    logged: HashMap<ProjectId, String>,
}

/// Starts the thread, which reads `chasm.sqlite` at `db_path`.
pub(super) fn spawn(
    db_path: PathBuf,
    global: Sender<GlobalMsg>,
    settings: Arc<crate::config::Settings>,
    state: Arc<UpstreamState>,
    rx: Receiver<UpstreamMsg>,
) {
    thread::spawn(move || {
        let db = match crate::db::open_reader(&db_path) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("chasmd: the check for new commits cannot open the database: {e}");
                return;
            }
        };
        let mut worker = Worker {
            settings,
            tools: Tools::inherit(),
            db,
            global,
            state,
            entries: HashMap::new(),
            paced_until: 0,
            logged: HashMap::new(),
        };
        loop {
            let msg = match worker.wake() {
                Some(at) => {
                    let wait = Duration::from_millis((at - system_ms()).max(0) as u64);
                    rx.recv_timeout(wait.min(MAX_WAIT))
                }
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match msg {
                Ok(msg) => worker.handle(msg),
                Err(RecvTimeoutError::Timeout) => {
                    let _ = worker.db.release_memory();
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Ok(msg) = rx.try_recv() {
                worker.handle(msg);
            }
            worker.check_due();
        }
    });
}

impl Worker {
    fn handle(&mut self, msg: UpstreamMsg) {
        match msg {
            UpstreamMsg::Moved { project, main } => {
                match self.entries.get_mut(&project) {
                    Some(e) if e.main == main => {}
                    Some(e) => {
                        e.main = main;
                        e.due_ms = 0;
                        e.failures = 0;
                    }
                    None => {
                        let entry = Entry {
                            main,
                            due_ms: 0,
                            tried_ms: 0,
                            failures: 0,
                            checked_ms: None,
                            of: None,
                            unlisted: false,
                        };
                        self.entries.insert(project.clone(), entry);
                    }
                }
                self.count(&project);
            }
            UpstreamMsg::Fetched(project) => {
                if let Some(e) = self.entries.get_mut(&project) {
                    e.failures = 0;
                    e.due_ms = system_ms() + ms(EVERY);
                    e.checked_ms = Some(system_ms());
                }
                self.count(&project);
            }
            UpstreamMsg::Listed => {
                let Ok(listed) = crate::sidebar::list(&self.db) else {
                    return;
                };
                for project in listed {
                    if let Some(e) = self.entries.get_mut(&project)
                        && e.unlisted
                    {
                        e.unlisted = false;
                        e.due_ms = 0;
                    }
                }
            }
            UpstreamMsg::Focused => {
                let now = system_ms();
                for e in self.entries.values_mut() {
                    if e.failures > 0 && now - e.tried_ms >= ms(RETRY) {
                        e.due_ms = 0;
                    }
                }
            }
        }
    }

    fn wake(&self) -> Option<i64> {
        let due = self.entries.values().map(|e| e.due_ms).min()?;
        Some(due.max(self.paced_until))
    }

    /// Looks at the due projects, the longest due first, up to the first
    /// one that is fetched.
    fn check_due(&mut self) {
        while self.wake().is_some_and(|at| at <= system_ms()) {
            let next = (self.entries.iter())
                .min_by(|a, b| (a.1.due_ms, &a.0.0).cmp(&(b.1.due_ms, &b.0.0)))
                .map(|(id, _)| id.clone());
            if next.is_none_or(|project| self.check(&project)) {
                return;
            }
        }
    }

    fn tools_of(&self, project: &ProjectId) -> Result<Tools, String> {
        let config = self.settings.config();
        pr::tools_of(&self.db, &config, &self.tools, project).map(|(_, tools)| tools)
    }

    /// What `project`'s main checkout tracks, as the refs are now.
    fn read(&self, project: &ProjectId) -> Result<Option<(String, Upstream)>, String> {
        let Some(main) = self.entries.get(project).map(|e| &e.main) else {
            return Ok(None);
        };
        let Some(branch) = &main.branch else {
            return Ok(None);
        };
        let tools = self.tools_of(project)?;
        let by = Instant::now() + COUNT;
        let found = upstream::upstream(&tools, &main.root, branch, by)?;
        Ok(found.map(|found| (branch.clone(), found)))
    }

    /// Counts `project`'s commits again and publishes them, if its remote
    /// answered the last check.
    fn count(&mut self, project: &ProjectId) {
        match self.read(project) {
            Ok(found) => self.show(project, found),
            Err(e) => self.log(project, &e),
        }
    }

    /// Publishes `found`, with its count if the remote answered when it was
    /// last asked for that branch.
    fn show(&mut self, project: &ProjectId, found: Option<(String, Upstream)>) {
        let Some(e) = self.entries.get_mut(project) else {
            return;
        };
        let of = found.as_ref().map(|(_, up)| up.of.clone());
        if e.of != of {
            e.of = of;
            e.checked_ms = None;
            e.due_ms = 0;
        }
        let known = e.failures == 0 && e.checked_ms.is_some();
        let row = found
            // Gone from the remote, it has nothing to update from.
            .filter(|(_, up)| !up.gone)
            .map(|(branch, up)| {
                let row = UpstreamRow {
                    name: up.of.name(),
                    behind: known.then_some(up.behind),
                    ahead: up.ahead,
                    failed: e.failures > 0,
                    checked_ms: e.checked_ms.filter(|_| e.failures > 0),
                };
                (branch, row)
            });
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let old = match &row {
            Some(row) => state.insert(project.clone(), row.clone()),
            None => state.remove(project),
        };
        drop(state);
        if old != row {
            let _ = self.global.send(GlobalMsg::Upstream(project.clone()));
        }
    }

    /// Asks `project`'s remote for new commits unless there is none to ask,
    /// and sets when it is due again; whether a remote was asked.
    fn check(&mut self, project: &ProjectId) -> bool {
        let now = system_ms();
        let listed = match crate::sidebar::list(&self.db) {
            Ok(listed) => listed.contains(project),
            Err(e) => {
                self.failed(project, &e.to_string());
                return false;
            }
        };
        let found = match self.read(project) {
            Ok(found) => found,
            Err(e) => {
                self.failed(project, &e);
                return false;
            }
        };
        let Some(e) = self.entries.get_mut(project) else {
            return false;
        };
        e.unlisted = !listed;
        if !listed {
            e.due_ms = now + ms(RELOOK);
            return false;
        }
        e.due_ms = now + ms(EVERY);
        let Some((_, up)) = found else {
            self.show(project, None);
            // `show` has a branch that stopped tracking looked at at once.
            if let Some(e) = self.entries.get_mut(project) {
                e.due_ms = now + ms(EVERY);
            }
            return false;
        };
        e.tried_ms = now;
        let (root, git_dir) = (e.main.root.clone(), e.main.git_dir.clone());
        let fetched = self.tools_of(project).and_then(|tools| {
            let mut ctx = StepCtx {
                tools: &tools,
                timeout: CHECK.limit,
                stop: &AtomicBool::new(false),
                on_line: &mut |_| {},
                on_progress: &mut |_| {},
                on_spawn: &mut |_| {},
            };
            let ask = Ask {
                fresh: pr::scaled(CHECK.fresh),
                ..CHECK
            };
            match fetch::refresh(&git_dir, &root, &up.of, ask, &mut ctx) {
                // Nothing there is nothing to be behind of.
                Err(e) if e.kind == FailKind::Missing => Ok(()),
                other => other.map_err(|e| e.message),
            }
        });
        self.paced_until = system_ms() + ms(PACE);
        match fetched {
            Ok(()) => {
                self.logged.remove(project);
                if let Some(e) = self.entries.get_mut(project) {
                    e.failures = 0;
                    e.of = Some(up.of);
                    e.checked_ms = Some(system_ms());
                    e.due_ms = system_ms() + ms(EVERY);
                }
                self.count(project);
            }
            Err(e) => self.failed(project, &e),
        }
        true
    }

    fn failed(&mut self, project: &ProjectId, error: &str) {
        self.log(project, error);
        if let Some(e) = self.entries.get_mut(project) {
            e.failures = e.failures.saturating_add(1);
            e.due_ms = system_ms() + pr::retry(e.failures).as_millis() as i64;
        }
        self.count(project);
    }

    fn log(&mut self, project: &ProjectId, error: &str) {
        if self.logged.get(project).is_none_or(|e| e != error) {
            eprintln!(
                "chasmd: cannot check project {} for new commits: {error}",
                project.0
            );
            self.logged.insert(project.clone(), error.to_owned());
        }
    }
}
