//! The jobs thread: samples what the processes of chasm's agents and
//! terminals, and those working in its worktrees, use, and serves it as
//! the `Jobs` topic.
//!
//! Every [`FULL`] it reads the process table, groups it into jobs
//! ([`classify`]) and reads each job's processes' CPU time and footprint
//! ([`usage`]); strays are looked for only then, by every other process's
//! working directory. While a connection watches worktrees
//! ([`ClientMsg::WatchJobs`](chasm_protocol::ClientMsg::WatchJobs)), every
//! [`FAST`] it samples theirs again, and the others keep their numbers.
//! Each sample goes out to every subscriber as a whole snapshot.
//!
//! A job's ports are read from its processes' descriptors whenever it is
//! sampled, an agent's runtime's never. While a connection shows ports,
//! every [`PORTS`] the jobs chasm started are found again and their ports
//! read, a new one with ports sampled at once, and those gone dropped; a
//! snapshot goes out only if that changed something. Each port found is
//! asked once whether it serves a web page ([`probe`]), a few at a time,
//! off this thread, and asked again a little later while unsure.
//!
//! A stray may work in a worktree chasm removed: those are known from the
//! projects' snapshots, listed off this thread when a project is first
//! seen and when one of its worktrees goes.
//!
//! Nothing is sampled until recovery has finished. Who owns a run, and
//! where sessions and worktrees are, comes from the global actor's
//! published state, never the database.
//!
//! What a running turn started is spared from the runaway flag (a build
//! or test the agent runs because it was asked), as is a shell's
//! foreground job for its first [`FOREGROUND_GRACE`] and the shell itself.
//! A job the user dismissed is spared until its process ends; chasmd
//! forgets dismissals when it exits.
//!
//! A job to be stopped is found again in a process table read then
//! ([`JobsMsg::Resolve`]), with the processes it may be stopped by and
//! those it never is.

pub(crate) mod classify;
mod mcp;
mod probe;
mod routes;
pub(super) use routes::Service;
mod usage;

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use chasm_model::{ActionId, Harness, RunSeq, SessionId, TerminalId};
use chasm_protocol::{
    ActResult, GoneWorktree, Host, Job, JobOwner, JobProc, JobRole, JobsSnapshot, MemoryPressure,
    Port, ProjectId, ProjectKind, ServerMsg, SubId, TopicSnapshot, WorktreeRef,
};
use chasm_run::listen::ListenReader;
use chasm_run::sample::{self, ArgsReader, Pressure, Proc};
use chasm_shim_protocol::ShimKind;

use self::classify::{Grouped, Never, Root, Table};
use self::usage::{Counters, Now, Reading, Thresholds, Track};
use crate::Shared;
use crate::ctl::RunState;
use crate::publish::global::GlobalMsg;
use crate::publish::out::{Conn, ConnId};

/// How often every job is sampled.
pub const FULL: Duration = Duration::from_secs(15);
/// How often a watched worktree's jobs are.
pub const FAST: Duration = Duration::from_secs(2);
/// How often the ports of chasm's jobs are read while shown.
pub const PORTS: Duration = Duration::from_secs(3);
/// How many ports are probed at once.
const PROBES_AT_ONCE: usize = 4;
/// When a port a probe was unsure of is probed again, after each try.
const PROBE_AGAIN: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(6)];
/// Double the interval between ownership attempts through this last delay.
const LAST_OWNERSHIP_DELAY: Duration = Duration::from_secs(64);
/// How long a shell's foreground job isn't flagged.
const FOREGROUND_GRACE_MS: i64 = 15 * 60_000;
/// How long before a turn started a command may have started and still be
/// the turn's: the turn's start is when its evidence was seen.
const TURN_SLACK_MS: i64 = 2_000;
/// How soon to try again while recovery blocks sampling.
const BLOCKED_RETRY: Duration = Duration::from_millis(250);
/// How long a sample waits for the global actor.
const OWNERS_WAIT: Duration = Duration::from_secs(2);

/// What the jobs thread is told.
pub enum JobsMsg {
    Subscribe {
        conn: Arc<Conn>,
        sub: SubId,
    },
    Unsubscribe {
        conn: ConnId,
        sub: SubId,
    },
    Closed(ConnId),
    /// A connection's watched worktrees, and whether it shows ports,
    /// replacing what it said before.
    Watch {
        conn: ConnId,
        worktrees: Vec<WorktreeRef>,
        all: bool,
        ports: bool,
    },
    /// Stop flagging the job the process `pid` started at `start_us`
    /// names, and tell subscribers.
    Dismiss {
        pid: i32,
        start_us: u64,
        /// The action's connection and ID: it is answered once the
        /// snapshot showing the job dismissed is queued on it.
        ack: (Arc<Conn>, ActionId),
    },
    /// The latest snapshot, after sampling every job first if `fresh`;
    /// `None` before the first sample.
    Latest {
        fresh: bool,
        reply: Sender<Option<JobsSnapshot>>,
    },
    Shutdown,
    /// What a probe of a port found.
    Probed {
        listener: ListenerKey,
        generation: u64,
        answer: probe::Answer,
    },
    /// A project's removed worktrees, as its snapshots name them; `None`
    /// if they couldn't be listed.
    Gone {
        project: ProjectId,
        worktrees: Option<Vec<Gone>>,
    },
    /// The job the process `pid` that started at `start_us` is in now,
    /// read from a new process table.
    Resolve {
        pid: i32,
        start_us: u64,
        reply: Sender<Resolved>,
    },
    /// Sample every job soon: one was stopped.
    Resample,
}

/// What [`JobsMsg::Resolve`] found.
#[derive(Debug)]
pub enum Resolved {
    /// No process started then has that pid now.
    Gone,
    /// It runs, but in no job: chasm neither started it nor found it
    /// working in a worktree. Also while recovery blocks sampling.
    Unknown,
    Job(Target),
}

/// A job as found to be stopped.
#[derive(Debug)]
pub struct Target {
    pub owner: JobOwner,
    pub role: JobRole,
    /// An agent's attached run.
    pub run: Option<RunSeq>,
    /// A terminal's attached run, as its shim knows it.
    pub terminal_run: Option<String>,
    /// The process naming it, and its group.
    pub pid: i32,
    pub start_us: u64,
    pub pgid: i32,
    pub command: String,
    /// Its processes, each by pid and start: those of its group no other
    /// job holds among them, unless it is a stray.
    pub members: Vec<(i32, u64)>,
    /// The group chasm started it in, whose other processes are its too.
    pub group: Option<i32>,
    /// Never to be signalled: chasmd and what runs it, the shims, what
    /// they run, and every other job.
    pub protected: HashSet<i32>,
}

/// The processes in `t`'s group, other than those it is not to signal,
/// by pid and start.
pub(crate) fn group_members(t: &Target) -> Vec<(i32, u64)> {
    let Some((pgid, table)) = t.group.zip(read_table()) else {
        return Vec::new();
    };
    (table.procs.iter())
        .filter(|p| p.pgid == pgid && !p.zombie && !t.protected.contains(&p.pid))
        .map(|p| (p.pid, p.start_us))
        .collect()
}

/// One incarnation of a listening socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ListenerKey {
    pid: i32,
    start: u64,
    port: u16,
    addr: IpAddr,
    socket: u64,
}

/// A worktree chasm removed.
#[derive(Clone, Debug)]
pub struct Gone {
    /// Its path as a process working in it reports it: symlinks in what
    /// is left of it resolved.
    real: PathBuf,
    worktree: GoneWorktree,
}

