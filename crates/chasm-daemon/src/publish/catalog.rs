//! Projects and their worktrees, read from git off the global actor's
//! thread.
//!
//! A path given to the catalog, from `chasm ctl project add` or a session's
//! working directory, registers the git project containing it in the
//! `projects` table, and its row and worktrees go to the global actor. A
//! path in no repository is left alone, unless the load [opens](Load::open)
//! it: then the directory is registered as a [folder project](crate::folder),
//! and the home directory as the active profile's Home. A folder project
//! already registered at exactly the path is read without git, unless its
//! folder became a repository's main checkout since: it is that
//! repository's project from then on.
//!
//! A session's directory, or a path whose project the CLI asks for, is
//! loaded only if no worktree the catalog has listed holds it: it would
//! list the same worktrees again. A repository nested in that worktree is
//! loaded, as its own project. A waiting caller is told the project as last
//! listed.
//!
//! A project's disk may not answer, so its files and git are read on
//! another thread. A load that takes longer than [`PATIENCE`] is left to
//! finish there while later ones go on, and one that takes [`limit`] has
//! failed: what is published of the project stands, and it is tried again
//! every [`TRY_AGAIN`]. Its git is stopped then, but nothing waits for that,
//! and its path isn't read again before its thread is done.
//!
//! Worktree diff stats are read on a thread of their own after each load,
//! so a caller waiting on a load never waits on them. A project loaded again
//! before its stats are read has them read once, from the newer load. Each
//! load has a generation, given with its rows and its stats, so stats read
//! from a load older than the rows published are dropped. Its
//! worktrees then go to the [`pr`](super::pr) thread for their pull
//! requests.

use chasm_core::os::MetadataExt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use chasm_catalog::{Catalog, DiffRead, DiffRequest, Target, Tools, Worktree};
use chasm_core::clock::system_ms;
use chasm_protocol::{DiffStat, ProjectId, ProjectKind, ProjectRow, WorktreeRow};
use rusqlite::{Connection, OptionalExtension, params};

use super::global::{GlobalMsg, WorktreeDiffs};
use super::upstream::{Main, UpstreamMsg};
use crate::asks::{Aside, limit};
use crate::fs_watch::{Peek, RETRY, Stamp, Watches};

/// How long later loads wait for one.
const PATIENCE: Duration = Duration::from_millis(200);
/// How soon a project that didn't answer is read again.
const TRY_AGAIN: Duration = Duration::from_secs(15);

/// Time for reading one worktree's diff stat.
const DIFF_TIMEOUT: Duration = Duration::from_secs(2);

/// What a load came to: the project's row and worktrees, queued for the
/// global actor.
pub type Loaded = Result<(ProjectRow, Vec<WorktreeRow>), String>;

/// A path for the catalog thread to load.
pub struct Load {
    pub path: PathBuf,
    /// Told once the project's rows are queued for the global actor, or
    /// why the path's project couldn't be read.
    pub done: Option<Done>,
    /// Skipped if a worktree the catalog has listed holds the path; `done`
    /// is then told the project's id.
    pub unless_listed: bool,
    /// Registers the directory as a folder project if no repository holds
    /// it. Only an explicit open sets it: a session's directory never
    /// makes a folder project.
    pub open: bool,
    /// The registered project to read again, which names a Home of
    /// several at the same path.
    pub project: Option<ProjectId>,
    /// Optional custom display name to apply atomically before publishing the
    /// project row (used by `chasm ctl project add --name`).
    pub(crate) rename: Option<crate::project_name::ProjectName>,
}

/// Whom a load tells what it came to.
pub enum Done {
    Rows(Sender<Loaded>),
    Id(Sender<Result<ProjectId, String>>),
}

impl Done {
    fn send(self, loaded: Loaded) {
        // A caller that stopped waiting needs nothing.
        match self {
            Done::Rows(tx) => drop(tx.send(loaded)),
            Done::Id(tx) => drop(tx.send(loaded.map(|(row, _)| row.id))),
        }
    }
}

impl Load {
    pub fn path(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            done: None,
            unless_listed: false,
            open: false,
            project: None,
            rename: None,
        }
    }

    /// Registered project `id`, rooted at `root`, read again.
    pub fn project(id: ProjectId, root: impl Into<PathBuf>) -> Self {
        Self {
            project: Some(id),
            ..Self::path(root)
        }
    }

    /// The path's project, a folder project if no repository holds it,
    /// `done` told once it is loaded.
    pub fn opened(path: impl Into<PathBuf>, done: Sender<Loaded>) -> Self {
        Self {
            open: true,
            ..Self::waited(path, done)
        }
    }

    /// As [`Self::opened`], applying `rename` before publishing the row.
    pub(crate) fn opened_named(
        path: impl Into<PathBuf>,
        rename: Option<crate::project_name::ProjectName>,
        done: Sender<Loaded>,
    ) -> Self {
        Self {
            rename,
            ..Self::opened(path, done)
        }
    }

    /// The path's project, unless a worktree the catalog has listed holds
    /// the path.
    pub fn unless_listed(path: impl Into<PathBuf>) -> Self {
        Self {
            unless_listed: true,
            ..Self::path(path)
        }
    }

    /// The path's project, `done` told once it is loaded.
    pub fn waited(path: impl Into<PathBuf>, done: Sender<Loaded>) -> Self {
        Self {
            done: Some(Done::Rows(done)),
            ..Self::path(path)
        }
    }

    /// The path's project's id, at once if a worktree the catalog has
    /// listed holds the path, else once the project is loaded.
    pub fn known(path: impl Into<PathBuf>, done: Sender<Result<ProjectId, String>>) -> Self {
        Self {
            done: Some(Done::Id(done)),
            ..Self::unless_listed(path)
        }
    }
}

/// A project as the catalog last listed it.
#[derive(Clone)]
struct Listed {
    id: ProjectId,
    /// The number of the load that listed it.
    load: u64,
    /// Its worktrees' directories, but for those git can prune.
    paths: Vec<PathBuf>,
    root: PathBuf,
    held: Vec<chasm_protocol::FormerCheckout>,
    stamps: Vec<CheckoutStamp>,
}

#[derive(Clone, PartialEq)]
struct CheckoutStamp {
    available: bool,
    vacant: bool,
    loose_ref: bool,
    packed: Option<std::time::SystemTime>,
}

/// Git's HEAD watcher doesn't cover a former directory or a branch that
/// isn't checked out. These stamps only invalidate the catalog. Git still
/// decides which branches exist.
fn checkout_stamps(git: &Path, held: &[chasm_protocol::FormerCheckout]) -> Vec<CheckoutStamp> {
    if held.is_empty() {
        return vec![];
    }
    let packed = git
        .join("packed-refs")
        .metadata()
        .and_then(|m| m.modified())
        .ok();
    held.iter()
        .map(|f| {
            let dir = Path::new(&f.path);
            let available = dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                && chasm_core::os::canonicalize(dir).is_ok_and(|p| p == dir);
            CheckoutStamp {
                available,
                vacant: !available && chasm_worktree::create::vacant(dir),
                loose_ref: f
                    .branch
                    .as_ref()
                    .is_some_and(|b| git.join("refs/heads").join(b).is_file()),
                packed,
            }
        })
        .collect()
}

/// The newest snapshot of a worktree removed from `former`'s path whose
/// restore puts it back at that path, by its ref. `snapshots` holds the
/// project's snapshots once read.
fn restorable(
    tools: &Tools,
    project: &chasm_catalog::Project,
    snapshots: &mut Option<Vec<chasm_worktree::snapshot::Snapshot>>,
    former: &chasm_protocol::FormerCheckout,
) -> Option<String> {
    let snapshots = snapshots.get_or_insert_with(|| {
        chasm_worktree::snapshot::list(tools, &project.root).unwrap_or_else(|e| {
            eprintln!("chasmd: listing removed worktrees: {e}");
            Vec::new()
        })
    });
    // Newest first.
    let newest = snapshots
        .iter()
        .find(|s| s.path == Path::new(&former.path))?;
    let plan = chasm_worktree::snapshot::restore_plan(tools, project, newest).ok()?;
    (plan.path == Path::new(&former.path)).then(|| newest.reference.clone())
}

/// The projects listed, by common git dir, shared with the loads that look
/// a path up in them.
type AllListed = Arc<HashMap<PathBuf, Listed>>;

/// What a load read.
enum Read {
    /// A worktree of this project, listed before, holds the path.
    Known(ProjectId),
    /// A folder project: no git to watch, diff or ask about pull requests.
    Folder(Box<ProjectRow>, Vec<WorktreeRow>),
    Git(Box<GitRead>),
}

/// A git project, and what its disk says of it.
struct GitRead {
    row: ProjectRow,
    worktrees: Vec<WorktreeRow>,
    catalog: Catalog,
    /// When git was asked for the worktrees.
    listed_ms: i64,
    /// The checkouts there, the main one first.
    present: Vec<PathBuf>,
    held: Vec<chasm_protocol::FormerCheckout>,
    stamps: Vec<CheckoutStamp>,
    watch: super::trees::Project,
}

/// What a job of the catalog's comes to.
enum Outcome {
    /// A load, and the connection it used.
    Read(Option<Connection>, Result<Read, String>),
    /// The stamps of a project's former checkouts, by its common git dir.
    Stamps(
        PathBuf,
        Vec<chasm_protocol::FormerCheckout>,
        Vec<CheckoutStamp>,
    ),
    Checked,
}

/// A load that takes long.
struct Slow {
    /// Its number, and its job's.
    number: u64,
    job: u64,
    path: PathBuf,
    /// When it has failed.
    until: Instant,
    /// It, and later loads of its path; none once it failed.
    loads: Vec<Load>,
}

impl Slow {
    fn failed(&self) -> bool {
        self.loads.is_empty()
    }
}

/// What reads a load's path, on a thread that may get stuck.
struct Reader {
    db_path: PathBuf,
    db: Option<Connection>,
    tools: Tools,
    config: Arc<chasm_config::Config>,
    /// Given if the load is skipped for a path these hold.
    listed: Option<AllListed>,
    path: PathBuf,
    open: bool,
    project: Option<ProjectId>,
    deadline: Instant,
}

impl Reader {
    fn run(mut self) -> Outcome {
        let read = self.read();
        Outcome::Read(self.db, read)
    }

    fn read(&mut self) -> Result<Read, String> {
        if let Some(listed) = &self.listed
            && let Some(id) = listing(listed, &self.path)
        {
            return Ok(Read::Known(id.clone()));
        }
        let db = match &mut self.db {
            Some(db) => db,
            none => none.insert(crate::db::open(&self.db_path).map_err(|e| e.to_string())?),
        };
        // Before git lists the worktrees.
        let listed_ms = system_ms();
        let (mut row, worktrees, catalog) = register(
            db,
            &self.tools,
            &self.path,
            self.open,
            self.project.as_ref(),
            &self.config,
            self.deadline,
        )?;
        let Some(catalog) = catalog else {
            return Ok(Read::Folder(Box::new(row), worktrees));
        };
        let tools = &self.tools;
        let present: Vec<PathBuf> = (catalog.worktrees.iter().enumerate())
            .filter(|&(i, w)| checked_out(i, w))
            .map(|(_, w)| w.path.clone())
            .collect();
        let held = held_checkouts(db, &row.id, &present).unwrap_or_else(|e| {
            eprintln!("chasmd: reading former checkouts: {e}");
            Vec::new()
        });
        let stamps = checkout_stamps(&catalog.project.git_dir, &held);
        row.former.clone_from(&held);
        let mut branches = None;
        let mut snapshots = None;
        for (f, stamp) in row.former.iter_mut().zip(&stamps) {
            f.available = stamp.available;
            f.can_recreate = stamp.vacant
                && f.branch.as_ref().is_some_and(|b| {
                    !catalog
                        .worktrees
                        .iter()
                        .any(|w| w.path == Path::new(&f.path) || w.branch_name() == Some(b))
                        && branches
                            .get_or_insert_with(|| {
                                chasm_worktree::list::branches(tools, &catalog.project)
                                    .unwrap_or_default()
                            })
                            .contains(b)
                });
            if stamp.vacant && !f.can_recreate {
                f.snapshot = restorable(tools, &catalog.project, &mut snapshots, f);
            }
        }
        // The first is the main checkout, which stays.
        let linked = present.iter().skip(1).cloned().collect();
        let watch =
            super::trees::Project::read(&catalog.project.git_dir, &catalog.project.root, linked);
        Ok(Read::Git(Box::new(GitRead {
            row,
            worktrees,
            catalog,
            listed_ms,
            present,
            held,
            stamps,
            watch,
        })))
    }
}

