//! Each project's open issues and pull requests, read from GitHub with `gh`
//! on a thread of its own, one request at a time, so that answers can't race
//! each other and a slow one doesn't hold up [`super::pr`].
//!
//! The pull request thread hands over each project's repository as it reads
//! its refs. A project the sidebar lists and that isn't [`GithubLevel::Off`]
//! is read every [`EVERY`]; for another no `gh` runs. A fresh answer is
//! recorded ([`crate::github_inbox::record`]), kept in memory and published
//! on the project's row. A failed read keeps the last answer and is retried
//! with backoff. With no `gh`, or `gh` not signed in to a profile's account
//! on a host, the answers it can't give are forgotten and the reads wait,
//! which is not an error. An answer is also forgotten once what `gh` runs as
//! for its project changes.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use chasm_catalog::Tools;
use chasm_catalog::github::{GhError, Repo};
use chasm_catalog::inbox::{self, Inbox};
use chasm_core::clock::system_ms;
use chasm_model::config::GithubLevel;
use chasm_protocol::ProjectId;
use rusqlite::Connection;

use super::global::GlobalMsg;
use super::pr;
use crate::github_inbox;

/// What the inbox thread is told.
pub enum InboxMsg {
    /// `project`'s repository, as its refs were last read.
    Repo {
        project: ProjectId,
        repo: Option<Repo>,
    },
    /// Its level or profile changed: read now. `forget` drops what another
    /// account found.
    Changed { project: ProjectId, forget: bool },
    /// What the sidebar lists may have changed: a project listed since it
    /// was looked at is read now.
    Listed,
    /// Its popover opened.
    Opened(ProjectId),
    /// An app window became active: waits are compared with the clock again.
    Focused,
    /// The config changed.
    Reconfigured,
}

/// A project's repository on GitHub and what was read of it.
pub struct Known {
    pub repo: Repo,
    /// The last answer; `None` before one, and while `gh` can't answer.
    pub found: Option<Inbox>,
    /// `gh` is missing, or not signed in to the account its reads use.
    pub unavailable: bool,
}

/// Written by the inbox thread, read by the global actor and fetches.
pub type GithubState = Mutex<HashMap<ProjectId, Known>>;

/// The web URL of `project`'s repository on GitHub, as last read.
pub(crate) fn repo_url(state: &GithubState, project: &ProjectId) -> Option<String> {
    let state = state.lock().unwrap_or_else(PoisonError::into_inner);
    state.get(project).map(|k| k.repo.url())
}

/// Between two reads of a repository.
const EVERY: Duration = Duration::from_secs(5 * 60);
/// An opened popover reads again what wasn't tried for this long.
const STALE: Duration = Duration::from_secs(60);
/// Between two requests, for GitHub's limits on bursts of searches.
const PACE: Duration = Duration::from_secs(2);
/// How long no read runs once `gh` is missing or not signed in.
const PAUSE: Duration = Duration::from_secs(10 * 60);
/// When a project that isn't read is looked at again.
const RELOOK: Duration = Duration::from_secs(60);
/// The longest wait: the clock waited on stops while the machine sleeps.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// `d` in the schedule's time, as [`pr::scaled`] counts it, in milliseconds.
fn ms(d: Duration) -> i64 {
    pr::scaled(d).as_millis() as i64
}

/// A profile and a host.
type Account = (String, String);

/// What `gh` runs as for a project: its profile and environment.
#[derive(PartialEq)]
struct Credentials {
    profile: String,
    env: Vec<(OsString, OsString)>,
}

/// Wall-clock times, so that sleep counts towards the wait, read from the
/// system clock even while a demo holds its own still.
#[derive(Default)]
struct Entry {
    /// When `gh` was last run for it; 0 for never.
    tried_ms: i64,
    due_ms: i64,
    failures: u32,
    /// The level set for it, by itself or the config, when last looked at.
    set: Option<GithubLevel>,
    /// The sidebar didn't list it when last looked at.
    unlisted: bool,
    /// The account it waits for `gh` to be signed in to.
    waiting: Option<Account>,
    /// What its last read ran as, or would have; its answer is of this.
    used: Option<Credentials>,
}