/// Where a probe of a port stands.
#[derive(Clone, Copy, Debug)]
enum Probe {
    /// To be probed from `due`; `tries` were unsure.
    Waiting {
        due: Instant,
        ownership_delay: Duration,
        tries: usize,
        web: bool,
    },
    Running {
        generation: u64,
        ownership_delay: Duration,
        tries: usize,
        web: bool,
    },
    /// Whether it serves a web page; `None` if no probe could tell.
    Done(Option<bool>),
    Verified,
}

/// Who owns which process, as the global actor publishes it.
#[derive(Clone, Debug, Default)]
pub struct Owners {
    pub projects: HashMap<ProjectId, String>,
    pub prunable: HashSet<String>,
    /// Each session's directory, symlinks resolved, when its running turn
    /// started, and its harness.
    pub sessions: Vec<(SessionId, PathBuf, Option<i64>, Harness)>,
    pub terminals: Vec<(TerminalId, WorktreeRef)>,
    /// The worktrees of git projects.
    pub worktrees: Vec<WorktreeRef>,
}

impl Owners {
    /// The worktree holding `dir`: the deepest one, as worktrees nest.
    fn worktree_of(&self, dir: &Path) -> Option<usize> {
        let worktrees = (self.worktrees.iter().enumerate())
            .map(|(i, w)| (ProjectKind::Git, Path::new(&w.path), i));
        crate::folder::owner(worktrees, dir)
    }
}

/// Starts the jobs thread, which takes the messages sent to `rx`. `me` is
/// the sender of that queue, for the thread's own follow-ups.
pub fn spawn(
    shared: Weak<Shared>,
    global: Sender<GlobalMsg>,
    me: Sender<JobsMsg>,
    rx: Receiver<JobsMsg>,
) {
    let _ = thread::Builder::new()
        .name("chasmd-jobs".into())
        .spawn(move || Worker::new(shared, global, me).run(&rx));
}

/// This user's processes.
#[cfg(windows)]
fn read_table() -> Option<Table> {
    None
}
#[cfg(unix)]
fn read_table() -> Option<Table> {
    match sample::processes() {
        Ok(procs) => {
            // SAFETY: no preconditions.
            let uid = unsafe { libc::geteuid() };
            Some(Table::new(
                procs.into_iter().filter(|p| p.uid == uid).collect(),
            ))
        }
        Err(e) => {
            eprintln!("chasmd: cannot list processes: {e}");
            None
        }
    }
}