/// The global actor has stopped.
struct Stopped;

/// The catalog thread's state.
struct Projects {
    db: Connection,
    db_path: PathBuf,
    /// Connections for [`Reader`]s: one stuck keeps its own.
    spare: Option<Connection>,
    tools: Tools,
    settings: Arc<crate::config::Settings>,
    global: Sender<GlobalMsg>,
    prs: Sender<super::pr::PrMsg>,
    diffs: Sender<DiffMsg>,
    images: Sender<super::images::Checkout>,
    trees: super::trees::Trees,
    listed: AllListed,
    aside: Aside<Outcome>,
    slow: Vec<Slow>,
    /// Loads to go before those not received yet.
    next: VecDeque<Load>,
    /// Loads of directories nobody waits for that a slow load may list.
    after_slow: Vec<Load>,
    /// When to read the paths that didn't answer again.
    again: HashMap<PathBuf, Instant>,
    unanswered: crate::failures::Failures,
    /// Projects whose former checkouts are being looked at, by job.
    stamping: HashMap<u64, PathBuf>,
    /// The number of the last load.
    loads: u64,
    generation: u64,
}

impl Projects {
    fn run(&mut self, rx: &Receiver<Load>) -> Result<(), Stopped> {
        const INTERVAL: Duration = Duration::from_secs(3);
        let mut checked = Instant::now();
        let mut version = None;
        loop {
            if !self.listed.is_empty() && checked.elapsed() >= INTERVAL {
                let current = (self.db)
                    .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                    .ok();
                self.refresh_former(current.is_none() || version != current);
                version = current;
                checked = Instant::now();
            }
            for (job, done) in self.aside.late() {
                self.late(job, done)?;
            }
            self.give_up()?;
            if !self.slow.iter().any(|s| !s.failed()) {
                self.next.extend(self.after_slow.drain(..));
            }
            if let Some(load) = self.next.pop_front() {
                self.start(load)?;
                continue;
            }
            let received = if self.slow.iter().any(|s| !s.failed()) {
                // One that finishes late is looked for often.
                rx.recv_timeout(Duration::from_millis(20))
            } else if self.listed.is_empty() && self.again.is_empty() {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                let now = Instant::now();
                let former_wait = if self.listed.is_empty() {
                    None
                } else {
                    Some(INTERVAL.saturating_sub(checked.elapsed()))
                };
                let retry_wait = self
                    .again
                    .values()
                    .min()
                    .map(|at| at.saturating_duration_since(now));
                let wait = [former_wait, retry_wait]
                    .into_iter()
                    .flatten()
                    .min()
                    .unwrap_or(INTERVAL);
                rx.recv_timeout(wait)
            };
            match received {
                Ok(load) => self.next.push_back(load),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Stopped),
            }
        }
    }

    /// Reads `load`'s path, for [`PATIENCE`] before later loads go on.
    fn start(&mut self, load: Load) -> Result<(), Stopped> {
        if let Some(slow) = self.slow.iter_mut().find(|s| s.path == load.path) {
            if slow.failed() {
                return self.unanswered(load);
            }
            slow.loads.push(load);
            return Ok(());
        }
        if load.unless_listed && load.done.is_none() && !self.slow.iter().all(Slow::failed) {
            self.after_slow.push(load);
            return Ok(());
        }
        self.loads += 1;
        let number = self.loads;
        let until = Instant::now() + limit();
        let reader = Reader {
            db_path: self.db_path.clone(),
            db: self.spare.take(),
            tools: self.tools.clone(),
            config: self.settings.config(),
            listed: load.unless_listed.then(|| self.listed.clone()),
            path: load.path.clone(),
            open: load.open,
            project: load.project.clone(),
            deadline: until,
        };
        match self.aside.run(PATIENCE, move || reader.run()) {
            Ok(done) => self.read(number, load, done),
            Err(job) => {
                self.slow.push(Slow {
                    number,
                    job,
                    path: load.path.clone(),
                    until,
                    loads: vec![load],
                });
                Ok(())
            }
        }
    }

    fn read(&mut self, number: u64, load: Load, done: Outcome) -> Result<(), Stopped> {
        let Outcome::Read(db, read) = done else {
            return Ok(());
        };
        self.spare = self.spare.take().or(db);
        self.finish(number, load, read)
    }

    /// What a job left behind came to.
    fn late(&mut self, job: u64, done: Outcome) -> Result<(), Stopped> {
        if let Outcome::Stamps(git, held, stamps) = done {
            self.stamping.remove(&job);
            self.stamped(&git, &held, stamps);
            return Ok(());
        }
        let Some(at) = self.slow.iter().position(|s| s.job == job) else {
            return Ok(());
        };
        let slow = self.slow.remove(at);
        // Git was stopped, which this may hear of before the time is up.
        if matches!(done, Outcome::Read(_, Err(_))) && Instant::now() >= slow.until {
            for load in slow.loads {
                self.unanswered(load)?;
            }
            return Ok(());
        }
        let mut loads = slow.loads.into_iter();
        if let Some(load) = loads.next() {
            self.read(slow.number, load, done)?;
            for load in loads.rev() {
                self.next.push_front(load);
            }
            return Ok(());
        }
        // It failed, and whoever waited was told so. It counts all the same
        // if it could be read after all.
        match done {
            Outcome::Read(_, Ok(Read::Known(_))) => {
                self.again.remove(&slow.path);
                Ok(())
            }
            Outcome::Read(_, Ok(_)) => self.read(slow.number, Load::path(slow.path), done),
            _ => Ok(()),
        }
    }

    /// Fails the loads that had their time, and starts again those that
    /// failed a while ago.
    fn give_up(&mut self) -> Result<(), Stopped> {
        let now = Instant::now();
        let mut failed = Vec::new();
        for slow in &mut self.slow {
            if now >= slow.until {
                failed.append(&mut slow.loads);
            }
        }
        for load in failed {
            self.unanswered(load)?;
        }
        let due = |at: &mut Instant| now >= *at;
        let due: Vec<_> = self.again.extract_if(|_, at| due(at)).collect();
        for (path, _) in due {
            self.next.push_back(Load::path(path));
        }
        Ok(())
    }

    /// `load`'s path didn't answer in time.
    fn unanswered(&mut self, load: Load) -> Result<(), Stopped> {
        let why = crate::listing::silent(&load.path);
        let key = load.path.to_string_lossy();
        if self.unanswered.is_news(&key, &why) {
            eprintln!("chasmd: cannot read a project: {why}");
        }
        // One being added isn't once its user was told it can't be.
        if !load.open {
            self.again.insert(load.path, Instant::now() + TRY_AGAIN);
        }
        if let Some(id) = load.project {
            self.send(GlobalMsg::Unreadable(id))?;
        }
        if let Some(done) = load.done {
            done.send(Err(why));
        }
        Ok(())
    }

    fn send(&self, msg: GlobalMsg) -> Result<(), Stopped> {
        self.global.send(msg).map_err(|_| Stopped)
    }

    /// Publishes what load `number` read.
    fn finish(
        &mut self,
        number: u64,
        load: Load,
        read: Result<Read, String>,
    ) -> Result<(), Stopped> {
        self.again.remove(&load.path);
        self.unanswered.clear(&load.path.to_string_lossy());
        if let Ok(Read::Git(git)) = &read
            && (self.listed.get(&git.catalog.project.git_dir)).is_some_and(|l| l.load > number)
        {
            // A later load, by another path, was faster: its rows stand.
            if load.done.is_some() {
                self.next.push_front(load);
            }
            return Ok(());
        }
        let Load {
            done,
            project,
            rename,
            ..
        } = load;
        let loaded = match read {
            Ok(Read::Known(id)) => {
                if let Some(Done::Id(done)) = done {
                    let _ = done.send(Ok(id));
                }
                return Ok(());
            }
            Ok(Read::Folder(mut row, worktrees)) => match self.rename(&mut row, rename) {
                Ok(()) => {
                    self.generation += 1;
                    self.send(GlobalMsg::Project {
                        row: (*row).clone(),
                        worktrees: worktrees.clone(),
                        generation: self.generation,
                    })?;
                    Ok((*row, worktrees))
                }
                Err(e) => Err(e),
            },
            Ok(Read::Git(mut git)) => match self.rename(&mut git.row, rename) {
                Ok(()) => Ok(self.publish(number, *git)?),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        };
        // Its folder may also be another project's by now.
        if let Some(id) = project
            && !loaded.as_ref().is_ok_and(|(row, _)| row.id == id)
        {
            self.send(GlobalMsg::Unreadable(id))?;
        }
        if let Some(done) = done {
            done.send(loaded);
        }
        Ok(())
    }

    fn rename(
        &self,
        row: &mut ProjectRow,
        rename: Option<crate::project_name::ProjectName>,
    ) -> Result<(), String> {
        let Some(rename) = rename else {
            return Ok(());
        };
        match crate::project_name::set_in_tx(&self.db, &row.id, &rename) {
            Ok(Ok(updated)) => {
                row.renamed = updated.renamed;
                Ok(())
            }
            Ok(Err(chasm_protocol::Rejection::Unsupported {})) => {
                Err("Home can't be renamed".into())
            }
            Ok(Err(other)) => Err(format!("cannot rename project: {other:?}")),
            Err(e) => Err(e.to_string()),
        }
    }

    fn publish(
        &mut self,
        number: u64,
        git: GitRead,
    ) -> Result<(ProjectRow, Vec<WorktreeRow>), Stopped> {
        let GitRead {
            row,
            worktrees,
            catalog,
            listed_ms,
            present,
            held,
            stamps,
            watch,
        } = git;
        self.generation += 1;
        let generation = self.generation;
        if let Err(e) = remember_branches(&self.db, &row.id, &worktrees) {
            eprintln!("chasmd: recording checkout branches: {e}");
        }
        let registered: Vec<&Path> = (catalog.worktrees.iter())
            .map(|w| w.path.as_path())
            .collect();
        if let Err(e) =
            crate::github_inbox::prune_issue_links(&self.db, &row.id, &registered, listed_ms)
        {
            eprintln!("chasmd: forgetting removed worktrees' issues: {e}");
        }
        let known = Listed {
            id: row.id.clone(),
            load: number,
            paths: present,
            root: catalog.project.root.clone(),
            held,
            stamps,
        };
        Arc::make_mut(&mut self.listed).insert(catalog.project.git_dir.clone(), known);
        let registered = catalog.worktrees.len().saturating_sub(1);
        if let Some(check) = (self.trees).watch(&catalog.project.git_dir, watch, registered) {
            let _ = self.aside.run(PATIENCE, move || {
                check();
                Outcome::Checked
            });
        }
        self.send(GlobalMsg::Project {
            row: row.clone(),
            worktrees: worktrees.clone(),
            generation,
        })?;
        // After the rows, so their stats and pull requests find them.
        let _ = self.prs.send(super::pr::PrMsg::Worktrees {
            project: row.id.clone(),
            root: catalog.project.root.clone(),
            git_dir: catalog.project.git_dir.clone(),
            worktrees: worktrees
                .iter()
                .map(|w| (w.path.clone(), w.branch.clone()))
                .collect(),
        });
        let _ = self.images.send(super::images::Checkout {
            project: row.id.clone(),
            name: row.name.clone(),
            root: catalog.project.root.clone(),
            head: worktrees
                .iter()
                .find(|w| w.main)
                .and_then(|w| w.head.clone()),
        });
        let _ = self
            .diffs
            .send(DiffMsg::Load(row.id.clone(), generation, catalog));
        Ok((row, worktrees))
    }

    /// Has the projects whose former checkouts changed read again.
    /// `changed` if the database may hold others than it did.
    fn refresh_former(&mut self, changed: bool) {
        let mut look = Vec::new();
        for (git, project) in self.listed.iter() {
            let held = match changed {
                true => held_checkouts(&self.db, &project.id, &project.paths)
                    .inspect_err(|e| eprintln!("chasmd: reading checkout origins: {e}"))
                    .ok(),
                false => None,
            };
            let held = held.unwrap_or_else(|| project.held.clone());
            if held != project.held || !held.is_empty() {
                look.push((git.clone(), held));
            }
        }
        let busy: HashSet<PathBuf> = self.stamping.values().cloned().collect();
        for (git, held) in look.into_iter().filter(|(git, _)| !busy.contains(git)) {
            let of = git.clone();
            let job = move || {
                let stamps = checkout_stamps(&of, &held);
                Outcome::Stamps(of, held, stamps)
            };
            match self.aside.run(PATIENCE, job) {
                Ok(Outcome::Stamps(git, held, stamps)) => self.stamped(&git, &held, stamps),
                Ok(_) => {}
                Err(job) => {
                    self.stamping.insert(job, git);
                }
            }
        }
    }

    /// The former checkouts of the project at `git`, `held`, are as
    /// `stamps` say.
    fn stamped(
        &mut self,
        git: &Path,
        held: &[chasm_protocol::FormerCheckout],
        stamps: Vec<CheckoutStamp>,
    ) {
        let same = |p: &Listed| p.held == held && p.stamps == stamps;
        if self.listed.get(git).is_none_or(same) {
            return;
        }
        let listed = Arc::make_mut(&mut self.listed);
        let project = listed.get_mut(git).expect("listed");
        project.held = held.to_vec();
        project.stamps = stamps;
        let _ = (self.global).send(GlobalMsg::Reload(project.root.clone()));
    }
}