struct Worker {
    settings: Arc<crate::config::Settings>,
    tools: Tools,
    gh: PathBuf,
    db: Connection,
    global: Sender<GlobalMsg>,
    state: Arc<GithubState>,
    entries: HashMap<ProjectId, Entry>,
    /// Nothing is read before this: `gh` is missing.
    missing_until: i64,
    signed_out: HashMap<Account, i64>,
    /// Nothing is read before this: requests are [`PACE`] apart.
    paced_until: i64,
    /// The last failure logged, so a repeated one isn't.
    logged: Option<String>,
}

/// Starts the inbox thread, which reads and writes `chasm.sqlite` at
/// `db_path` and takes the messages sent to `rx`.
pub(super) fn spawn(
    db_path: PathBuf,
    global: Sender<GlobalMsg>,
    settings: Arc<crate::config::Settings>,
    state: Arc<GithubState>,
    rx: Receiver<InboxMsg>,
) {
    thread::spawn(move || {
        let db = match crate::db::open(&db_path) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("chasmd: the inbox reader cannot open the database: {e}");
                return;
            }
        };
        let mut worker = Worker {
            settings,
            tools: Tools::inherit(),
            gh: pr::gh_bin(),
            db,
            global,
            state,
            entries: HashMap::new(),
            missing_until: 0,
            signed_out: HashMap::new(),
            paced_until: 0,
            logged: None,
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
            worker.read_due();
        }
    });
}