/// `path` with symlinks resolved in the part of it that still exists, as
/// the kernel names a directory a process works in.
fn real_path(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(real) = chasm_core::os::canonicalize(at) {
            return rest.iter().rev().fold(real, |p, c| p.join(c));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                at = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

/// A job's identity across samples: its naming process's pid and start,
/// whatever role it has.
type JobKey = (i32, u64);

struct Worker {
    shared: Weak<Shared>,
    global: Sender<GlobalMsg>,
    /// This thread's own channel, which probes and listings answer on.
    me: Sender<JobsMsg>,
    subs: Vec<(Arc<Conn>, SubId)>,
    /// Each connection's watched worktrees, whether it watches all, and
    /// whether it shows ports.
    watches: HashMap<ConnId, (Vec<WorktreeRef>, bool, bool)>,
    dismissed: HashSet<(i32, u64)>,
    counters: Counters,
    tracks: HashMap<JobKey, Track>,
    /// Commands by process and the name it had when read: an exec reads
    /// again.
    commands: HashMap<(i32, u64), (String, String)>,
    args: Option<ArgsReader>,
    pi_mcp: mcp::PiConfigs,
    /// The strays the last full sample found: pid, start, worktree.
    strays: Vec<(i32, u64, WorktreeRef)>,
    /// The processes the last full sample found are never strays nor
    /// part of one, by pid and start.
    never: Vec<(i32, u64)>,
    owners: Owners,
    owners_rev: Option<u64>,
    /// Each agent's attached run, as the last sample read them.
    runs: HashMap<SessionId, RunSeq>,
    /// Each terminal's attached run.
    terminal_runs: HashMap<TerminalId, String>,
    listen: ListenReader,
    /// The listeners each job's processes had when last read, with the
    /// address each is bound to.
    listeners: HashMap<JobKey, Vec<ListenerKey>>,
    probes: HashMap<ListenerKey, Probe>,
    generation: u64,
    routes: routes::Routes,
    fresh_owners: bool,
    /// Probes running.
    probing: usize,
    /// Each project's removed worktrees, once listed.
    gone: HashMap<ProjectId, Vec<Gone>>,
    /// Projects whose removed worktrees are being listed.
    listing: HashSet<ProjectId>,
    /// Each project's worktrees at the last full sample.
    live: HashMap<ProjectId, HashSet<String>>,
    /// Projects that lost a worktree since their removed ones were
    /// listed.
    stale: HashSet<ProjectId>,
    /// Projects beside whose worktrees a process's working directory was
    /// deleted, at the last full sample: only theirs are listed.
    orphaned: HashSet<ProjectId>,
    /// The directories that held worktrees each project lost.
    lost_dirs: HashMap<ProjectId, HashSet<PathBuf>>,
    latest: Option<JobsSnapshot>,
    last_published: Option<JobsSnapshot>,
    cpus: u32,
    memory: u64,
    limits: Thresholds,
    next_full: Instant,
    next_fast: Instant,
    next_ports: Instant,
}

impl Worker {
    fn new(shared: Weak<Shared>, global: Sender<GlobalMsg>, me: Sender<JobsMsg>) -> Self {
        let cpus = sample::logical_cpus().unwrap_or(0);
        let memory = sample::memory_size().unwrap_or(0);
        let now = Instant::now();
        Self {
            shared,
            global,
            me,
            subs: Vec::new(),
            watches: HashMap::new(),
            dismissed: HashSet::new(),
            counters: Counters::default(),
            tracks: HashMap::new(),
            commands: HashMap::new(),
            args: ArgsReader::new().ok(),
            pi_mcp: mcp::PiConfigs::default(),
            strays: Vec::new(),
            never: Vec::new(),
            owners: Owners::default(),
            owners_rev: None,
            runs: HashMap::new(),
            terminal_runs: HashMap::new(),
            listen: ListenReader::default(),
            listeners: HashMap::new(),
            probes: HashMap::new(),
            generation: 0,
            routes: routes::Routes::default(),
            fresh_owners: false,
            probing: 0,
            gone: HashMap::new(),
            listing: HashSet::new(),
            stale: HashSet::new(),
            orphaned: HashSet::new(),
            lost_dirs: HashMap::new(),
            live: HashMap::new(),
            latest: None,
            last_published: None,
            cpus,
            memory,
            limits: Thresholds::for_host(cpus, memory),
            next_full: now,
            next_fast: now + FAST,
            next_ports: now + PORTS,
        }
    }

    fn run(mut self, rx: &Receiver<JobsMsg>) {
        // Its own sender keeps the channel open: it ends with chasmd.
        while self.shared.strong_count() > 0 {
            let mut wake = self.next_full;
            if self.watching() {
                wake = wake.min(self.next_fast);
            }
            if self.showing_ports() {
                wake = wake.min(self.next_ports);
            }
            if let Some(due) = self.next_probe() {
                wake = wake.min(due);
            }
            match rx.recv_timeout(wake.saturating_duration_since(Instant::now())) {
                Ok(JobsMsg::Shutdown) => return,
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            let now = Instant::now();
            if now >= self.next_full {
                self.tick(true);
            } else if self.watching() && now >= self.next_fast {
                self.tick(false);
            }
            if self.showing_ports() && Instant::now() >= self.next_ports {
                self.read_ports();
            }
            if self.next_probe().is_some_and(|due| due <= Instant::now()) {
                self.start_probes();
            }
        }
    }

    /// When the next waiting probe is due, while one more can run.
    fn next_probe(&self) -> Option<Instant> {
        if self.probing >= PROBES_AT_ONCE {
            return None;
        }
        (self.probes.values())
            .filter_map(|p| match p {
                Probe::Waiting { due, .. } => Some(*due),
                _ => None,
            })
            .min()
    }

    fn watching(&self) -> bool {
        self.watches
            .values()
            .any(|(w, all, _)| *all || !w.is_empty())
    }

    fn showing_ports(&self) -> bool {
        self.watches.values().any(|(_, _, ports)| *ports)
    }

    fn handle(&mut self, msg: JobsMsg) {
        match msg {
            JobsMsg::Subscribe { conn, sub } => {
                let snapshot = match &self.latest {
                    Some(latest) => TopicSnapshot::Jobs {
                        snapshot: Box::new(latest.clone()),
                    },
                    None => TopicSnapshot::Building {},
                };
                if conn.subscribe(sub, snapshot) {
                    self.subs.push((conn, sub));
                }
            }
            JobsMsg::Unsubscribe { conn, sub } => {
                if let Some(at) = self
                    .subs
                    .iter()
                    .position(|(c, s)| c.id == conn && *s == sub)
                {
                    let (conn, sub) = self.subs.remove(at);
                    conn.unsubscribe(sub);
                }
            }
            JobsMsg::Closed(conn) => {
                self.subs.retain(|(c, _)| c.id != conn);
                self.watches.remove(&conn);
            }
            JobsMsg::Watch {
                conn,
                worktrees,
                all,
                ports,
            } => {
                let covered = |w: &WorktreeRef| {
                    self.watches
                        .values()
                        .any(|(ws, all, _)| *all || ws.contains(w))
                };
                let all_before = self.watches.values().any(|(_, all, _)| *all);
                let new = (all && !all_before) || worktrees.iter().any(|w| !covered(w));
                let ports_new = ports && !self.showing_ports();
                self.watches.insert(conn, (worktrees, all, ports));
                // What a watcher just asked for shows fresh at once.
                if new {
                    self.next_fast = Instant::now();
                }
                if ports_new {
                    self.next_ports = Instant::now();
                }
            }
            JobsMsg::Dismiss {
                pid,
                start_us,
                ack: (conn, action_id),
            } => {
                self.dismissed.insert((pid, start_us));
                if let Some(latest) = &mut self.latest {
                    for job in &mut latest.jobs {
                        if job.pid == pid && job.start_us == start_us {
                            job.runaway = None;
                            job.dismissed = true;
                        }
                    }
                    self.publish();
                }
                conn.push_global(ServerMsg::Ack {
                    action_id,
                    result: ActResult::Done {
                        created: None,
                        draft_rev: None,
                    },
                });
            }
            JobsMsg::Latest { fresh, reply } => {
                if fresh {
                    self.tick(true);
                }
                let _ = reply.send(self.latest.clone());
            }
            JobsMsg::Shutdown => unreachable!(),
            JobsMsg::Probed {
                listener,
                generation,
                answer,
            } => {
                self.probing = self.probing.saturating_sub(1);
                if let Some(probe) = self.probes.get_mut(&listener) {
                    let (tries, web, ownership_delay) = match *probe {
                        Probe::Running {
                            tries,
                            web,
                            ownership_delay,
                            generation: expected,
                        } if expected == generation => (tries, web, ownership_delay),
                        _ => return,
                    };
                    *probe = match answer {
                        probe::Answer::Web if listener.live() => Probe::Verified,
                        probe::Answer::Web if listener.socket == 0 => Probe::Done(Some(true)),
                        probe::Answer::Unowned | probe::Answer::Web => {
                            let web = web || answer == probe::Answer::Web;
                            if ownership_delay > LAST_OWNERSHIP_DELAY {
                                Probe::Done(web.then_some(true))
                            } else {
                                Probe::Waiting {
                                    due: Instant::now() + ownership_delay,
                                    ownership_delay: ownership_delay * 2,
                                    tries,
                                    web,
                                }
                            }
                        }
                        probe::Answer::Other => Probe::Done(Some(false)),
                        probe::Answer::Unsure => match PROBE_AGAIN.get(tries) {
                            Some(after) => Probe::Waiting {
                                due: Instant::now() + *after,
                                ownership_delay,
                                tries: tries + 1,
                                web,
                            },
                            None => Probe::Done(web.then_some(true)),
                        },
                    };
                    if matches!(probe, Probe::Verified) {
                        self.refresh_owners();
                    }
                    if self.reapply_ports() {
                        self.publish();
                    }
                }
                self.start_probes();
            }
            JobsMsg::Resolve {
                pid,
                start_us,
                reply,
            } => {
                let _ = reply.send(self.resolve(pid, start_us));
            }
            JobsMsg::Resample => {
                self.next_full = Instant::now();
            }
            JobsMsg::Gone { project, worktrees } => {
                self.listing.remove(&project);
                // One that can't be listed is asked again once it loses a
                // worktree.
                let list = worktrees.unwrap_or_default();
                let same = (self.gone.get(&project)).is_some_and(|before| {
                    before
                        .iter()
                        .map(|g| &g.worktree)
                        .eq(list.iter().map(|g| &g.worktree))
                });
                // Its processes find their worktree at a full sample.
                if !list.is_empty() && !same {
                    self.next_full = Instant::now();
                }
                self.gone.insert(project, list);
            }
        }
    }

    /// Samples every job if `full`, else the watched worktrees' jobs.
    fn tick(&mut self, full: bool) {
        let started = Instant::now();
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        if !shared.state().global_blockers().is_empty() {
            self.withdraw();
            // Watched or not, nothing is sampled before then.
            self.next_full = started + BLOCKED_RETRY;
            self.next_fast = self.next_full;
            self.next_ports = self.next_full;
            return;
        }
        // Everything, until there is a first snapshot to keep numbers of.
        let full = full || self.latest.is_none();
        self.next_fast = started + FAST;
        if full {
            self.next_full = started + FULL;
            self.next_ports = started + PORTS;
        }
        let roots = self.roots(&shared);
        drop(shared);
        // Before the table: a process missing from it started after.
        let now = Now {
            steady_ms: sample::monotonic_ms(),
            wall_ms: crate::now_ms(),
        };
        let Some(table) = read_table() else {
            self.withdraw();
            return;
        };
        let (mut grouped, claimed) = self.group(&table, &roots);
        if full {
            self.find_strays(&table, &claimed);
            self.list_gone();
        }
        grouped.extend(self.stray_jobs(&table, &claimed));

        let alive = |pid: i32, start: u64| table.get(pid).is_some_and(|p| p.start_us == start);
        self.counters.prune(&alive);
        self.dismissed.retain(|&(pid, start)| alive(pid, start));
        if full {
            self.commands.retain(|&(pid, start), _| alive(pid, start));
        }

        let all = full || self.watches.values().any(|(_, all, _)| *all);
        // Measuring every job reads its ports too.
        if all {
            self.next_ports = started + PORTS;
        }
        let watched: HashSet<WorktreeRef> = self
            .watches
            .values()
            .flat_map(|(w, _, _)| w.iter().cloned())
            .collect();
        let in_sample =
            |w: &Option<WorktreeRef>| all || w.as_ref().is_some_and(|w| watched.contains(w));
        self.sweep(&table, &grouped, |g| in_sample(&g.worktree), false);
        let sampled: Vec<Grouped> = grouped
            .into_iter()
            .filter(|g| in_sample(&g.worktree))
            .collect();
        let mut jobs: Vec<Job> = sampled
            .iter()
            .filter_map(|g| self.measure(&table, g, now))
            .collect();
        let keys: HashSet<JobKey> = jobs.iter().map(|j| (j.pid, j.start_us)).collect();
        if full {
            self.tracks.retain(|k, _| keys.contains(k));
            self.listeners.retain(|k, _| keys.contains(k));
        } else if let Some(latest) = &self.latest {
            // The rest keep the numbers of their last sample.
            jobs.extend(
                latest
                    .jobs
                    .iter()
                    .filter(|j| !in_sample(&j.worktree) && !keys.contains(&(j.pid, j.start_us)))
                    .cloned(),
            );
        }
        jobs.sort_by_key(|j| matches!(j.role, JobRole::Stray {}));
        self.latest = Some(JobsSnapshot {
            sampled_at_ms: now.wall_ms,
            daemon_footprint: sample::usage(std::process::id() as i32).map(|u| u.footprint),
            host: Host {
                cpus: self.cpus,
                memory: self.memory,
                used: sample::memory_used(),
                pressure: sample::memory_pressure().map(|p| match p {
                    Pressure::Normal => MemoryPressure::Normal {},
                    Pressure::Warning => MemoryPressure::Elevated {},
                    Pressure::Critical => MemoryPressure::Critical {},
                }),
            },
            removed: self.removed(&jobs),
            jobs,
        });
        self.reapply_ports();
        self.publish();
        self.start_probes();
        let took = started.elapsed();
        if took > Duration::from_millis(250) {
            eprintln!(
                "chasmd: sampling {} jobs took {} ms",
                self.latest.as_ref().map_or(0, |l| l.jobs.len()),
                took.as_millis()
            );
        }
    }

    /// Finds the jobs chasm started again and reads their ports: a new one
    /// with ports is sampled, and jobs gone are dropped. Tells
    /// subscribers only if that changed the snapshot.
    fn read_ports(&mut self) {
        let started = Instant::now();
        self.next_ports = started + PORTS;
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        if self.latest.is_none() || !shared.state().global_blockers().is_empty() {
            self.withdraw();
            return;
        }
        let roots = self.roots(&shared);
        drop(shared);
        let Some(table) = read_table() else {
            self.withdraw();
            return;
        };
        let (mut grouped, claimed) = self.group(&table, &roots);
        grouped.extend(self.stray_jobs(&table, &claimed));
        self.sweep(&table, &grouped, |_| false, true);
        let mut latest = self.latest.take().expect("checked above");
        let before = latest.jobs.len();
        let alive = |pid: i32, start: u64| table.get(pid).is_some_and(|p| p.start_us == start);
        latest.jobs.retain(|j| alive(j.pid, j.start_us));
        let changed = latest.jobs.len() != before;
        if changed {
            latest.removed = self.removed(&latest.jobs);
        }
        self.latest = Some(latest);
        if self.reapply_ports() || changed {
            self.publish();
        }
        self.start_probes();
        let took = started.elapsed();
        if took > Duration::from_millis(250) {
            eprintln!("chasmd: reading ports took {} ms", took.as_millis());
        }
    }

    fn refresh_owners(&mut self) {
        let (tx, rx) = mpsc::channel();
        self.fresh_owners = false;
        if self
            .global
            .send(GlobalMsg::JobOwners {
                known_rev: self.owners_rev,
                reply: tx,
            })
            .is_ok()
            && let Ok(answer) = rx.recv_timeout(OWNERS_WAIT)
        {
            self.fresh_owners = true;
            if let Some((rev, owners)) = answer {
                self.owners_rev = Some(rev);
                self.owners = owners;
            }
        }
    }

    /// The agents' and terminals' processes chasm started, owned as the
    /// global actor last said; its last answer stands if it doesn't
    /// answer in time.
    fn roots(&mut self, shared: &Shared) -> Vec<Root> {
        self.refresh_owners();
        let runs: Vec<(String, String, ShimKind, i32, Option<u64>)> = shared
            .state()
            .runs
            .values()
            .filter_map(|r| match (r.kind, &r.state) {
                (Some(kind), RunState::Attached { child_pid }) => Some((
                    r.session_id.clone(),
                    r.run_id.clone(),
                    kind,
                    *child_pid,
                    r.child_start_us,
                )),
                _ => None,
            })
            .collect();
        let mut roots = Vec::new();
        self.runs.clear();
        self.terminal_runs.clear();
        for (owner, run, kind, child, start_us) in runs {
            let root = match kind {
                ShimKind::Agent => {
                    let Some((session, cwd, _, harness)) = self
                        .owners
                        .sessions
                        .iter()
                        .find(|(s, ..)| s.to_string() == owner)
                    else {
                        continue;
                    };
                    // Pi starts its MCP servers in sessions of their own,
                    // as configured for Pi's own environment.
                    let mcp = match harness {
                        Harness::Pi => (self.args.as_mut())
                            .and_then(|r| r.env(child))
                            .map(|env| self.pi_mcp.servers(&env, cwd))
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    if let Some(run) = crate::source::parse_run(&run) {
                        self.runs.insert(*session, run);
                    }
                    Root {
                        owner: JobOwner::Agent { session: *session },
                        shell: false,
                        harness: Some(*harness),
                        child,
                        start_us,
                        worktree: self
                            .owners
                            .worktree_of(cwd)
                            .map(|i| self.owners.worktrees[i].clone()),
                        mcp,
                    }
                }
                ShimKind::Pty => {
                    let Some((terminal, worktree)) = self
                        .owners
                        .terminals
                        .iter()
                        .find(|(t, _)| t.to_string() == owner)
                    else {
                        continue;
                    };
                    self.terminal_runs.insert(*terminal, run.clone());
                    Root {
                        owner: JobOwner::Terminal {
                            terminal: *terminal,
                        },
                        shell: true,
                        harness: None,
                        child,
                        start_us,
                        worktree: Some(worktree.clone()),
                        mcp: Vec::new(),
                    }
                }
            };
            roots.push(root);
        }
        roots
    }

    /// The jobs under `roots` and every pid they hold, as
    /// [`classify::group`] finds them.
    fn group(&mut self, table: &Table, roots: &[Root]) -> (Vec<Grouped>, HashSet<i32>) {
        let args = &mut self.args;
        classify::group(table, roots, sample::sid, |pid| args.as_mut()?.args(pid))
    }

    /// The job process `pid`, started at `start_us`, is in now.
    fn resolve(&mut self, pid: i32, start_us: u64) -> Resolved {
        let Some(shared) = self.shared.upgrade() else {
            return Resolved::Unknown;
        };
        if !shared.state().global_blockers().is_empty() {
            return Resolved::Unknown;
        }
        let roots = self.roots(&shared);
        drop(shared);
        let Some(table) = read_table() else {
            return Resolved::Unknown;
        };
        if !table
            .get(pid)
            .is_some_and(|p| p.start_us == start_us && !p.zombie)
        {
            return Resolved::Gone;
        }
        let (mut grouped, claimed) = self.group(&table, &roots);
        grouped.extend(self.stray_jobs(&table, &claimed));
        // chasmd and what runs it; the shims it runs are among the roots.
        let me = std::process::id() as i32;
        let mut protected: HashSet<i32> = HashSet::from([me]);
        let mut up = table.get(me).map(|p| p.ppid);
        while let Some(pid) = up.filter(|&p| p > 1 && protected.insert(p)) {
            up = table.get(pid).map(|p| p.ppid);
        }
        let mut kept_groups: HashSet<i32> = table.get(me).map(|p| p.pgid).into_iter().collect();
        for root in &roots {
            if let Some(child) =
                (table.get(root.child)).filter(|c| root.start_us.is_none_or(|s| s == c.start_us))
            {
                protected.extend([child.pid, child.ppid]);
                kept_groups.insert(child.pgid);
                if let Some(shim) = table.get(child.ppid) {
                    kept_groups.insert(shim.pgid);
                }
            }
        }
        // What is never a stray, such as a terminal's shell a stray's
        // process runs below.
        protected.extend(self.never_in(&table));
        let Some(g) = grouped.iter().find(|g| g.members.contains(&pid)) else {
            return Resolved::Unknown;
        };
        // Every other job's, which what this one started may have become.
        for o in &grouped {
            if !std::ptr::eq(o, g) || matches!(o.role, JobRole::Runtime {} | JobRole::Shell {}) {
                protected.extend(&o.members);
            }
        }
        let Some(anchor) = table.get(g.anchor) else {
            return Resolved::Unknown;
        };
        let mut members: Vec<i32> = g.members.clone();
        // The rest of a group chasm started, such as a process that left
        // its parent: never a stray's, whose group may be another
        // program's.
        let pgid = anchor.pgid;
        let own_group = g.owner != (JobOwner::Stray {}) && pgid > 1 && !kept_groups.contains(&pgid);
        if own_group {
            for p in &table.procs {
                if p.pgid == pgid
                    && !p.zombie
                    && !protected.contains(&p.pid)
                    && !members.contains(&p.pid)
                {
                    members.push(p.pid);
                }
            }
        }
        let members = (members.into_iter())
            .filter(|p| !protected.contains(p))
            .filter_map(|p| table.get(p).map(|q| (p, q.start_us)))
            .collect();
        let (run, terminal_run) = match &g.owner {
            JobOwner::Agent { session } => (self.runs.get(session).copied(), None),
            JobOwner::Terminal { terminal } => (None, self.terminal_runs.get(terminal).cloned()),
            JobOwner::Stray {} => (None, None),
        };
        let (pid, start_us) = (anchor.pid, anchor.start_us);
        let shown = (self.latest.iter().flat_map(|l| &l.jobs))
            .find(|j| j.pid == pid && j.start_us == start_us)
            .map(|j| j.command.clone());
        let command = match shown {
            Some(command) => command,
            None => {
                let names = g.names.and_then(|n| table.get(n)).unwrap_or(anchor);
                self.command(names, g.role)
            }
        };
        Resolved::Job(Target {
            owner: g.owner.clone(),
            role: g.role,
            run,
            terminal_run,
            pid,
            start_us,
            pgid,
            command,
            members,
            group: own_group.then_some(pgid),
            protected,
        })
    }

    /// The strays the last full sample found, as they run in `table`,
    /// short of the processes `claimed` and those never part of one.
    fn stray_jobs(&self, table: &Table, claimed: &HashSet<i32>) -> Vec<Grouped> {
        let (seeds, worktrees) = classify::stray_seeds(&self.strays, table);
        let mut taken = claimed.clone();
        taken.extend(self.never_in(table));
        classify::strays(table, &taken, &seeds, &worktrees)
    }

    /// Those of [`Self::never`] still running in `table`.
    fn never_in<'a>(&'a self, table: &'a Table) -> impl Iterator<Item = i32> + 'a {
        (self.never.iter())
            .filter(|&&(pid, start)| table.get(pid).is_some_and(|p| p.start_us == start))
            .map(|&(pid, _)| pid)
    }

    /// Looks for processes chasm didn't start working in its worktrees:
    /// this user's, not chasmd's own nor its ancestors', nor tmux's and
    /// workmux's own ([`classify::never_stray`]).
    fn find_strays(&mut self, table: &Table, claimed: &HashSet<i32>) {
        self.strays.clear();
        self.never.clear();
        self.orphaned.clear();
        if self.owners.worktrees.is_empty() {
            return;
        }
        let mut beside: Option<Vec<(PathBuf, ProjectId)>> = None;
        let mut never = Vec::new();
        let me = std::process::id() as i32;
        let mut spared: HashSet<i32> = table.tree(me).into_iter().collect();
        let mut up = table.get(me).map(|p| p.ppid);
        while let Some(pid) = up.filter(|&p| p > 1 && spared.insert(p)) {
            up = table.get(pid).map(|p| p.ppid);
        }
        for p in &table.procs {
            if p.zombie || claimed.contains(&p.pid) || spared.contains(&p.pid) {
                continue;
            }
            let Some(cwd) = sample::cwd(p.pid) else {
                continue;
            };
            let w = self.worktree_at(&cwd);
            let known_gone = w
                .as_ref()
                .is_some_and(|w| !self.owners.worktrees.contains(w));
            // A deleted directory may be a removed worktree not yet listed.
            if !known_gone && !cwd.exists() {
                let beside = beside.get_or_insert_with(|| self.removal_dirs());
                for (dir, project) in beside.iter() {
                    if cwd.starts_with(dir) {
                        self.orphaned.insert(project.clone());
                    }
                }
            }
            let Some(w) = w else { continue };
            let args = &mut self.args;
            match classify::never_stray(p, || args.as_mut().and_then(|r| r.args(p.pid))) {
                None => self.strays.push((p.pid, p.start_us, w)),
                Some(Never::Itself) => never.push(p.pid),
                Some(Never::Tree) => never.extend(table.tree(p.pid)),
            }
        }
        let never: HashSet<i32> = never.into_iter().collect();
        self.strays.retain(|(pid, _, _)| !never.contains(pid));
        self.never = (never.into_iter())
            .filter_map(|pid| table.get(pid).map(|p| (pid, p.start_us)))
            .collect();
    }

    /// Where each project's removed worktrees would be: inside its live
    /// ones, beside its linked ones, in `<main>__worktrees`, and beside
    /// those it lost. Never beside its main worktree, which other
    /// repositories share.
    fn removal_dirs(&self) -> Vec<(PathBuf, ProjectId)> {
        let mut dirs = Vec::new();
        for w in &self.owners.worktrees {
            let path = Path::new(&w.path);
            dirs.push((real_path(path), w.project.clone()));
            if path.join(".git").is_file() {
                if let Some(parent) = path.parent() {
                    dirs.push((real_path(parent), w.project.clone()));
                }
            } else {
                let beside = PathBuf::from(format!("{}__worktrees", w.path));
                dirs.push((real_path(&beside), w.project.clone()));
            }
        }
        for (project, lost) in &self.lost_dirs {
            dirs.extend(lost.iter().map(|d| (d.clone(), project.clone())));
        }
        dirs
    }

    /// The worktree holding `dir`, live or removed: the deepest, a live
    /// one where both are at the same path.
    fn worktree_at(&self, dir: &Path) -> Option<WorktreeRef> {
        let live = self
            .owners
            .worktree_of(dir)
            .map(|i| &self.owners.worktrees[i]);
        let gone = (self.gone.values().flatten())
            .filter(|g| dir.starts_with(&g.real))
            .max_by_key(|g| g.real.as_os_str().len());
        match (live, gone) {
            (Some(l), Some(g)) if g.real.as_os_str().len() > l.path.len() => {
                Some(g.worktree.worktree.clone())
            }
            (Some(l), _) => Some(l.clone()),
            (None, Some(g)) => Some(g.worktree.worktree.clone()),
            (None, None) => None,
        }
    }

    /// Reads a job's processes and adds the sample to its track.
    fn measure(&mut self, table: &Table, g: &Grouped, now: Now) -> Option<Job> {
        let anchor = table.get(g.anchor)?;
        let mut readings = Vec::with_capacity(g.members.len());
        let mut procs = Vec::with_capacity(g.members.len());
        for &pid in &g.members {
            let Some(p) = table.get(pid) else { continue };
            let Some(usage) = sample::usage(pid) else {
                continue;
            };
            readings.push(Reading {
                pid,
                parent: (p.ppid, table.get(p.ppid).map_or(0, |pp| pp.start_us)),
                start_us: p.start_us,
                usage,
            });
            procs.push(JobProc {
                pid,
                name: p.name.clone(),
                footprint: usage.footprint,
            });
        }
        let footprint = procs.iter().map(|p| p.footprint).sum();
        let key = (anchor.pid, anchor.start_us);
        let dismissed = self.dismissed.contains(&(anchor.pid, anchor.start_us));
        let spared = dismissed || self.spared(g, anchor, now);
        let track = self.tracks.entry(key).or_default();
        let ran = self.counters.advance(&readings, track.last_us);
        let figures = track.sample(now, ran, footprint, spared, &self.limits);
        let names = g.names.and_then(|n| table.get(n)).unwrap_or(anchor);
        let command = self.command(names, g.role);
        let run = match &g.owner {
            JobOwner::Agent { session } => self.runs.get(session).copied(),
            _ => None,
        };
        Some(Job {
            owner: g.owner.clone(),
            worktree: g.worktree.clone(),
            role: g.role,
            run,
            pid: anchor.pid,
            start_us: anchor.start_us,
            pgid: anchor.pgid,
            command,
            procs,
            cpu: figures.cpu,
            cpu5: figures.cpu5,
            footprint,
            growing: figures.growing,
            runaway: figures.runaway,
            dismissed,
            ports: Vec::new(),
        })
    }

    /// Rebuild listener ownership from the current groups, including
    /// cached jobs outside a partial sample. Only an unchanged binding in
    /// the same job and checkout can inherit a completed or pending probe.
    fn sweep(
        &mut self,
        table: &Table,
        groups: &[Grouped],
        measuring: impl Fn(&Grouped) -> bool,
        all_ports: bool,
    ) {
        self.listen.begin_sweep();
        let ambiguous = self.ambiguous_targets();
        let previous = std::mem::take(&mut self.listeners);
        let mut probes = std::mem::take(&mut self.probes);
        let owners: HashMap<_, _> = self
            .latest
            .iter()
            .flat_map(|s| &s.jobs)
            .map(|j| ((j.pid, j.start_us), &j.worktree))
            .collect();
        for g in groups {
            if g.role == (JobRole::Runtime {}) {
                continue;
            }
            let Some(anchor) = table.get(g.anchor) else {
                continue;
            };
            let key = (anchor.pid, anchor.start_us);
            if !all_ports && !measuring(g) && !previous.contains_key(&key) {
                continue;
            }
            let same = owners.get(&key).is_some_and(|tree| **tree == g.worktree);
            let mut found: Vec<ListenerKey> = Vec::new();
            for &pid in &g.members {
                let Some(p) = table.get(pid) else { continue };
                let Some(listeners) = self.listen.sockets(pid) else {
                    continue;
                };
                if listeners.is_empty() || sample::start_us(pid) != Some(p.start_us) {
                    continue;
                }
                for (socket, l) in listeners {
                    found.push(ListenerKey {
                        pid,
                        start: p.start_us,
                        port: l.port,
                        addr: l.addr,
                        socket,
                    });
                }
            }
            if found.is_empty() {
                continue;
            }
            if !same && !measuring(g) {
                self.next_full = Instant::now();
                continue;
            }
            for &l in &found {
                let old = if same && previous.get(&key).is_some_and(|held| held.contains(&l)) {
                    probes.remove(&l)
                } else {
                    None
                };
                self.probes.entry(l).or_insert_with(|| {
                    old.unwrap_or(Probe::Waiting {
                        due: Instant::now(),
                        ownership_delay: PROBE_AGAIN[0],
                        tries: 0,
                        web: false,
                    })
                });
            }
            self.listeners.insert(key, found);
        }
        self.retry_unshadowed(ambiguous);
    }

    fn ambiguous_targets(&self) -> HashSet<std::net::SocketAddr> {
        let mut targets = HashSet::new();
        self.listeners
            .values()
            .flatten()
            .map(|l| l.target())
            .filter(|target| !targets.insert(*target))
            .collect()
    }

    fn retry_unshadowed(&mut self, previous: HashSet<std::net::SocketAddr>) {
        if previous.is_empty() {
            return;
        }
        let current = self.ambiguous_targets();
        for (listener, probe) in &mut self.probes {
            if previous.contains(&listener.target()) && !current.contains(&listener.target()) {
                let web = match *probe {
                    Probe::Verified | Probe::Done(Some(false)) => continue,
                    Probe::Done(web) => web == Some(true),
                    Probe::Waiting { web, .. } | Probe::Running { web, .. } => web,
                };
                *probe = Probe::Waiting {
                    due: Instant::now(),
                    ownership_delay: PROBE_AGAIN[0],
                    tries: 0,
                    web,
                };
            }
        }
    }

    /// A job's ports from its listeners, each port once: whether it
    /// serves a page as any probe of it found.
    fn ports_of(&self, listeners: &[ListenerKey]) -> Vec<Port> {
        let mut ports: Vec<Port> = Vec::new();
        for listener in listeners {
            let web = match self.probes.get(listener) {
                Some(
                    Probe::Verified
                    | Probe::Waiting { web: true, .. }
                    | Probe::Running { web: true, .. },
                ) => Some(true),
                Some(Probe::Done(web)) => *web,
                _ => None,
            };
            match ports.iter_mut().find(|p| p.port == listener.port) {
                Some(p) => p.web = p.web.max(web),
                None => ports.push(Port {
                    port: listener.port,
                    web,
                    named_url: None,
                }),
            }
        }
        ports.sort_by_key(|p| (p.web != Some(true), p.port));
        ports
    }

    /// Updates the latest snapshot's ports with what probes found since:
    /// whether that changed any.
    fn reapply_ports(&mut self) -> bool {
        let Some(mut latest) = self.latest.take() else {
            return false;
        };
        let before: Vec<_> = latest
            .jobs
            .iter_mut()
            .map(|job| {
                let found = self
                    .listeners
                    .get(&(job.pid, job.start_us))
                    .map_or(&[][..], Vec::as_slice);
                std::mem::replace(&mut job.ports, self.ports_of(found))
            })
            .collect();
        self.reconcile(&mut latest.jobs);
        let changed = latest
            .jobs
            .iter()
            .zip(before)
            .any(|(j, ports)| j.ports != ports);
        self.latest = Some(latest);
        changed
    }

    /// Starts the probes that are due, up to [`PROBES_AT_ONCE`] running.
    fn start_probes(&mut self) {
        let now = Instant::now();
        let mut due: Vec<_> = (self.probes.iter())
            .filter_map(|(k, p)| match p {
                Probe::Waiting {
                    due,
                    tries,
                    web,
                    ownership_delay,
                } if *due <= now => Some((*due, *k, *tries, *web, *ownership_delay)),
                _ => None,
            })
            .collect();
        due.sort_unstable();
        for (_, listener, tries, web, ownership_delay) in due {
            if self.probing >= PROBES_AT_ONCE {
                return;
            }
            self.generation += 1;
            let generation = self.generation;
            let me = self.me.clone();
            let spawned = thread::Builder::new()
                .name("chasmd-probe".into())
                .spawn(move || {
                    // Its slot is given back whatever happens.
                    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        listener.discover()
                    }))
                    .unwrap_or(probe::Answer::Unsure);
                    let _ = me.send(JobsMsg::Probed {
                        listener,
                        generation,
                        answer,
                    });
                });
            if spawned.is_ok() {
                self.probing += 1;
                self.probes.insert(
                    listener,
                    Probe::Running {
                        tries,
                        ownership_delay,
                        generation,
                        web,
                    },
                );
            }
        }
    }

    /// The removed worktrees `jobs` work in: not those made again.
    fn removed(&self, jobs: &[Job]) -> Vec<GoneWorktree> {
        let mut out: Vec<GoneWorktree> = Vec::new();
        for job in jobs {
            let Some(w) = &job.worktree else { continue };
            if out.iter().any(|g| g.worktree == *w) || self.owners.worktrees.contains(w) {
                continue;
            }
            if let Some(g) = (self.gone.get(&w.project).into_iter().flatten())
                .find(|g| g.worktree.worktree == *w)
            {
                out.push(g.worktree.clone());
            }
        }
        out
    }

    /// Has the removed worktrees listed of each project a process was
    /// orphaned beside, unless they were listed before it last lost a
    /// worktree. A project with no such process runs no git for them.
    fn list_gone(&mut self) {
        let mut now: HashMap<ProjectId, HashSet<String>> = HashMap::new();
        for w in &self.owners.worktrees {
            now.entry(w.project.clone())
                .or_default()
                .insert(w.path.clone());
        }
        for (project, paths) in &now {
            let Some(before) = self.live.get(project) else {
                continue;
            };
            for lost in before.iter().filter(|p| !paths.contains(*p)) {
                self.stale.insert(project.clone());
                if let Some(parent) = Path::new(lost).parent() {
                    (self.lost_dirs.entry(project.clone()).or_default()).insert(real_path(parent));
                }
            }
        }
        self.live = now;
        let wanted: Vec<ProjectId> = (self.orphaned.iter())
            .filter(|p| !self.gone.contains_key(*p) || self.stale.contains(*p))
            .filter(|p| !self.listing.contains(*p))
            .cloned()
            .collect();
        for project in wanted {
            let (shared, me, asked) = (self.shared.clone(), self.me.clone(), project.clone());
            let spawned = thread::Builder::new()
                .name("chasmd-gone".into())
                .spawn(move || {
                    let worktrees = shared.upgrade().and_then(|shared| {
                        crate::worktree::removed_snapshots(&shared, &asked)
                            .inspect_err(|e| {
                                eprintln!(
                                    "chasmd: cannot list {}'s removed worktrees: {e}",
                                    asked.0
                                )
                            })
                            .ok()
                    });
                    let worktrees = worktrees.map(|list| {
                        list.into_iter()
                            .map(|(path, branch)| Gone {
                                real: real_path(Path::new(&path)),
                                worktree: GoneWorktree {
                                    worktree: WorktreeRef {
                                        project: asked.clone(),
                                        path,
                                    },
                                    branch,
                                },
                            })
                            .collect()
                    });
                    let _ = me.send(JobsMsg::Gone {
                        project: asked,
                        worktrees,
                    });
                });
            if spawned.is_ok() {
                self.stale.remove(&project);
                self.listing.insert(project);
            }
        }
    }

    /// Whether a job is not to be flagged, whatever it uses.
    fn spared(&self, g: &Grouped, anchor: &Proc, now: Now) -> bool {
        let started_ms = chasm_run::procs::started_wall_ms(anchor.start_us);
        match (&g.role, &g.owner) {
            (JobRole::Shell {}, _) => true,
            (JobRole::Foreground {}, _) => now.wall_ms - started_ms < FOREGROUND_GRACE_MS,
            (JobRole::Command {}, JobOwner::Agent { session }) => self
                .owners
                .sessions
                .iter()
                .find(|(s, ..)| s == session)
                .and_then(|(_, _, turn, _)| *turn)
                .is_some_and(|turn| started_ms >= turn - TURN_SLACK_MS),
            _ => false,
        }
    }

    /// What a job's naming process runs, as the user would name it.
    fn command(&mut self, anchor: &Proc, role: JobRole) -> String {
        let key = (anchor.pid, anchor.start_us);
        if let Some((name, command)) = self.commands.get(&key)
            && *name == anchor.name
        {
            return command.clone();
        }
        let Some(args) = self.args.as_mut().and_then(|r| r.args(anchor.pid)) else {
            return anchor.name.clone();
        };
        let command = match role {
            JobRole::Runtime {} | JobRole::Shell {} => classify::program(&args),
            _ => classify::command_line(&args),
        };
        let command = if command.is_empty() {
            anchor.name.clone()
        } else {
            command
        };
        self.commands
            .insert(key, (anchor.name.clone(), command.clone()));
        command
    }

    fn publish(&mut self) {
        let Some(latest) = &self.latest else { return };
        if self.subs.is_empty() {
            return;
        }
        if self
            .last_published
            .as_ref()
            .is_some_and(|prev| snapshot_unchanged(prev, latest))
        {
            return;
        }
        let encoded = chasm_protocol::queue::EncodedSnapshot::encode(&TopicSnapshot::Jobs {
            snapshot: Box::new(latest.clone()),
        });
        self.subs
            .retain(|(conn, sub)| conn.push_snapshot_encoded(*sub, encoded.clone()));
        self.last_published = Some(latest.clone());
    }
}

/// Whether two [`JobsSnapshot`]s have identical content, ignoring the sample
/// timestamp.
fn snapshot_unchanged(prev: &JobsSnapshot, next: &JobsSnapshot) -> bool {
    prev.daemon_footprint == next.daemon_footprint
        && prev.host == next.host
        && prev.removed == next.removed
        && prev.jobs == next.jobs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> Worker {
        let (global, _) = mpsc::channel();
        let (me, _) = mpsc::channel();
        Worker::new(Weak::new(), global, me)
    }

    fn at(project: &str, path: &str) -> WorktreeRef {
        WorktreeRef {
            project: ProjectId(project.into()),
            path: path.into(),
        }
    }

    fn gone(path: &str, branch: &str) -> Gone {
        Gone {
            real: path.into(),
            worktree: GoneWorktree {
                worktree: at("/code/web", path),
                branch: Some(branch.into()),
            },
        }
    }

    #[test]
    fn a_directory_is_in_the_deepest_worktree_live_or_removed() {
        let mut w = worker();
        w.owners.worktrees = vec![at("/code/web", "/code/web"), at("/code/web", "/code/wt/b")];
        w.gone.insert(
            ProjectId("/code/web".into()),
            vec![gone("/code/web/nested", "nested"), gone("/code/wt/b", "b")],
        );
        let of = |w: &Worker, dir: &str| {
            let at = w.worktree_at(Path::new(dir))?;
            let removed = w.removed(&[job_in(&at)]).len() == 1;
            Some((at.path, removed))
        };
        let live = |p: &str| Some((p.to_owned(), false));
        let removed = |p: &str| Some((p.to_owned(), true));
        assert_eq!(of(&w, "/code/web/src"), live("/code/web"));
        // Removed inside a live one.
        assert_eq!(of(&w, "/code/web/nested/x"), removed("/code/web/nested"));
        // A path removed and then made again is live.
        assert_eq!(of(&w, "/code/wt/b/src"), live("/code/wt/b"));
        assert_eq!(of(&w, "/elsewhere"), None);
        w.owners.worktrees.pop();
        assert_eq!(of(&w, "/code/wt/b/src"), removed("/code/wt/b"));
    }

    fn job_in(w: &WorktreeRef) -> Job {
        Job {
            owner: JobOwner::Stray {},
            worktree: Some(w.clone()),
            role: JobRole::Stray {},
            run: None,
            pid: 1,
            start_us: 1,
            pgid: 1,
            command: "node".into(),
            procs: Vec::new(),
            cpu: None,
            cpu5: None,
            footprint: 0,
            growing: false,
            runaway: None,
            dismissed: false,
            ports: Vec::new(),
        }
    }

    #[test]
    fn a_removed_path_resolves_what_is_left_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let real = fs_real(dir.path());
        let missing = dir.path().join("gone").join("deeper");
        assert_eq!(real_path(&missing), real.join("gone").join("deeper"));
    }

    fn fs_real(p: &Path) -> PathBuf {
        chasm_core::os::canonicalize(p).unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn ownership_failures_send_nothing_and_leave_http_retries_intact() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let pid = std::process::id() as i32;
        let (socket, l) = ListenReader::default()
            .sockets(pid)
            .unwrap()
            .into_iter()
            .find(|(_, l)| l.port == port)
            .unwrap();
        let listener = ListenerKey {
            pid,
            start: sample::start_us(pid).unwrap(),
            socket,
            port,
            addr: l.addr,
        };
        let peer = thread::spawn(move || {
            let mut buf = [0; 512];
            let mut shadow = server.accept().unwrap().0;
            assert_eq!(shadow.read(&mut buf).unwrap(), 0);
            let mut owner = server.accept().unwrap().0;
            let mut n = 0;
            while !buf[..n].ends_with(b"\r\n\r\n") {
                let count = owner.read(&mut buf[n..]).unwrap();
                assert_ne!(count, 0);
                n += count;
            }
            assert!(buf[..n].starts_with(b"GET /"));
            owner
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n")
                .unwrap();
            server
        });
        let wrong = ListenerKey {
            socket: if socket == 1 { 2 } else { 1 },
            ..listener
        };
        let denied = wrong.discover();
        assert_eq!(denied, probe::Answer::Unowned);
        let mut w = worker();
        let mut delay = PROBE_AGAIN[0];
        for generation in 1..=7 {
            w.probes.insert(
                listener,
                Probe::Running {
                    generation,
                    tries: 0,
                    web: false,
                    ownership_delay: delay,
                },
            );
            let answer = if generation == 7 {
                listener.discover()
            } else {
                denied
            };
            w.handle(JobsMsg::Probed {
                listener,
                generation,
                answer,
            });
            if generation < 7 {
                let Probe::Waiting {
                    due,
                    tries: 0,
                    ownership_delay,
                    ..
                } = w.probes[&listener]
                else {
                    panic!("exhausted HTTP retries")
                };
                assert!(due > Instant::now());
                assert_eq!(ownership_delay, delay * 2);
                delay = ownership_delay;
            }
        }
        let _server = peer.join().unwrap();
        assert!(matches!(w.probes[&listener], Probe::Verified));
    }

    #[test]
    fn persistent_ownership_failure_stops_probing() {
        let mut w = worker();
        let listener = ListenerKey {
            pid: 1,
            start: 1,
            port: 8080,
            addr: IpAddr::from([127, 0, 0, 1]),
            socket: 1,
        };
        let mut delay = PROBE_AGAIN[0];
        for generation in 1..=12 {
            w.probes.insert(
                listener,
                Probe::Running {
                    generation,
                    tries: 0,
                    web: false,
                    ownership_delay: delay,
                },
            );
            w.handle(JobsMsg::Probed {
                listener,
                generation,
                answer: probe::Answer::Unowned,
            });
            if let Probe::Waiting {
                ownership_delay, ..
            } = w.probes[&listener]
            {
                delay = ownership_delay;
            } else {
                break;
            }
        }
        assert!(w.next_probe().is_none());
        let shadow = ListenerKey {
            addr: IpAddr::from([0, 0, 0, 0]),
            socket: 2,
            ..listener
        };
        w.listeners.insert((1, 1), vec![listener, shadow]);
        let ambiguous = w.ambiguous_targets();
        w.retry_unshadowed(ambiguous.clone());
        assert!(w.next_probe().is_none());
        w.listeners.insert((1, 1), vec![listener]);
        w.retry_unshadowed(ambiguous);
        assert!(w.next_probe().is_some_and(|due| due <= Instant::now()));
    }

    #[test]
    fn refused_connection_has_no_http_classification() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        drop(server);
        assert_eq!(probe::checked(addr, |_| true), probe::Answer::Unowned);
    }

    #[test]
    fn late_answer_cannot_replace_a_new_probe() {
        let mut w = worker();
        let listener = ListenerKey {
            pid: 42,
            start: 1,
            port: 8080,
            addr: IpAddr::from([127, 0, 0, 1]),
            socket: 1,
        };
        w.probes.insert(
            listener,
            Probe::Running {
                generation: 2,
                ownership_delay: PROBE_AGAIN[0],
                tries: 0,
                web: false,
            },
        );
        w.probing = 2;
        w.handle(JobsMsg::Probed {
            listener,
            generation: 1,
            answer: probe::Answer::Web,
        });
        assert_eq!(w.probing, 1);
        assert!(matches!(
            w.probes[&listener],
            Probe::Running { generation: 2, .. }
        ));
        w.handle(JobsMsg::Probed {
            listener,
            generation: 2,
            answer: probe::Answer::Web,
        });
        assert!(w.next_probe().is_some());
    }

    #[test]
    fn snapshot_unchanged_ignores_timestamp_only() {
        let base = JobsSnapshot {
            sampled_at_ms: 1000,
            host: Host {
                cpus: 8,
                memory: 16 << 30,
                used: Some(8 << 30),
                pressure: Some(MemoryPressure::Normal {}),
            },
            daemon_footprint: Some(50 << 20),
            jobs: vec![job_in(&at("/code/web", "/code/web"))],
            removed: Vec::new(),
        };
        let mut same = base.clone();
        same.sampled_at_ms = 3000;
        assert!(snapshot_unchanged(&base, &same));

        let mut diff_job = same.clone();
        diff_job.jobs[0].footprint = 4096;
        assert!(!snapshot_unchanged(&base, &diff_job));

        let mut diff_host = same.clone();
        diff_host.host.used = Some(9 << 30);
        assert!(!snapshot_unchanged(&base, &diff_host));
    }
}