/// Starts the catalog thread, which reads `chasm.sqlite` at `db_path`.
/// Paths are loaded in order but for the slow ones, and a load's rows are
/// never overtaken by an earlier one's.
pub(crate) fn spawn(
    db_path: PathBuf,
    global: Sender<GlobalMsg>,
    prs: Sender<super::pr::PrMsg>,
    upstreams: Sender<UpstreamMsg>,
    settings: Arc<crate::config::Settings>,
    watches: Arc<Watches>,
    rx: Receiver<Load>,
) {
    thread::spawn(move || {
        let db = match crate::db::open(&db_path) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("chasmd: the project catalog cannot open the database: {e}");
                for id in rx.into_iter().filter_map(|load| load.project) {
                    let _ = global.send(GlobalMsg::Unreadable(id));
                }
                return;
            }
        };
        let tools = Tools::inherit();
        let mut projects = Projects {
            db,
            db_path,
            spare: None,
            diffs: spawn_diffs(
                tools.clone(),
                settings.clone(),
                watches,
                global.clone(),
                upstreams,
            ),
            images: super::images::spawn(tools.clone(), global.clone()),
            trees: super::trees::Trees::new(global.clone()),
            tools,
            settings,
            global,
            prs,
            listed: Arc::default(),
            aside: Aside::new("chasmd-catalog"),
            slow: Vec::new(),
            next: VecDeque::new(),
            after_slow: Vec::new(),
            again: HashMap::new(),
            unanswered: Default::default(),
            stamping: HashMap::new(),
            loads: 0,
            generation: 0,
        };
        hold_loads();
        let _ = projects.run(&rx);
    });
}

/// Loads nothing while the file `CHASM_TEST_CATALOG_HOLD` names exists, for
/// a test to see what is said of projects before any is read. Debug builds
/// only.
fn hold_loads() {
    if cfg!(debug_assertions)
        && let Some(hold) = std::env::var_os("CHASM_TEST_CATALOG_HOLD")
    {
        while Path::new(&hold).exists() {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The id of the `listed` project whose worktree holds `path`, a file by
/// its directory as [`Catalog::load`] resolves it: the deepest worktree
/// that still checks out that project's repository, if no repository is
/// nested between it and `path`.
fn listing<'a>(listed: &'a HashMap<PathBuf, Listed>, path: &Path) -> Option<&'a ProjectId> {
    let dir = if path.is_dir() { path } else { path.parent()? };
    let path = chasm_core::os::canonicalize(dir).ok()?;
    let (id, worktree) = listed
        .iter()
        .flat_map(|(git_dir, known)| known.paths.iter().map(move |w| (git_dir, known, w)))
        .filter(|(git_dir, _, w)| path.starts_with(w) && checks_out(w, git_dir))
        .map(|(_, known, w)| (&known.id, w))
        .max_by_key(|(_, w)| w.components().count())?;
    let held = path
        .ancestors()
        .take_while(|dir| dir != worktree)
        .all(|dir| dir.join(".git").symlink_metadata().is_err());
    held.then_some(id)
}

/// Whether `worktree` is a checkout of the repository at `git_dir`: its
/// `.git` is that directory, or a `gitdir:` file pointing into it.
pub(crate) fn checks_out(worktree: &Path, git_dir: &Path) -> bool {
    let dot_git = worktree.join(".git");
    let target = match std::fs::read_to_string(&dot_git) {
        Ok(text) => match text.strip_prefix("gitdir:") {
            Some(to) => worktree.join(to.trim()),
            None => return false,
        },
        // A directory, or nothing, which canonicalize turns away.
        Err(_) => dot_git,
    };
    chasm_core::os::canonicalize(target).is_ok_and(|t| t.starts_with(git_dir))
}

/// Fallback interval for checking external config files outside watched
/// roots and sweeping expired watches when idle.
const EXTERNAL_POLL: Duration = Duration::from_secs(30);
/// The least time between two reads of a project's diff stats while its
/// files keep changing.
const REREAD: Duration = Duration::from_millis(600);

enum DiffMsg {
    Load(ProjectId, u64, Catalog),
    WatchChanged,
}

/// A loaded project the diff thread follows.
struct Followed {
    project: ProjectId,
    generation: u64,
    catalog: Catalog,
    previous: Option<Snapshot>,
    fresh: bool,
    cache: Vec<Checkout>,
    read_at: Instant,
    retry: Option<Instant>,
    needs_reload: bool,
    /// A watch event arrived while throttled by [`REREAD`].
    pending_watch: bool,
}

#[derive(Default)]
struct Checkout {
    scope_link: Option<(ConfigStamp, PathBuf)>,
    reload: Option<Reload>,
    basis: Option<chasm_catalog::DiffBasis>,
    target: Option<Target>,
    retry_stat: bool,
    retry_target: bool,
    /// This checkout's HEAD, branch, or resolved target branch changed on a
    /// catalog reload and needs to be re-measured.
    dirty: bool,
}

struct Reload {
    oid: Vec<u8>,
    branch: String,
    after: Instant,
}

#[derive(PartialEq)]
struct Snapshot {
    stamps: Vec<Option<Stamp>>,
    configs: Vec<ConfigStamp>,
}

#[derive(Clone, PartialEq)]
struct ConfigStamp {
    path: PathBuf,
    modified: Option<std::time::SystemTime>,
    identity: Option<(u64, u64, i64, i64)>,
}

impl ConfigStamp {
    fn new(path: PathBuf, meta: Option<std::fs::Metadata>) -> Self {
        Self {
            path,
            modified: meta.as_ref().and_then(|m| m.modified().ok()),
            identity: meta.map(|m| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())),
        }
    }
}

impl Checkout {
    /// Cache only the .git link. The saved scope can appear, change or
    /// disappear outside the watched tree, even when the link is unchanged.
    fn nested_config_dir(&mut self, root: &Path) -> Option<PathBuf> {
        let git = root.join(".git");
        let meta = git.symlink_metadata().ok().filter(|m| m.is_file())?;
        let stamp = ConfigStamp::new(git, Some(meta));
        if self
            .scope_link
            .as_ref()
            .is_none_or(|(old, _)| *old != stamp)
        {
            self.scope_link = chasm_worktree::config::metadata(root).map(|path| (stamp, path));
        }
        let (_, path) = self.scope_link.as_ref()?;
        chasm_worktree::config::scope_at(root, path)
            .ok()
            .flatten()
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(|rel| root.join(rel))
    }
}

/// Whether any config file present in `old` changed in `new`, or a newly
/// added path in `new` actually exists on disk.
fn configs_changed(old: &[ConfigStamp], new: &[ConfigStamp]) -> bool {
    if old == new {
        return false;
    }
    let old_map: HashMap<&Path, &ConfigStamp> = old.iter().map(|c| (c.path.as_path(), c)).collect();
    for c in new {
        match old_map.get(c.path.as_path()) {
            Some(prev) if *prev != c => return true,
            None if c.identity.is_some() => return true,
            _ => {}
        }
    }
    false
}

/// Whether a worktree has a live checkout whose diff stats are tracked.
fn trackable(worktree: &Worktree) -> bool {
    !worktree.bare && worktree.prunable.is_none()
}

/// Local branch names (`refs/heads/<name>`) that `worktree` depends on.
/// `None` leaves the watch unscoped so all `refs/heads/*` changes apply.
fn branch_scope(
    is_main: bool,
    worktree: &Worktree,
    target: Option<&Target>,
    retry_target: bool,
) -> Option<HashSet<String>> {
    if retry_target {
        return None;
    }
    let mut branches = HashSet::new();
    if let Some(branch) = worktree.branch_name() {
        branches.insert(branch.to_owned());
    }
    if is_main {
        return Some(branches);
    }
    let target = target?;
    branches.insert(target.branch().to_owned());
    Some(branches)
}

impl Snapshot {
    fn heads_changed(&self, old: &Self) -> bool {
        self.stamps
            .iter()
            .zip(&old.stamps)
            .any(|(new, old)| matches!((new, old), (Some(new), Some(old)) if new.heads > old.heads))
    }

    fn collect_configs(catalog: &Catalog, cache: &mut [Checkout]) -> Vec<ConfigStamp> {
        catalog
            .worktrees
            .iter()
            .zip(cache)
            .flat_map(|(w, cached)| {
                let nested = cached.nested_config_dir(&w.path);
                std::iter::once(w.path.clone()).chain(nested)
            })
            .map(|dir| dir.join(chasm_worktree::config::PROJECT_FILE))
            .map(|path| {
                let meta = path.metadata().ok();
                ConfigStamp::new(path, meta)
            })
            .collect()
    }

    /// Samples stamps actively (registering watches for checkouts that need
    /// them). Used on initial load, dirty checkouts after reload, or retry.
    fn take(
        catalog: &Catalog,
        cache: &mut [Checkout],
        tools: &Tools,
        watches: &Arc<Watches>,
        previous: Option<&Self>,
    ) -> Self {
        let configs = Self::collect_configs(catalog, cache);
        // A linked checkout's Changes panel may have cached a patch
        // using a config outside its watch. Wake it before sampling stamps.
        let config_changed = previous.is_some_and(|old| configs_changed(&old.configs, &configs));
        let stamps = watches.diff_stamps(
            tools,
            catalog.worktrees.iter().map(|w| {
                if !trackable(w) {
                    return None;
                }
                if config_changed {
                    watches.changed(&w.path);
                }
                Some(w.path.as_path())
            }),
        );
        Self { stamps, configs }
    }