impl Worker {
    fn state(&self) -> MutexGuard<'_, HashMap<ProjectId, Known>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, project: &ProjectId) {
        let _ = self.global.send(GlobalMsg::Github(project.clone()));
    }

    /// Drops `project`'s answer and publishes that.
    fn drop_answer(&self, project: &ProjectId) {
        let had = self
            .state()
            .get_mut(project)
            .is_some_and(|k| k.found.take().is_some());
        if had {
            self.publish(project);
        }
    }

    /// Drops `project`'s answer as one `gh` can't give now, and publishes
    /// that.
    fn unavailable(&self, project: &ProjectId) {
        let changed = self.state().get_mut(project).is_some_and(|k| {
            let had = k.found.take().is_some();
            !std::mem::replace(&mut k.unavailable, true) || had
        });
        if changed {
            self.publish(project);
        }
    }

    fn credentials(&self, project: &ProjectId) -> Option<Credentials> {
        let config = self.settings.config();
        let (profile, tools) = pr::tools_of(&self.db, &config, &self.tools, project).ok()?;
        let mut env = tools.env;
        env.sort();
        Some(Credentials { profile, env })
    }

    /// The level set for `project`, by itself or the config.
    fn set_level(&self, project: &ProjectId) -> Result<Option<GithubLevel>, String> {
        let choice = github_inbox::choice(&self.db, project).map_err(|e| e.to_string())?;
        Ok(choice.or(self.settings.config().github.show_new))
    }

    fn handle(&mut self, msg: InboxMsg) {
        match msg {
            InboxMsg::Repo {
                project,
                repo: Some(repo),
            } => {
                let changed = {
                    let mut state = self.state();
                    let changed = state.get(&project).is_none_or(|k| k.repo != repo);
                    if changed {
                        let known = Known {
                            repo,
                            found: None,
                            unavailable: self.missing_until > system_ms(),
                        };
                        state.insert(project.clone(), known);
                    }
                    changed
                };
                if changed {
                    self.entries.insert(project.clone(), Entry::default());
                    self.publish(&project);
                }
            }
            InboxMsg::Repo {
                project,
                repo: None,
            } => {
                self.entries.remove(&project);
                if self.state().remove(&project).is_some() {
                    self.publish(&project);
                }
            }
            InboxMsg::Changed { project, forget } => {
                if forget {
                    self.drop_answer(&project);
                }
                let account = self.account(&project);
                if let Some(account) = account {
                    self.signed_out.remove(&account);
                }
                if let Some(e) = self.entries.get_mut(&project) {
                    e.due_ms = 0;
                    e.failures = 0;
                    e.waiting = None;
                }
            }
            InboxMsg::Listed => {
                let listed = match crate::sidebar::list(&self.db) {
                    Ok(listed) => listed,
                    Err(e) => return self.log(&e.to_string()),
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
            InboxMsg::Opened(project) => {
                let now = system_ms();
                if let Some(e) = self.entries.get_mut(&project)
                    && e.failures == 0
                    && now - e.tried_ms >= ms(STALE)
                {
                    e.due_ms = 0;
                }
            }
            InboxMsg::Focused => {}
            InboxMsg::Reconfigured => {
                self.forget_other_accounts();
                let changed: Vec<ProjectId> = (self.entries.iter())
                    .filter(|(id, e)| {
                        e.failures > 0 || self.set_level(id).is_ok_and(|set| set != e.set)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in changed {
                    if let Some(e) = self.entries.get_mut(&id) {
                        e.due_ms = 0;
                        e.failures = 0;
                    }
                }
            }
        }
    }

    /// Drops the answers of projects whose `gh` now runs as something else,
    /// and reads them at once.
    fn forget_other_accounts(&mut self) {
        let other: Vec<ProjectId> = (self.entries.iter())
            .filter(|(id, e)| e.used.is_some() && self.credentials(id) != e.used)
            .map(|(id, _)| id.clone())
            .collect();
        for id in other {
            self.drop_answer(&id);
            // A sign-out found of the old one says nothing of the new one.
            if let Some(account) = self.account(&id) {
                self.signed_out.remove(&account);
            }
            if let Some(e) = self.entries.get_mut(&id) {
                e.due_ms = 0;
                e.failures = 0;
                e.waiting = None;
                e.used = None;
            }
        }
    }

    /// The account `project`'s reads use now.
    fn account(&self, project: &ProjectId) -> Option<Account> {
        let host = self.state().get(project)?.repo.host.clone();
        let config = self.settings.config();
        let (profile, _) = pr::tools_of(&self.db, &config, &self.tools, project).ok()?;
        Some((profile, host))
    }

    /// When the next project is looked at.
    fn wake(&self) -> Option<i64> {
        let due = self.entries.values().map(|e| e.due_ms).min()?;
        Some(due.max(self.missing_until).max(self.paced_until))
    }

    /// Looks at the due projects, the longest due first, up to the first
    /// one `gh` runs for.
    fn read_due(&mut self) {
        loop {
            let now = system_ms();
            if self.wake().is_none_or(|at| at > now) {
                return;
            }
            let Some(project) = (self.entries.iter())
                .min_by(|a, b| (a.1.due_ms, &a.0.0).cmp(&(b.1.due_ms, &b.0.0)))
                .map(|(id, _)| id.clone())
            else {
                return;
            };
            if self.read(&project) {
                return;
            }
        }
    }

    /// Reads `project`'s inbox unless it isn't to be read, and sets when it
    /// is due again; whether `gh` ran.
    fn read(&mut self, project: &ProjectId) -> bool {
        let Some(repo) = self.state().get(project).map(|k| k.repo.clone()) else {
            self.entries.remove(project);
            return false;
        };
        let now = system_ms();
        let looked = self.set_level(project).and_then(|set| {
            let listed = crate::sidebar::list(&self.db).map_err(|e| e.to_string())?;
            Ok((set, listed.contains(project)))
        });
        let (set, listed) = match looked {
            Ok(looked) => looked,
            Err(e) => {
                self.failed(project, &e);
                return false;
            }
        };
        let entry = self.entries.entry(project.clone()).or_default();
        entry.set = set;
        entry.unlisted = !listed;
        if set == Some(GithubLevel::Off) || !listed {
            entry.due_ms = now + ms(RELOOK);
            if set == Some(GithubLevel::Off) {
                if let Err(e) = github_inbox::forget(&self.db, project) {
                    self.log(&e.to_string());
                }
                self.drop_answer(project);
            }
            return false;
        }
        let config = self.settings.config();
        let (profile, tools) = match pr::tools_of(&self.db, &config, &self.tools, project) {
            Ok(found) => found,
            Err(e) => {
                self.failed(project, &e);
                return false;
            }
        };
        let account = (profile, repo.host.clone());
        let used = self.credentials(project);
        let entry = self.entries.entry(project.clone()).or_default();
        entry.used = used;
        if let Some(&until) = self.signed_out.get(&account)
            && until > now
        {
            entry.due_ms = until;
            entry.waiting = Some(account);
            self.unavailable(project);
            return false;
        }
        entry.waiting = None;
        entry.tried_ms = now;
        let pace = pr::scaled(PACE);
        let answer = inbox::read(&tools, &self.gh, &repo, pr::GH_TIMEOUT, pace);
        self.paced_until = system_ms() + ms(PACE);
        // The config or the project's profile may have changed while `gh`
        // ran: what it said is of another account then.
        let used = self.credentials(project);
        if let Some(e) = self.entries.get_mut(project)
            && e.used != used
        {
            e.due_ms = 0;
            e.used = None;
            self.drop_answer(project);
            return true;
        }
        match answer {
            Ok(found) => self.answered(project, &repo, account, found),
            Err(GhError::Missing) => {
                self.missing_until = system_ms() + ms(PAUSE);
                let ids: Vec<ProjectId> = self.state().keys().cloned().collect();
                for id in ids {
                    self.unavailable(&id);
                }
            }
            Err(e @ GhError::Unauthenticated(_)) => {
                self.log(&e.to_string());
                let until = system_ms() + ms(PAUSE);
                self.signed_out.insert(account.clone(), until);
                // Only this profile's account on this host is signed out.
                let ids: Vec<ProjectId> = self.entries.keys().cloned().collect();
                for id in ids {
                    if self.account(&id).as_ref() != Some(&account) {
                        continue;
                    }
                    if let Some(e) = self.entries.get_mut(&id) {
                        e.due_ms = until;
                        e.waiting = Some(account.clone());
                    }
                    self.unavailable(&id);
                }
            }
            Err(e) => self.failed(project, &e.to_string()),
        }
        true
    }

    fn answered(&mut self, project: &ProjectId, repo: &Repo, account: Account, found: Inbox) {
        // The level may have changed while `gh` ran.
        let set = match self.set_level(project) {
            Ok(set) => set,
            Err(e) => return self.failed(project, &e),
        };
        let level = github_inbox::level(None, set, &repo.owner, &found.viewer);
        if let Some(known) = self.state().get_mut(project) {
            known.unavailable = false;
        }
        if level != GithubLevel::Off {
            if let Err(e) = github_inbox::record(&mut self.db, project, &repo.url(), &found, level)
            {
                return self.failed(project, &e.to_string());
            }
            if let Some(known) = self.state().get_mut(project) {
                known.found = Some(found);
            }
        }
        self.logged = None;
        if let Some(e) = self.entries.get_mut(project) {
            e.failures = 0;
            e.due_ms = system_ms() + ms(EVERY);
        }
        // Signed in again: the account's other projects are read now, not
        // when their pause ends.
        self.signed_out.remove(&account);
        for e in self.entries.values_mut() {
            if e.waiting.as_ref() == Some(&account) {
                e.waiting = None;
                e.due_ms = 0;
            }
        }
        self.publish(project);
    }

    /// A read of `project` failed: it keeps its answer and is retried with
    /// backoff.
    fn failed(&mut self, project: &ProjectId, error: &str) {
        self.log(error);
        if let Some(e) = self.entries.get_mut(project) {
            e.failures = e.failures.saturating_add(1);
            e.due_ms = system_ms() + pr::retry(e.failures).as_millis() as i64;
        }
    }

    fn log(&mut self, e: &str) {
        if self.logged.as_deref() != Some(e) {
            eprintln!("chasmd: no issues and pull requests from GitHub: {e}");
            self.logged = Some(e.to_owned());
        }
    }
}