    /// Passively checks current stamps without statting worktree directories
    /// or resetting watcher [`LINGER`] timers. Dormant (expired) watches keep
    /// their previous stamp so they don't trigger retries or re-diffs.
    fn take_passive(
        catalog: &Catalog,
        cache: &mut [Checkout],
        watches: &Arc<Watches>,
        previous: Option<&Self>,
        check_configs: bool,
    ) -> Self {
        let configs = match previous {
            Some(prev) if !check_configs => prev.configs.clone(),
            _ => Self::collect_configs(catalog, cache),
        };
        let config_changed = previous.is_some_and(|old| configs_changed(&old.configs, &configs));
        if config_changed {
            for w in &catalog.worktrees {
                if trackable(w) {
                    watches.changed(&w.path);
                }
            }
        }
        let peeks = watches.peek_stamps(catalog.worktrees.iter().map(|w| {
            if trackable(w) {
                Some(w.path.as_path())
            } else {
                None
            }
        }));
        let stamps = peeks
            .into_iter()
            .enumerate()
            .map(|(i, peek)| match peek {
                None | Some(Peek::Failed) => None,
                Some(Peek::Watched(stamp)) => Some(stamp),
                Some(Peek::Dormant) => {
                    previous.and_then(|old| old.stamps.get(i).copied().flatten())
                }
            })
            .collect();
        Self { stamps, configs }
    }
}

impl Followed {
    fn has_dirty(&self) -> bool {
        self.catalog
            .worktrees
            .iter()
            .zip(&self.cache)
            .any(|(w, c)| trackable(w) && c.dirty)
    }

    #[cfg(test)]
    fn due(&mut self, tools: &Tools, watches: &Arc<Watches>) -> Option<Snapshot> {
        self.due_checked(tools, watches, true, true)
    }

    fn due_checked(
        &mut self,
        tools: &Tools,
        watches: &Arc<Watches>,
        check_configs: bool,
        allow_active: bool,
    ) -> Option<Snapshot> {
        let immediate = self.fresh || self.has_dirty();
        if !immediate && self.read_at.elapsed() < REREAD {
            self.pending_watch = true;
            return None;
        }
        self.pending_watch = false;
        let retry = self.retry.is_some_and(|at| Instant::now() >= at);
        if retry {
            // A failed target lookup can recover without a filesystem event.
            for (tree, cached) in self.catalog.worktrees.iter().zip(&self.cache) {
                if cached.retry_target {
                    watches.target_retry(&tree.path);
                }
            }
        }
        let has_missing = self.previous.as_ref().is_some_and(|old| {
            self.catalog
                .worktrees
                .iter()
                .zip(&old.stamps)
                .any(|(w, s)| trackable(w) && s.is_none())
        });
        let needs_active =
            self.fresh || (allow_active && (self.has_dirty() || retry || has_missing));
        let snapshot = if needs_active {
            // Register watches only for checkouts that are fresh, dirty, or
            // missing; read already-settled ones passively so their LINGER
            // timers aren't reset.
            if self.fresh || self.previous.is_none() {
                Snapshot::take(
                    &self.catalog,
                    &mut self.cache,
                    tools,
                    watches,
                    self.previous.as_ref(),
                )
            } else {
                let configs = match self.previous.as_ref() {
                    Some(prev) if !(check_configs || self.has_dirty() || retry) => {
                        prev.configs.clone()
                    }
                    _ => Snapshot::collect_configs(&self.catalog, &mut self.cache),
                };
                let config_changed = self
                    .previous
                    .as_ref()
                    .is_some_and(|old| configs_changed(&old.configs, &configs));
                let mut stamps = Snapshot::take_passive(
                    &self.catalog,
                    &mut self.cache,
                    watches,
                    self.previous.as_ref(),
                    false,
                )
                .stamps;
                let active_indices: Vec<usize> = self
                    .catalog
                    .worktrees
                    .iter()
                    .zip(&self.cache)
                    .enumerate()
                    .filter(|(i, (w, c))| {
                        trackable(w)
                            && (c.dirty
                                || config_changed
                                || stamps[*i].is_none()
                                || (retry && (c.retry_stat || c.retry_target)))
                    })
                    .map(|(i, _)| i)
                    .collect();
                if !active_indices.is_empty() {
                    let acquired = watches.diff_stamps(
                        tools,
                        active_indices.iter().map(|&i| {
                            let w = &self.catalog.worktrees[i];
                            if config_changed {
                                watches.changed(&w.path);
                            }
                            Some(w.path.as_path())
                        }),
                    );
                    for (i, stamp) in active_indices.into_iter().zip(acquired) {
                        stamps[i] = stamp;
                    }
                }
                Snapshot { stamps, configs }
            }
        } else {
            Snapshot::take_passive(
                &self.catalog,
                &mut self.cache,
                watches,
                self.previous.as_ref(),
                check_configs,
            )
        };
        let changed = self.previous.as_ref().is_none_or(|old| {
            old.stamps != snapshot.stamps || configs_changed(&old.configs, &snapshot.configs)
        });
        (immediate || changed || retry).then_some(snapshot)
    }

    /// The main checkout, if its project was just loaded or, by `current`,
    /// its branches, refs or git config moved since the last read.
    fn main_moved(&self, current: &Snapshot) -> Option<Main> {
        let main = self.catalog.worktrees.first().filter(|w| !w.bare)?;
        let refs = |s: &Snapshot| {
            s.stamps
                .first()
                .copied()
                .flatten()
                .map(|s| (s.heads, s.shared))
        };
        let moved = self.fresh
            || self.cache.first().is_some_and(|c| c.dirty)
            || self
                .previous
                .as_ref()
                .is_none_or(|p| refs(p) != refs(current));
        moved.then(|| Main {
            root: self.catalog.project.root.clone(),
            git_dir: self.catalog.project.git_dir.clone(),
            branch: main.branch_name().map(str::to_owned),
        })
    }

    fn read(&mut self, tools: &Tools, watches: &Watches, snapshot: Snapshot) -> GlobalMsg {
        // Only acknowledge observations taken before git runs. A change
        // during the read must still differ on the next poll.
        let previous = &self.previous;
        let current = &snapshot;
        let trees = &self.catalog.worktrees;
        let missing = trees
            .iter()
            .zip(&current.stamps)
            .any(|(w, s)| trackable(w) && s.is_none());
        let retry = self.retry.is_some_and(|at| Instant::now() >= at);
        let global_shared = self.fresh
            || self.needs_reload
            || previous
                .as_ref()
                .is_none_or(|old| configs_changed(&old.configs, &current.configs));
        // A commit can reach the diff watcher before the catalog watcher.
        // Check for a stale listing before computing a whole batch of diffs
        // that would be discarded. Leave known HEAD mismatches to the
        // per-checkout retry logic, which compares the exact ref and oid.
        let project = &self.catalog.project;
        if trees.len() > 1
            && !self.fresh
            && !self.needs_reload
            && !retry
            && !self.has_dirty()
            && let Some(old) = previous
            && current.heads_changed(old)
            && self.cache.iter().all(|c| c.reload.is_none())
            && let Ok(latest) =
                Catalog::load_by(tools, &project.root, Some(Instant::now() + DIFF_TIMEOUT))
            && latest.project == *project
            && latest.worktrees != *trees
        {
            self.previous = Some(snapshot);
            self.needs_reload = true;
            return self.reload();
        }
        let mut need_target_indices = Vec::new();
        let mut selected_flags = vec![false; trees.len()];
        let mut shared_flags = vec![false; trees.len()];
        for (i, (w, cached)) in trees.iter().zip(&mut self.cache).enumerate() {
            if !trackable(w) {
                cached.dirty = false;
                cached.retry_stat = false;
                cached.retry_target = false;
                continue;
            }
            let wt_missing = current.stamps[i].is_none();
            let old_stamp = previous
                .as_ref()
                .and_then(|old| old.stamps.get(i).copied().flatten());
            let stamp_shared_changed =
                old_stamp.map(|s| s.shared) != current.stamps[i].map(|s| s.shared);
            let wt_shared =
                global_shared || cached.dirty || (wt_missing && retry) || stamp_shared_changed;
            let wt_changed = !wt_shared && old_stamp != current.stamps[i];
            if !(wt_shared || wt_changed || (retry && (cached.retry_stat || cached.retry_target))) {
                continue;
            }
            selected_flags[i] = true;
            shared_flags[i] = wt_shared;
            if (wt_shared || cached.retry_target) && w.path != project.root {
                need_target_indices.push(i);
            }
        }
        let batch_targets = need_target_indices.len() > 1;
        let mut targets = None;
        let mut selected = Vec::new();
        for (i, (w, cached)) in trees.iter().zip(&mut self.cache).enumerate() {
            if !selected_flags[i] {
                continue;
            }
            let wt_shared = shared_flags[i];
            cached.dirty = false;
            // Resolve once for both the displayed target and the stat. A failed
            // lookup uses the main HEAD fallback until both can be read again.
            if wt_shared || cached.retry_target {
                let deadline = Instant::now() + DIFF_TIMEOUT;
                let target = if batch_targets && w.path != project.root {
                    targets
                        .get_or_insert_with(|| {
                            chasm_worktree::land::Targets::read(tools, project, deadline)
                        })
                        .target_by(w, None, Some(deadline))
                } else {
                    chasm_worktree::land::target_by(tools, project, w, None, Some(deadline))
                };
                cached.retry_target = target.is_err();
                cached.target = target.ok().flatten();
                cached.basis = None;
                watches.set_branches(
                    &w.path,
                    branch_scope(i == 0, w, cached.target.as_ref(), cached.retry_target),
                );
            }
            selected.push(DiffRequest {
                index: i,
                target: cached.target.clone(),
                previous: cached.basis.take(),
            });
        }
        let stats = if selected.is_empty() {
            Vec::new()
        } else {
            self.catalog.diff_stats_for(tools, DIFF_TIMEOUT, &selected)
        };
        self.previous = Some(snapshot);
        self.fresh = false;
        self.needs_reload = false;
        let now = Instant::now();
        for (request, stat) in selected.iter().zip(&stats) {
            let reload = &mut self.cache[request.index].reload;
            if let DiffRead::HeadChanged { oid, branch } = stat {
                if reload
                    .as_ref()
                    .is_none_or(|r| now >= r.after || r.oid != *oid || r.branch != *branch)
                {
                    *reload = Some(Reload {
                        oid: oid.clone(),
                        branch: branch.clone(),
                        after: now + RETRY,
                    });
                    self.needs_reload = true;
                }
            } else {
                *reload = None;
            }
        }
        if self.needs_reload {
            return self.reload();
        }
        let mut diffs = Vec::with_capacity(selected.len());
        for (request, stat) in selected.into_iter().zip(stats) {
            let w = &trees[request.index];
            let cached = &mut self.cache[request.index];
            cached.retry_stat = matches!(
                stat,
                DiffRead::Failed | DiffRead::WrongCheckout | DiffRead::HeadChanged { .. }
            );
            if matches!(stat, DiffRead::WrongCheckout | DiffRead::HeadChanged { .. }) {
                cached.target = None;
                cached.retry_target = true;
                watches.set_branches(&w.path, None);
            }
            let (stat, committed_ms, head) = match stat {
                DiffRead::Ready(stat, basis) => {
                    let (committed_ms, head) = (basis.committed_ms(), basis.head().to_owned());
                    cached.basis = Some(basis);
                    (Some(stat), committed_ms, Some(head))
                }
                _ => (None, None, None),
            };
            let stat3 = |s: chasm_catalog::DiffStat| DiffStat {
                files: s.files,
                added: s.added,
                deleted: s.deleted,
            };
            diffs.push(WorktreeDiffs {
                path: w.path.to_string_lossy().into_owned(),
                diff: stat.map(|s| stat3(s.branch)),
                uncommitted: stat.map(|s| stat3(s.uncommitted)),
                commits: stat.map_or(0, |s| s.commits),
                committed_ms,
                head,
                base: cached.target.as_ref().map(|t| t.name().to_owned()),
            });
        }
        self.read_at = Instant::now();
        if retry {
            self.retry = None;
        }
        if missing || self.cache.iter().any(|c| c.retry_stat || c.retry_target) {
            self.retry.get_or_insert(self.read_at + RETRY);
        }
        GlobalMsg::Diffs {
            project: self.project.clone(),
            generation: self.generation,
            diffs,
        }
    }

    fn reload(&mut self) -> GlobalMsg {
        self.read_at = Instant::now();
        self.retry = Some(self.read_at + RETRY);
        GlobalMsg::Reload(self.catalog.project.root.clone())
    }
}

/// Follows the project of a load, read from its latest.
fn queue(followed: &mut Vec<Followed>, (project, generation, catalog): (ProjectId, u64, Catalog)) {
    let Some(entry) = followed.iter_mut().find(|f| f.project == project) else {
        followed.push(Followed {
            project,
            generation,
            cache: catalog
                .worktrees
                .iter()
                .map(|_| Checkout::default())
                .collect(),
            catalog,
            previous: None,
            fresh: true,
            retry: None,
            needs_reload: false,
            pending_watch: false,
            read_at: Instant::now(),
        });
        return;
    };

    if entry.fresh || entry.previous.is_none() {
        let previous = entry.previous.take();
        *entry = Followed {
            project,
            generation,
            cache: catalog
                .worktrees
                .iter()
                .map(|_| Checkout::default())
                .collect(),
            catalog,
            previous,
            fresh: true,
            retry: None,
            needs_reload: false,
            pending_watch: false,
            read_at: Instant::now(),
        };
        return;
    }

    let old_prev = entry.previous.take().expect("checked above");
    let old_main = entry
        .catalog
        .worktrees
        .first()
        .map(|w| (w.path.clone(), w.head.clone(), w.branch.clone()));
    let new_main = catalog
        .worktrees
        .first()
        .map(|w| (w.path.clone(), w.head.clone(), w.branch.clone()));
    let main_moved = old_main != new_main;

    let mut old_by_path: HashMap<PathBuf, (Worktree, Checkout, Option<Stamp>)> = entry
        .catalog
        .worktrees
        .drain(..)
        .zip(entry.cache.drain(..))
        .zip(old_prev.stamps.into_iter().chain(std::iter::repeat(None)))
        .map(|((w, c), s)| (w.path.clone(), (w, c, s)))
        .collect();

    let mut moved_branches: HashSet<String> = HashSet::new();
    let new_paths: HashSet<&Path> = catalog.worktrees.iter().map(|w| w.path.as_path()).collect();
    for (path, (old_wt, _, _)) in &old_by_path {
        if !new_paths.contains(path.as_path())
            && let Some(b) = old_wt.branch_name()
        {
            moved_branches.insert(b.to_owned());
        }
    }
    for new_wt in &catalog.worktrees {
        match old_by_path.get(&new_wt.path) {
            Some((old_wt, _, _)) => {
                if old_wt.head != new_wt.head || old_wt.branch != new_wt.branch {
                    if let Some(b) = old_wt.branch_name() {
                        moved_branches.insert(b.to_owned());
                    }
                    if let Some(b) = new_wt.branch_name() {
                        moved_branches.insert(b.to_owned());
                    }
                }
            }
            None => {
                if let Some(b) = new_wt.branch_name() {
                    moved_branches.insert(b.to_owned());
                }
            }
        }
    }

    let mut new_cache = Vec::with_capacity(catalog.worktrees.len());
    let mut aligned_stamps = Vec::with_capacity(catalog.worktrees.len());
    for (i, new_wt) in catalog.worktrees.iter().enumerate() {
        let live = trackable(new_wt);
        match old_by_path.remove(&new_wt.path) {
            Some((old_wt, mut cached, old_stamp)) => {
                if !live {
                    new_cache.push(Checkout::default());
                    aligned_stamps.push(None);
                    continue;
                }
                let same_checkout = old_wt.head == new_wt.head
                    && old_wt.branch == new_wt.branch
                    && old_wt.bare == new_wt.bare
                    && old_wt.prunable == new_wt.prunable;
                let target_moved = i > 0
                    && match &cached.target {
                        Some(t) => moved_branches.contains(t.branch()),
                        None => main_moved || !moved_branches.is_empty(),
                    };
                if !same_checkout {
                    cached.reload = None;
                    cached.basis = None;
                    cached.dirty = true;
                } else if target_moved
                    || cached.basis.is_none()
                    || cached.retry_stat
                    || cached.retry_target
                {
                    if old_wt != *new_wt {
                        cached.reload = None;
                    }
                    cached.basis = None;
                    cached.dirty = true;
                }
                new_cache.push(cached);
                aligned_stamps.push(old_stamp);
            }
            None => {
                new_cache.push(Checkout {
                    dirty: live,
                    ..Default::default()
                });
                aligned_stamps.push(None);
            }
        }
    }

    let retry = if new_cache.iter().any(|c| c.retry_stat || c.retry_target) {
        entry.retry
    } else {
        None
    };
    *entry = Followed {
        project,
        generation,
        catalog,
        previous: Some(Snapshot {
            stamps: aligned_stamps,
            configs: old_prev.configs,
        }),
        fresh: false,
        cache: new_cache,
        read_at: entry.read_at,
        retry,
        needs_reload: false,
        pending_watch: entry.pending_watch,
    };
}

/// When the diff loop next needs to wake up on a timer. A due retry still
/// waits for [`REREAD`] after a recent read, so clamping avoids spinning with
/// a zero timeout while throttled.
fn next_wake_at(followed: &[Followed], last_external: Instant) -> Instant {
    let next_reread = followed
        .iter()
        .filter(|f| f.pending_watch)
        .map(|f| f.read_at + REREAD)
        .min();
    let next_retry = followed
        .iter()
        .filter_map(|f| f.retry.map(|at| at.max(f.read_at + REREAD)))
        .min();
    let next_external = last_external + EXTERNAL_POLL;
    [next_reread, next_retry, Some(next_external)]
        .into_iter()
        .flatten()
        .min()
        .unwrap()
}

/// Starts the diff thread, which reads the diff stats and bases of each
/// loaded project's worktrees, and again, within a second, whenever a file
/// of one of them changes. Projects are read in the order they were first
/// queued, each from its latest queued load.
fn spawn_diffs(
    mut tools: Tools,
    settings: Arc<crate::config::Settings>,
    watches: Arc<Watches>,
    global: Sender<GlobalMsg>,
    upstreams: Sender<UpstreamMsg>,
) -> Sender<DiffMsg> {
    let (tx, rx) = mpsc::channel::<DiffMsg>();
    let woke = Arc::new(AtomicBool::new(false));
    {
        let tx = tx.clone();
        let woke = woke.clone();
        watches.on_change(move || {
            if !woke.swap(true, Ordering::AcqRel) {
                let _ = tx.send(DiffMsg::WatchChanged);
            }
        });
    }
    thread::spawn(move || {
        let mut followed: Vec<Followed> = Vec::new();
        let mut last_external = Instant::now();
        let mut watch_changed = false;
        loop {
            loop {
                match rx.try_recv() {
                    Ok(DiffMsg::Load(p, g, c)) => queue(&mut followed, (p, g, c)),
                    Ok(DiffMsg::WatchChanged) => watch_changed = true,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            woke.store(false, Ordering::Release);
            let config = settings.config();
            if tools.worktree != config.worktree.defaults {
                tools.worktree = config.worktree.defaults.clone();
                for entry in &mut followed {
                    entry.fresh = true;
                }
            }
            watches.cleanup();
            let now = Instant::now();
            let external_due =
                !followed.is_empty() && now.duration_since(last_external) >= EXTERNAL_POLL;
            if external_due {
                last_external = now;
            }
            let due = followed.iter_mut().find_map(|f| {
                let immediate = f.fresh || f.has_dirty();
                let retry_due = f.retry.is_some_and(|at| now >= at);
                if !(immediate || watch_changed || f.pending_watch || retry_due || external_due) {
                    return None;
                }
                f.due_checked(&tools, &watches, external_due || immediate, true)
                    .map(|snapshot| (f, snapshot))
            });
            if let Some((entry, snapshot)) = due {
                if let Some(main) = entry.main_moved(&snapshot) {
                    let project = entry.project.clone();
                    let _ = upstreams.send(UpstreamMsg::Moved { project, main });
                }
                if global.send(entry.read(&tools, &watches, snapshot)).is_err() {
                    return;
                }
                continue;
            }
            watch_changed = false;
            if followed.is_empty() {
                match rx.recv() {
                    Ok(DiffMsg::Load(p, g, c)) => queue(&mut followed, (p, g, c)),
                    Ok(DiffMsg::WatchChanged) => watch_changed = true,
                    Err(_) => return,
                }
                continue;
            }
            let now = Instant::now();
            let wake_at = next_wake_at(&followed, last_external);
            match rx.recv_timeout(wake_at.saturating_duration_since(now)) {
                Ok(DiffMsg::Load(p, g, c)) => queue(&mut followed, (p, g, c)),
                Ok(DiffMsg::WatchChanged) => watch_changed = true,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    tx
}

/// Record the branch independently of the directory name.
fn remember_branches(
    db: &Connection,
    project: &ProjectId,
    live: &[WorktreeRow],
) -> rusqlite::Result<()> {
    let tx = db.unchecked_transaction()?;
    for w in live.iter().filter(|w| !w.main) {
        tx.execute(
            "INSERT INTO checkout_history(project_id,path,branch) VALUES (?1,?2,?3)
            ON CONFLICT(project_id,path) DO UPDATE SET branch=excluded.branch, removed=0
            WHERE branch IS NOT excluded.branch OR removed=1",
            params![project.0, w.path, w.branch],
        )?;
    }
    tx.commit()
}

/// Archived sessions retain their origins for restoration without keeping
/// their former directories in the active set. Neither does an automation's
/// run, whose chat outlives its worktree.
fn held_checkouts(
    db: &Connection,
    project: &ProjectId,
    live: &[PathBuf],
) -> rusqlite::Result<Vec<chasm_protocol::FormerCheckout>> {
    let mut former: Vec<chasm_protocol::FormerCheckout> = Vec::new();
    let mut stmt = db.prepare_cached(
        "WITH active AS (
          SELECT o.session_id,o.path FROM checkout_origins o
          JOIN sessions s ON s.session_id=o.session_id
          LEFT JOIN dispositions d ON d.session_id=s.session_id
          WHERE o.project_id=?1 AND d.kind IS NOT 'archived' AND s.automation_run=0
        ), held(path) AS (
          SELECT path FROM active
          UNION SELECT worktree FROM worktree_layouts WHERE project_id=?1 AND body IS NOT NULL
        )
        SELECT held.path, h.branch, coalesce(h.removed,0), o.session_id FROM held
        LEFT JOIN checkout_history h ON h.project_id=?1 AND h.path=held.path
        LEFT JOIN active o ON o.path=held.path
        ORDER BY held.path,o.session_id",
    )?;
    let mut rows = stmt.query([&project.0])?;
    while let Some(r) = rows.next()? {
        let path: String = r.get(0)?;
        if live.iter().any(|w| w == Path::new(&path)) {
            continue;
        }
        if former.last().is_none_or(|f| f.path != path) {
            former.push(chasm_protocol::FormerCheckout {
                path,
                branch: r.get(1)?,
                sessions: Vec::new(),
                removed: r.get(2)?,
                available: false,
                can_recreate: false,
                snapshot: None,
            });
        }
        if let Some(id) = r
            .get::<_, Option<String>>(3)?
            .and_then(|id| id.parse().ok())
        {
            former.last_mut().expect("held checkout").sessions.push(id);
        }
    }
    Ok(former)
}

/// Whether the `i`th worktree git lists is a checkout to show: not bare,
/// and, but for the main checkout, its directory still there. One deleted
/// without git, even locked, is gone before git prunes it.
fn checked_out(i: usize, worktree: &Worktree) -> bool {
    !worktree.bare && (i == 0 || (worktree.prunable.is_none() && worktree.path.is_dir()))
}

/// Registers the project containing `path`, if not yet registered, in
/// the profile its root is in under `config` ([`crate::profile::seed`]),
/// and reads its worktrees. Their rows have no diff stats yet. A folder
/// project's rows come with no catalog. `open` and `project` are
/// [`Load`]'s. Git is stopped at `deadline`.
fn register(
    db: &Connection,
    tools: &Tools,
    path: &Path,
    open: bool,
    project: Option<&ProjectId>,
    config: &chasm_config::Config,
    deadline: Instant,
) -> Result<(ProjectRow, Vec<WorktreeRow>, Option<Catalog>), String> {
    path.symlink_metadata()
        .map_err(|e| format!("resolve {}: {e}", path.display()))?;
    let dir = if path.is_dir() {
        crate::profile::canonical(path)
    } else {
        // A file is resolved from its directory, as the catalog does.
        path.parent()
            .map(crate::profile::canonical)
            .unwrap_or_else(|| path.to_owned())
    };
    if let Some(row) = folder_at(db, config, &dir, project)? {
        // Its folder is a repository's main checkout now, as after git
        // init: the project is that repository's, under the same id.
        if row.kind == ProjectKind::Folder
            && Path::new(&row.root).join(".git").exists()
            && let Ok(catalog) = Catalog::load_by(tools, Path::new(&row.root), Some(deadline))
            && catalog.project.root == Path::new(&row.root)
        {
            db.execute(
                "UPDATE projects SET kind = 'git', common_git_dir = ?1 WHERE project_id = ?2",
                params![catalog.project.git_dir.to_string_lossy(), row.id.0],
            )
            .map_err(|e| e.to_string())?;
            return registered(db, config, catalog);
        }
        let worktree = folder_worktree(&row);
        return Ok((row, vec![worktree], None));
    }
    // The home directory is only ever Home, opened: never a git project,
    // even with a repository there.
    if crate::folder::is_home(&dir) {
        if !open {
            return Err("the home directory is a project only once Home is opened".into());
        }
        let row = new_folder(db, config, &dir, ProjectKind::Home)?;
        let worktree = folder_worktree(&row);
        return Ok((row, vec![worktree], None));
    }
    let loaded = Catalog::load_by(tools, path, Some(deadline));
    let at_home = loaded
        .as_ref()
        .is_ok_and(|c| crate::folder::is_home(&crate::profile::canonical(&c.project.root)));
    match loaded {
        Ok(catalog) if !at_home => registered(db, config, catalog),
        Ok(_) | Err(chasm_catalog::CatalogError::NotARepository { .. })
            if open && path.is_dir() =>
        {
            let row = new_folder(db, config, &dir, ProjectKind::Folder)?;
            let worktree = folder_worktree(&row);
            Ok((row, vec![worktree], None))
        }
        Ok(catalog) => Err(format!(
            "{} is in the home directory's repository, which chasm leaves alone",
            catalog.project.root.display()
        )),
        Err(e) => Err(e.to_string()),
    }
}

/// Registers the repository of `catalog`, if not yet registered, and
/// reads its rows.
fn registered(
    db: &Connection,
    config: &chasm_config::Config,
    catalog: Catalog,
) -> Result<(ProjectRow, Vec<WorktreeRow>, Option<Catalog>), String> {
    let git_dir = catalog.project.git_dir.to_string_lossy().into_owned();
    let root = catalog.project.root.to_string_lossy().into_owned();
    let profile = crate::profile::seed(db, config, &catalog.project.root)?;
    db.execute(
        "INSERT INTO projects (project_id, common_git_dir, root, name, created_at, profile_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (common_git_dir) DO UPDATE SET root = excluded.root, name = excluded.name \
         WHERE root IS NOT excluded.root OR name IS NOT excluded.name",
        params![
            ulid::Ulid::generate().to_string(),
            git_dir,
            root,
            catalog.project.name(),
            crate::now_ms(),
            profile
        ],
    )
    .map_err(|e| e.to_string())?;
    let row = project_where(db, "common_git_dir = ?1", &git_dir)?
        .ok_or_else(|| format!("project {git_dir} is gone"))?;
    let worktrees = catalog
        .worktrees
        .iter()
        .enumerate()
        .filter(|&(i, w)| checked_out(i, w))
        .map(|(i, w)| WorktreeRow {
            project: row.id.clone(),
            path: w.path.to_string_lossy().into_owned(),
            branch: w.branch_name().map(str::to_owned),
            head: w.head.clone(),
            main: i == 0,
            base: None,
            locked: w.locked.is_some(),
            prunable: w.prunable.is_some(),
            diff: None,
            uncommitted: None,
            commits: 0,
            committed_ms: None,
            created_ms: checked_out_ms(&w.path),
            pr: None,
            issue: None,
            upstream: None,
        })
        .collect();
    Ok((row, worktrees, Some(catalog)))
}

/// When the worktree at `path` was checked out: when its `.git`, which git
/// makes with it, was created, or last written where the file system
/// doesn't record that.
fn checked_out_ms(path: &Path) -> Option<i64> {
    let meta = std::fs::metadata(path.join(".git")).ok()?;
    let at = meta.created().or_else(|_| meta.modified()).ok()?;
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// The folder project registered at exactly `dir`, or `project` if it is
/// a folder project: for the home directory, the active profile's Home.
fn folder_at(
    db: &Connection,
    config: &chasm_config::Config,
    dir: &Path,
    project: Option<&ProjectId>,
) -> Result<Option<ProjectRow>, String> {
    if let Some(id) = project {
        return project_where(db, "project_id = ?1 AND kind <> 'git'", &id.0);
    }
    if crate::folder::is_home(dir) {
        let active = crate::profile::active(db, config).map_err(|e| e.to_string())?;
        return project_where(db, "kind = 'home' AND profile_id = ?1", &active);
    }
    project_where(db, "kind = 'folder' AND root = ?1", &dir.to_string_lossy())
}

/// Registers `dir` as a folder project of `kind`, if it isn't one: Home
/// in the active profile, another in the profile its place is in.
fn new_folder(
    db: &Connection,
    config: &chasm_config::Config,
    dir: &Path,
    kind: ProjectKind,
) -> Result<ProjectRow, String> {
    let (name, profile) = match kind {
        ProjectKind::Home => (
            "Home".to_owned(),
            Some(crate::profile::active(db, config).map_err(|e| e.to_string())?),
        ),
        _ => (
            dir.file_name()
                .map_or_else(|| dir.to_string_lossy(), |n| n.to_string_lossy())
                .into_owned(),
            crate::profile::seed(db, config, dir)?,
        ),
    };
    let root = dir.to_string_lossy().into_owned();
    db.execute(
        "INSERT INTO projects (project_id, kind, root, name, created_at, profile_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
        params![
            ulid::Ulid::generate().to_string(),
            crate::folder::kind_text(kind),
            root,
            name,
            crate::now_ms(),
            profile
        ],
    )
    .map_err(|e| e.to_string())?;
    folder_at(db, config, dir, None)?.ok_or_else(|| format!("{root} has no project"))
}

/// The one worktree of folder project `row`: its folder, with no branch.
fn folder_worktree(row: &ProjectRow) -> WorktreeRow {
    WorktreeRow {
        project: row.id.clone(),
        path: row.root.clone(),
        branch: None,
        head: None,
        main: true,
        base: None,
        locked: false,
        prunable: false,
        diff: None,
        uncommitted: None,
        commits: 0,
        committed_ms: None,
        created_ms: None,
        pr: None,
        issue: None,
        upstream: None,
    }
}

/// The registered project whose row matches `filter`, a condition on
/// `?1`, `value`.
fn project_where(db: &Connection, filter: &str, value: &str) -> Result<Option<ProjectRow>, String> {
    db.query_row(
        &format!(
            "SELECT {} FROM projects WHERE {filter}",
            super::global::PROJECT_COLUMNS
        ),
        [value],
        super::global::project_row,
    )
    .optional()
    .map_err(|e| e.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn replaced_checkout_does_not_reload() {
        replaced_checkout("main", false);
    }

    #[test]
    fn replaced_checkout_during_read() {
        replaced_checkout("topic", true);
    }

    fn replaced_checkout(branch: &str, swap: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let root = dir.join("main");
        let path = dir.join("topic");
        let mut tools = Tools::inherit();
        tools
            .env
            .retain(|(key, _)| key != "XDG_CONFIG_HOME" && key != "HOME");
        tools
            .env
            .push(("HOME".into(), dir.clone().into_os_string()));
        let git = |args: &[&str]| {
            assert!(
                tools
                    .command(Path::new("git"))
                    .current_dir(&dir)
                    .args(["-c", "user.name=test", "-c", "user.email=t@example.org"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "{args:?}"
            );
        };
        git(&["init", "-q", "-b", "main", "main"]);
        fs::write(root.join("tracked"), "start\n").unwrap();
        git(&["-C", "main", "add", "tracked"]);
        git(&["-C", "main", "commit", "-qm", "start"]);
        git(&[
            "-C", "main", "worktree", "add", "--lock", "-qb", "topic", "../topic",
        ]);
        let catalog = Catalog::load(&tools, &root).unwrap();
        fs::rename(&path, dir.join("saved")).unwrap();
        git(&["clone", "-q", "-b", branch, "main", "topic"]);
        fs::write(path.join("tracked"), "foreign\n").unwrap();
        fs::write(root.join("tracked"), "healthy\n").unwrap();
        if swap {
            use std::os::unix::fs::PermissionsExt;
            fs::rename(&path, dir.join("clone")).unwrap();
            fs::rename(dir.join("saved"), &path).unwrap();
            tools.git = dir.join("swap-git");
            fs::write(
                &tools.git,
                r#"#!/bin/sh
if test "$3" = "$HOME/topic" && test "$4" = rev-parse; then
    git "$@" && mv "$HOME/topic" "$HOME/saved" && mv "$HOME/clone" "$HOME/topic"
    exit $?
fi
exec git "$@"
"#,
            )
            .unwrap();
            fs::set_permissions(&tools.git, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let watches = Arc::new(Watches::default());
        let mut followed = Vec::new();
        let loaded = Catalog::load(&tools, &root).unwrap();
        assert_eq!(catalog, loaded);
        queue(&mut followed, (ProjectId("p".into()), 1, loaded));
        let entry = &mut followed[0];
        let read = |entry: &mut Followed, tools: &Tools| {
            entry.read_at -= REREAD;
            let snapshot = entry.due(tools, &watches).unwrap();
            let GlobalMsg::Diffs { diffs, .. } = entry.read(tools, &watches, snapshot) else {
                panic!("unexpected reload");
            };
            diffs
        };
        let diffs = read(entry, &tools);
        assert_eq!(diffs[0].uncommitted.as_ref().unwrap().added, 1);
        assert!(diffs[1].diff.is_none());
        assert!(diffs[1].base.is_none());
        assert!(entry.retry.is_some());
        tools.git = "git".into();
        // Let the watcher observe the clone even when the swap happened
        // after the first snapshot. A retry must still reject it.
        entry.retry = Some(Instant::now());
        let retry = read(entry, &tools);
        let linked = |w: &&WorktreeDiffs| w.path == path.to_str().unwrap();
        assert!(retry.iter().find(linked).unwrap().diff.is_none());
        assert!(entry.retry.is_some());
        fs::rename(&path, dir.join("clone")).unwrap();
        fs::create_dir(&path).unwrap();
        entry.retry = Some(Instant::now());
        let empty = read(entry, &tools);
        assert!(empty.iter().find(linked).unwrap().base.is_none());
        fs::remove_dir(&path).unwrap();
        fs::rename(dir.join("saved"), &path).unwrap();
        let restored = read(entry, &tools);
        assert_eq!(
            restored
                .iter()
                .find(linked)
                .unwrap()
                .uncommitted
                .as_ref()
                .unwrap()
                .added,
            0
        );
    }

    #[test]
    fn incremental_diff_reads_one_of_eight_checkouts() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let root = dir.join("main");
        fs::create_dir(&root).unwrap();
        let mut tools = Tools::inherit();
        tools
            .env
            .retain(|(key, _)| key != "XDG_CONFIG_HOME" && key != "HOME");
        tools
            .env
            .push(("HOME".into(), dir.clone().into_os_string()));
        let git = |path: &Path, args: &[&str]| {
            assert!(
                tools
                    .command(Path::new("git"))
                    .current_dir(path)
                    .args(["-c", "user.name=test", "-c", "user.email=t@example.org"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "{args:?}"
            );
        };
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("tracked"), "start\n").unwrap();
        git(&root, &["add", "tracked"]);
        git(&root, &["commit", "-qm", "start"]);
        for i in 1..8 {
            let branch = format!("topic{i}");
            let path = dir.join(&branch);
            git(
                &root,
                &["worktree", "add", "-qb", &branch, path.to_str().unwrap()],
            );
            fs::write(path.join("tracked"), "start\ncommit\n").unwrap();
            git(&path, &["commit", "-qam", &branch]);
        }

        git(&root, &["branch", "external", "topic4"]);
        let config = dir.join("topic4/.chasm.yaml");
        fs::write(root.join(".git/info/exclude"), ".chasm.yaml\n").unwrap();
        let catalog = Catalog::load(&tools, &root).unwrap();
        let log = dir.join("calls");
        let wrapper = dir.join("count-git");
        fs::write(
            &wrapper,
            r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
if test -f "$HOME/fail"; then exit 2; fi
case "$*" in *--get-regexp*) if test -f "$HOME/fail-batch"; then exit 2; fi;; esac
case "$*" in *"show-ref --verify --quiet refs/heads/external") if test -f "$HOME/fail-target"; then sleep 3; touch "$HOME/stalled"; exit 2; fi;; esac
exec git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let mut counted = tools.clone();
        counted.git = wrapper;
        let mut followed = Vec::new();
        let project = ProjectId("p".into());
        queue(&mut followed, (project.clone(), 1, catalog.clone()));
        let entry = &mut followed[0];
        let watches = Arc::new(Watches::default());
        let read = |entry: &mut Followed, snapshot, generation| {
            let GlobalMsg::Diffs {
                generation: actual,
                diffs,
                ..
            } = entry.read(&counted, &watches, snapshot)
            else {
                panic!("unexpected reload");
            };
            assert_eq!(actual, generation);
            diffs
        };
        let snapshot = || {
            let mut cache: Vec<_> = catalog
                .worktrees
                .iter()
                .map(|_| Checkout::default())
                .collect();
            Snapshot::take(&catalog, &mut cache, &counted, &watches, None)
        };
        let initial = read(entry, snapshot(), 1);
        assert_eq!(initial.len(), 8);
        assert!(initial.iter().all(|w| w.diff.is_some()));
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(calls.matches("--git-path index").count(), 8);
        assert_eq!(calls.matches("config --local").count(), 1);
        assert_eq!(calls.matches("symbolic-ref ").count(), 1);
        assert_eq!(calls.matches("merge-base ").count(), 7);
        eprintln!("full refresh: {} Git calls", calls.lines().count());
        fs::write(&log, "").unwrap();
        entry.read_at -= REREAD;
        assert!(entry.due(&counted, &watches).is_none());
        assert_eq!(fs::read_to_string(&log).unwrap(), "");
        let path = dir.join("topic4");
        let edit = |contents: &str| {
            let seen = watches.stamp(&counted, &path).unwrap();
            fs::write(path.join("tracked"), contents).unwrap();
            watches.ask((1, 1));
            let moved = watches
                .wait(
                    &counted,
                    &path,
                    seen,
                    Duration::from_secs(5),
                    (1, 1),
                    || false,
                )
                .unwrap();
            assert_ne!(seen, moved);
        };
        edit("start\ncommit\nedit\n");
        let changed = entry.due(&counted, &watches).unwrap();
        let updated = read(entry, changed, 1);
        assert_eq!(updated.len(), 1);
        let w = &updated[0];
        assert_eq!(w.path, path.to_str().unwrap());
        assert_eq!(w.base.as_deref(), Some("main"));
        assert_eq!(w.commits, 1);
        assert_eq!(w.diff.as_ref().unwrap().added, 2);
        assert_eq!(w.uncommitted.as_ref().unwrap().added, 1);
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(calls.lines().count(), 5, "{calls}");
        assert_eq!(calls.matches("check-ignore").count(), 1);
        fs::write(&log, "").unwrap();
        assert!(
            calls
                .lines()
                .all(|line| line.contains(path.to_str().unwrap()))
        );
        assert_eq!(calls.matches("diff --numstat").count(), 2);
        assert_eq!(calls.matches("--git-path index").count(), 1);
        assert_eq!(calls.matches("ls-files").count(), 1);

        // A second edit after the poll but before publication remains due.
        edit("another\n");
        let before = snapshot();
        edit("last\n");
        read(entry, before, 1);
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(calls.lines().count(), 4, "{calls}");
        fs::write(&log, "").unwrap();
        entry.read_at -= REREAD;
        let pending = entry.due(&counted, &watches).unwrap();
        fs::write(dir.join("fail"), "").unwrap();
        assert!(read(entry, pending, 1)[0].diff.is_none());
        fs::remove_file(dir.join("fail")).unwrap();
        entry.retry = Some(Instant::now());
        entry.read_at -= REREAD;
        let retry = entry.due(&counted, &watches).unwrap();
        assert!(read(entry, retry, 1)[0].diff.is_some());

        let retry_calls = fs::read_to_string(&log).unwrap();
        let seen = watches.stamp(&counted, &path).unwrap();
        fs::write(&config, "worktree: {main_branch: external}\n").unwrap();
        // Consume the checkout event before isolating the target retry.
        watches.ask((4, 1));
        assert_ne!(
            seen,
            watches
                .wait(
                    &counted,
                    &path,
                    seen,
                    Duration::from_secs(5),
                    (4, 1),
                    || false
                )
                .unwrap()
        );
        entry.read_at -= REREAD;
        let config_change = entry.due(&counted, &watches).unwrap();
        assert_ne!(seen, watches.stamp(&counted, &path).unwrap());
        fs::write(dir.join("fail-target"), "").unwrap();
        let fallback = &read(entry, config_change, 1)[4];
        assert!(!dir.join("stalled").exists());
        assert_eq!(fallback.base, None);
        assert_eq!(fallback.commits, 1);
        assert!(entry.retry.is_some());
        fs::remove_file(dir.join("fail-target")).unwrap();
        let seen = watches.stamp(&counted, &path).unwrap();
        entry.retry = Some(Instant::now());
        entry.read_at -= REREAD;
        let retry = entry.due(&counted, &watches).unwrap();
        let recovered = read(entry, retry, 1);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].base.as_deref(), Some("external"));
        assert_eq!(recovered[0].commits, 0);
        assert_eq!(recovered[0].diff, recovered[0].uncommitted);
        assert_ne!(seen, watches.stamp(&counted, &path).unwrap());

        // The target moves without a checkout HEAD or config change.
        let seen = watches.stamp(&counted, &path).unwrap();
        git(&root, &["branch", "-f", "external", "main"]);
        watches.ask((3, 1));
        let moved = watches
            .wait(
                &counted,
                &path,
                seen,
                Duration::from_secs(5),
                (3, 1),
                || false,
            )
            .unwrap();
        assert_ne!(moved, seen);
        entry.read_at -= REREAD;
        let changed = entry.due(&counted, &watches).unwrap();
        let moved = read(entry, changed, 1);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].base.as_deref(), Some("external"));
        assert_eq!(moved[0].commits, 1);
        assert_ne!(moved[0].diff, moved[0].uncommitted);
        let mut missing = snapshot();
        missing.stamps[2] = None;
        assert_eq!(read(entry, missing, 1).len(), 1);
        assert!(entry.retry.is_some());
        fs::write(&log, "").unwrap();
        let mut edited = snapshot();
        edited
            .stamps
            .clone_from(&entry.previous.as_ref().unwrap().stamps);
        edited.stamps[4].as_mut().unwrap().moved += 1;
        read(entry, edited, 1);
        let calls = fs::read_to_string(&log).unwrap();
        eprintln!(
            "edit with missing watcher: {} Git calls",
            calls.lines().count()
        );
        assert_eq!(calls.lines().count(), 4);
        assert_eq!(read(entry, snapshot(), 1).len(), 2);
        for i in 1..8 {
            git(
                &root,
                &["config", &format!("branch.topic{i}.workmux-base"), "topic2"],
            );
        }
        watches.ask((2, 1));
        watches
            .wait(
                &counted,
                &root,
                entry.previous.as_ref().unwrap().stamps[0].unwrap().moved,
                Duration::from_secs(5),
                (2, 1),
                || false,
            )
            .unwrap();
        fs::write(&log, "").unwrap();
        let refreshed = read(entry, snapshot(), 1);
        assert_eq!(refreshed.len(), 8);
        assert!(
            refreshed[1..]
                .iter()
                .all(|w| w.base.as_deref() == Some("topic2"))
        );
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(calls.matches("config --local").count(), 1);
        assert_eq!(
            calls
                .matches("show-ref --verify --quiet refs/heads/topic2")
                .count(),
            1
        );
        let by_branch = calls.lines().count();

        // A commit as the base is looked up once too.
        let commit = catalog.worktrees[2].head.clone().unwrap();
        let record = |base: &str| {
            for i in 1..8 {
                let key = format!("branch.topic{i}.workmux-base");
                git(&root, &["config", &key, base]);
            }
        };
        record(&commit[..9]);
        entry.fresh = true;
        fs::write(&log, "").unwrap();
        let from_commit = read(entry, snapshot(), 1);
        assert!(
            from_commit[1..]
                .iter()
                .all(|w| w.base.as_deref() == Some(&commit[..7]))
        );
        assert_eq!(from_commit[2].commits, 0);
        assert_eq!(from_commit[3].commits, 1);
        let calls = fs::read_to_string(&log).unwrap();
        // Once for each main branch it may be part of: topic4's config
        // names another.
        assert_eq!(calls.matches("rev-list --max-count=1").count(), 2);
        eprintln!(
            "refresh from a branch: {by_branch} Git calls, from a commit: {}",
            calls.lines().count()
        );
        assert_eq!(calls.matches("for-each-ref").count(), 2, "{calls}");
        assert!(
            !calls.contains("rev-parse --verify --quiet refs/remotes/"),
            "{calls}"
        );
        record("topic2");

        // A failed batch still reads each key and respects the recorded base.
        fs::write(dir.join("fail-batch"), "").unwrap();
        entry.fresh = true;
        let individual = read(entry, snapshot(), 1);
        assert!(
            individual[1..]
                .iter()
                .all(|w| w.base.as_deref() == Some("topic2"))
        );
        fs::remove_file(dir.join("fail-batch")).unwrap();

        git(&path, &["commit", "-qam", "new head"]);
        watches.ask((2, 2));
        let seen = entry.previous.as_ref().unwrap().stamps[4].unwrap();
        let moved = watches
            .wait(
                &counted,
                &path,
                seen.moved,
                Duration::from_secs(5),
                (2, 2),
                || false,
            )
            .unwrap();
        assert_ne!(moved, seen.moved);
        fs::write(&log, "").unwrap();
        // The index event can arrive before the ref event. Deliver both
        // before the updated catalog, regardless of the watcher's timing.
        let head_change = |entry: &Followed| {
            let mut changed = snapshot();
            let old = entry.previous.as_ref().unwrap().stamps[4].unwrap();
            let stamp = changed.stamps[4].as_mut().unwrap();
            stamp.shared = old.shared + 1;
            stamp.heads = stamp.shared;
            changed
        };
        assert!(matches!(
            entry.read(&counted, &watches, head_change(entry)),
            GlobalMsg::Reload(_)
        ));
        let calls = fs::read_to_string(&log).unwrap();
        let probes = calls
            .lines()
            .filter(|l| !l.contains("check-ignore"))
            .count();
        eprintln!("stale refresh: {probes} Git calls");
        assert_eq!(probes, 2, "{calls}");
        assert!(calls.contains("worktree list"));
        assert!(entry.retry.is_some());
        fs::write(&log, "").unwrap();
        queue(
            &mut followed,
            (project.clone(), 2, Catalog::load(&tools, &root).unwrap()),
        );
        let committed_diffs = read(&mut followed[0], snapshot(), 2);
        assert_eq!(committed_diffs.len(), 1);
        assert_eq!(committed_diffs[0].path, path.to_str().unwrap());
        let commit_calls = fs::read_to_string(&log).unwrap();
        eprintln!(
            "commit in 1 of 8 checkouts: {} Git calls",
            commit_calls.lines().count()
        );
        queue(&mut followed, (project.clone(), 3, catalog.clone()));
        assert!(matches!(
            followed[0].read(&counted, &watches, snapshot()),
            GlobalMsg::Reload(_)
        ));
        queue(&mut followed, (project, 4, catalog.clone()));
        let stale = read(&mut followed[0], snapshot(), 4);
        assert_eq!(stale.len(), 1);
        assert!(stale[0].diff.is_none());
        assert!(followed[0].retry.is_some());
        // A second shared event for the same mismatch respects its backoff.
        let repeated = head_change(&followed[0]);
        assert!(read(&mut followed[0], repeated, 4)[0].diff.is_none());
        git(&path, &["commit", "--allow-empty", "-qm", "another head"]);
        let next = head_change(&followed[0]);
        assert!(matches!(
            followed[0].read(&counted, &watches, next),
            GlobalMsg::Reload(_)
        ));
        assert!(!retry_calls.contains("config --local"));
        let seen = watches.stamp(&counted, &path).unwrap();
        fs::write(&config, "worktree: {main_branch: main}\n").unwrap();
        queue(&mut followed, (ProjectId("p".into()), 5, catalog.clone()));
        assert!(followed[0].due(&counted, &watches).is_some());
        assert_ne!(seen, watches.stamp(&counted, &path).unwrap());
    }

    #[test]
    fn commit_on_one_branch_does_not_rediff_sibling_but_target_move_does() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let root = dir.join("main");
        fs::create_dir(&root).unwrap();
        let mut tools = Tools::inherit();
        tools
            .env
            .retain(|(key, _)| key != "XDG_CONFIG_HOME" && key != "HOME");
        tools
            .env
            .push(("HOME".into(), dir.clone().into_os_string()));
        let git = |path: &Path, args: &[&str]| {
            assert!(
                tools
                    .command(Path::new("git"))
                    .current_dir(path)
                    .args(["-c", "user.name=test", "-c", "user.email=t@example.org"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "{args:?}"
            );
        };
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("f"), "base\n").unwrap();
        git(&root, &["add", "f"]);
        git(&root, &["commit", "-qm", "base"]);

        let feat_a = dir.join("feature-a");
        let feat_b = dir.join("feature-b");
        let stacked = dir.join("stacked");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-qb",
                "feature-a",
                feat_a.to_str().unwrap(),
            ],
        );
        git(
            &root,
            &[
                "worktree",
                "add",
                "-qb",
                "feature-b",
                feat_b.to_str().unwrap(),
            ],
        );
        git(
            &root,
            &[
                "worktree",
                "add",
                "-qb",
                "stacked",
                stacked.to_str().unwrap(),
            ],
        );
        git(
            &root,
            &["config", "branch.stacked.workmux-base", "feature-a"],
        );

        let watches = Arc::new(Watches::default());
        let project = ProjectId("p".into());
        let mut followed = Vec::new();
        queue(
            &mut followed,
            (project.clone(), 1, Catalog::load(&tools, &root).unwrap()),
        );
        let snapshot = followed[0].due(&tools, &watches).unwrap();
        let GlobalMsg::Diffs { diffs, .. } = followed[0].read(&tools, &watches, snapshot) else {
            panic!("expected Diffs");
        };
        assert_eq!(diffs.len(), 4);

        // Commit on feature-a: only feature-a and stacked (targeting feature-a)
        // are re-diffed; main and feature-b are untouched.
        fs::write(feat_a.join("f"), "base\na1\n").unwrap();
        git(&feat_a, &["commit", "-qam", "a1"]);
        queue(
            &mut followed,
            (project.clone(), 2, Catalog::load(&tools, &root).unwrap()),
        );
        let snapshot = followed[0].due(&tools, &watches).unwrap();
        let GlobalMsg::Diffs { diffs, .. } = followed[0].read(&tools, &watches, snapshot) else {
            panic!("expected Diffs");
        };
        let paths: HashSet<&str> = diffs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            paths,
            HashSet::from([feat_a.to_str().unwrap(), stacked.to_str().unwrap()]),
            "only feature-a and stacked should be re-diffed"
        );

        // Commit on main: main, feature-a, and feature-b re-diff; stacked
        // (targeting feature-a) does not.
        fs::write(root.join("g"), "m1\n").unwrap();
        git(&root, &["add", "g"]);
        git(&root, &["commit", "-qm", "m1"]);
        queue(
            &mut followed,
            (project, 3, Catalog::load(&tools, &root).unwrap()),
        );
        let snapshot = followed[0].due(&tools, &watches).unwrap();
        let GlobalMsg::Diffs { diffs, .. } = followed[0].read(&tools, &watches, snapshot) else {
            panic!("expected Diffs");
        };
        let paths: HashSet<&str> = diffs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            paths,
            HashSet::from([
                root.to_str().unwrap(),
                feat_a.to_str().unwrap(),
                feat_b.to_str().unwrap(),
            ]),
            "main and worktrees targeting main should re-diff, not stacked"
        );
    }

    #[test]
    fn a_listed_worktree_holds_only_paths_with_no_repository_between() {
        let tmp = tempfile::tempdir().unwrap();
        let base = chasm_core::os::canonicalize(tmp.path()).unwrap();
        let git_dir = base.join("git");
        fs::create_dir_all(git_dir.join("worktrees").join("wt")).unwrap();
        let worktree = base.join("wt");
        let nested = worktree.join("sub").join("nested");
        fs::create_dir_all(nested.join("deeper")).unwrap();
        let known = Listed {
            id: ProjectId("p".into()),
            load: 1,
            paths: vec![worktree.clone()],
            root: base.clone(),
            held: vec![],
            stamps: vec![],
        };
        let listed = HashMap::from([(git_dir.clone(), known)]);
        let held = |path: &Path| listing(&listed, path).is_some_and(|id| id.0 == "p");
        // Its checkout is gone: nothing is listed there any more.
        assert!(!held(&worktree.join("sub")));
        let pointing = |to: &Path| {
            let text = format!("gitdir: {}\n", to.display());
            fs::write(worktree.join(".git"), text).unwrap();
        };
        pointing(&git_dir.join("worktrees").join("wt"));
        assert!(held(&worktree));
        assert!(held(&worktree.join("sub")));
        // A file is held by its directory, even as a link from elsewhere.
        fs::write(worktree.join("sub").join("f"), "").unwrap();
        assert!(held(&worktree.join("sub").join("f")));
        fs::create_dir(base.join("out")).unwrap();
        std::os::unix::fs::symlink(worktree.join("sub").join("f"), base.join("out").join("f"))
            .unwrap();
        assert!(!held(&base.join("out").join("f")));
        fs::create_dir(nested.join(".git")).unwrap();
        assert!(!held(&nested));
        assert!(!held(&nested.join("deeper")));
        assert!(!held(&base));
        // Another repository's checkout now.
        fs::create_dir_all(base.join("other").join("worktrees").join("wt")).unwrap();
        pointing(&base.join("other").join("worktrees").join("wt"));
        assert!(!held(&worktree));
    }

    #[test]
    fn prunable_or_bare_checkout_does_not_stay_dirty_and_spin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let root = dir.join("main");
        fs::create_dir(&root).unwrap();
        let mut tools = Tools::inherit();
        tools
            .env
            .retain(|(key, _)| key != "XDG_CONFIG_HOME" && key != "HOME");
        tools
            .env
            .push(("HOME".into(), dir.clone().into_os_string()));
        let git = |path: &Path, args: &[&str]| {
            assert!(
                tools
                    .command(Path::new("git"))
                    .current_dir(path)
                    .args(["-c", "user.name=test", "-c", "user.email=t@example.org"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "{args:?}"
            );
        };
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("f"), "base\n").unwrap();
        git(&root, &["add", "f"]);
        git(&root, &["commit", "-qm", "base"]);
        for name in ["wt-a", "wt-b"] {
            let wt = dir.join(name);
            git(
                &root,
                &["worktree", "add", "-qb", name, wt.to_str().unwrap()],
            );
        }

        let watches = Arc::new(Watches::default());
        let project = ProjectId("p".into());
        let mut followed = Vec::new();
        queue(
            &mut followed,
            (project.clone(), 1, Catalog::load(&tools, &root).unwrap()),
        );
        let snap = followed[0].due(&tools, &watches).unwrap();
        assert!(matches!(
            followed[0].read(&tools, &watches, snap),
            GlobalMsg::Diffs { .. }
        ));
        assert!(!followed[0].has_dirty());

        // Deleting a worktree directory while followed leaves a prunable entry.
        // Reloading must not leave it dirty (which would bypass REREAD and spin).
        fs::remove_dir_all(dir.join("wt-b")).unwrap();
        let with_prunable = Catalog::load(&tools, &root).unwrap();
        assert!(with_prunable.worktrees.iter().any(|w| w.prunable.is_some()));
        queue(&mut followed, (project.clone(), 2, with_prunable.clone()));
        assert!(!followed[0].has_dirty());
        followed[0].read_at -= REREAD;
        assert!(
            followed[0]
                .due_checked(&tools, &watches, false, true)
                .is_none()
        );

        // Reloading again when a prunable checkout is already present (basis=None)
        // must also stay clean.
        queue(&mut followed, (project.clone(), 3, with_prunable.clone()));
        assert!(!followed[0].has_dirty());
        followed[0].read_at -= REREAD;
        assert!(
            followed[0]
                .due_checked(&tools, &watches, false, true)
                .is_none()
        );

        // A bare worktree entry must likewise never stay dirty.
        let mut with_bare = with_prunable;
        with_bare.worktrees[0].bare = true;
        queue(&mut followed, (project, 4, with_bare));
        assert!(!followed[0].has_dirty());
        followed[0].read_at -= REREAD;
        assert!(
            followed[0]
                .due_checked(&tools, &watches, false, true)
                .is_none()
        );

        // A due retry while throttled by REREAD must wait until read_at + REREAD
        // instead of returning a past timestamp (zero-timeout spin).
        let now = Instant::now();
        followed[0].read_at = now;
        followed[0].retry = Some(now - Duration::from_secs(1));
        assert_eq!(next_wake_at(&followed, now), now + REREAD);
    }
}
