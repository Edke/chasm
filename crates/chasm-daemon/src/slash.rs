//! The commands a prompt can name, listed before a session's agent reports
//! them: for a session whose agent hasn't started, or whose harness only
//! lists them when asked outside a run.
//!
//! chasmd starts the harness's agent in the session's directory with the
//! environment and arguments a run of it gets, asks only for its commands
//! ([`HarnessDriver::command_probe`]), and ends it: no turn, no transcript,
//! no session or run of chasm's. A probe that fails, or answers nothing in
//! [`TIMEOUT`], lists what the agent's files define instead.
//!
//! Lists are kept per harness and directory for [`TTL`], and read again
//! sooner when a file they come from changes
//! ([`HarnessDriver::command_sources`]). A session asking while one is read
//! gets the list it had, marked pending, and its actor is told once the new
//! one is in. At most [`WORKERS`] probes run at once.
//!
//! A directory not yet read starts with a list to show before its probe
//! answers ([`seed`]), from the lists read of its harness in its profile,
//! here and kept across restarts ([`kept`]): the latest models, and the
//! commands and starting settings of the directory, else of another of
//! its project. The probe then reads it as usual, and the sessions that
//! asked are told what it read; their start settings are read again only
//! if its models or starting settings changed. Only what the agent
//! answered here is checked against ([`Slash::models`]).

use crate::profile::Profile;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read as _, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use chasm_core::channel::ChannelPaths;
use chasm_model::{AgentCommand, Harness, ModelOption};
use chasm_protocol::CommandCatalog;
use serde_json::Value;

use crate::harness::HarnessDriver;
use crate::session::Engine;

pub(crate) mod disk;
pub(crate) mod kept;

/// How long a list holds.
pub(crate) const TTL: Duration = Duration::from_secs(5 * 60);
/// How long a list read off files after a failed probe holds.
const RETRY: Duration = Duration::from_secs(30);
/// How often a list's sources are looked at for a change.
const RECHECK: Duration = Duration::from_secs(2);
/// How long a probe has to answer.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(15);
/// How long a probe that answered has to exit before it is killed.
const GRACE: Duration = Duration::from_secs(2);
/// Probes run at once.
const WORKERS: usize = 2;
/// The most of a probe's stderr kept, to say why it failed.
const STDERR_KEPT: usize = 2048;
/// Set to `1` in a probe's environment: the agent was started only to
/// list its commands.
pub const PROBE_ENV: &str = "CHASM_COMMAND_PROBE";

/// How a harness lists its commands outside a run.
pub(crate) struct Probe {
    /// Arguments after a run's own, or in their place if `own_args`.
    pub args: Vec<String>,
    /// `args` are all the arguments: the probe runs the agent's program
    /// otherwise than a run does, such as a subcommand of its own.
    pub own_args: bool,
    /// Written to the agent once it starts.
    pub input: Vec<u8>,
    /// Reads each line the agent prints: its JSON, or a string for a line
    /// that isn't JSON. Once its output ends, it is given `null`.
    pub read: Box<dyn FnMut(&Value) -> Read + Send>,
    /// What the agent's files define, for when it can't be asked.
    pub fallback: Box<dyn FnOnce() -> Vec<AgentCommand> + Send>,
}

/// What a probe lists: the commands a prompt can name and, for a harness
/// that reports its models only to a running agent
/// ([`HarnessCaps::reported_models`](chasm_model::HarnessCaps)), the models
/// a session can start on.
#[derive(Default)]
pub(crate) struct Listing {
    pub commands: Vec<AgentCommand>,
    pub models: Vec<ModelOption>,
    /// What the agent said a session starts on, for a harness that tells:
    /// first where nothing chooses a model, then on each model it was
    /// asked about.
    pub started: Vec<Started>,
}

impl From<Vec<AgentCommand>> for Listing {
    fn from(commands: Vec<AgentCommand>) -> Self {
        Self {
            commands,
            ..Self::default()
        }
    }
}

/// A model a session can start on, and the effort it runs at there, as
/// the agent answered: `None` where it sends none.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Started {
    pub model: String,
    pub effort: Option<String>,
}

/// What a probe makes of a line.
pub(crate) enum Read {
    /// Nothing yet.
    More,
    /// Write this to the agent.
    Write(Vec<u8>),
    /// Give an asynchronous notification time to arrive. An earlier Write
    /// replaces this one, and the original probe deadline still applies.
    WriteAfter(Duration, Vec<u8>),
    Done(Listing),
    Failed(String),
}

/// A list's harness, directory and profile, whose directories hold the
/// harness's commands.
type Key = (Harness, PathBuf, Profile);

#[derive(Default)]
struct Entry {
    commands: Vec<AgentCommand>,
    models: Vec<ModelOption>,
    started: Vec<Started>,
    /// Until when the list holds; `None` before one is read.
    fresh_until: Option<Instant>,
    /// The sources' [`stamp`] when the list was read.
    stamp: Option<u64>,
    checked: Option<Instant>,
    /// When the agent last answered a probe of it, in milliseconds since
    /// the Unix epoch; `None` for one only taken from others ([`seed`]).
    read_at: Option<u64>,
    /// The common git directory of the project holding its directory.
    project: Option<PathBuf>,
    /// Its last probe failed: what it holds isn't the agent's answer.
    last_failed: bool,
    /// Seeded once the kept lists were read, or read since.
    seeded_loaded: bool,
    probing: bool,
    /// Sessions that asked for the list since it was last read, to tell
    /// once the next one is in.
    sessions: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct Slash {
    entries: Mutex<HashMap<Key, Entry>>,
    jobs: Mutex<Option<Sender<Job>>>,
    kept: kept::Kept,
}

struct Job {
    key: Key,
    paths: ChannelPaths,
    plugins: crate::plugin::Plugins,
    engine: Weak<Engine>,
}

impl Slash {
    /// Lists kept in `path` across restarts, read on a thread of their
    /// own so nothing waits on them. Once they are in, the sessions of
    /// `engine` that asked for a list before are told of what they give.
    pub(crate) fn new(path: PathBuf, engine: Weak<Engine>) -> Arc<Self> {
        let slash = Arc::new(Self {
            kept: kept::Kept::new(path),
            ..Self::default()
        });
        let weak = Arc::downgrade(&slash);
        let spawned = thread::Builder::new()
            .name("slash-load".into())
            .spawn(move || {
                if let Some(slash) = weak.upgrade() {
                    slash.kept.load();
                    let sessions = slash.reseed();
                    if let Some(engine) = engine.upgrade() {
                        for session in sessions {
                            engine.catalog_changed(&session, true);
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("chasmd: cannot read kept command lists: {e}");
        }
        slash
    }

    /// Gives `key` a list to show until its probe answers, if it has none
    /// ([`seed`]).
    fn warm(&self, key: &Key) {
        if self.entries.lock().unwrap().contains_key(key) {
            return;
        }
        // Off the lock: it reads the disk.
        let project = crate::profile::common_git_dir(&key.1);
        let fingerprint = kept::fingerprint(&key.2);
        let mut entries = self.entries.lock().unwrap();
        if entries.contains_key(key) {
            return;
        }
        let loaded = self.kept.loaded();
        let records = self.kept.of(key.0, &key.2.id, fingerprint);
        let mut entry = seed(&entries, key, project, records);
        entry.seeded_loaded = loaded;
        entries.insert(key.clone(), entry);
    }

    /// Seeds again the lists seeded before the kept ones were read and
    /// not read since: the sessions that asked for those.
    fn reseed(&self) -> HashSet<String> {
        let mut told = HashSet::new();
        let mut entries = self.entries.lock().unwrap();
        let early: Vec<Key> = (entries.iter())
            .filter(|(_, e)| !e.seeded_loaded && e.fresh_until.is_none())
            .map(|(key, _)| key.clone())
            .collect();
        for key in early {
            let records = (self.kept).of(key.0, &key.2.id, kept::fingerprint(&key.2));
            let project = entries[&key].project.clone();
            let seeded = seed(&entries, &key, project, records);
            let entry = entries.get_mut(&key).expect("listed");
            entry.seeded_loaded = true;
            if seeded.commands.is_empty() && seeded.models.is_empty() {
                continue;
            }
            entry.commands = seeded.commands;
            entry.models = seeded.models;
            entry.started = seeded.started;
            told.extend(entry.sessions.iter().cloned());
        }
        told
    }

    /// The commands `harness` lists in `cwd` for `session`, as last read,
    /// reading them again if they are stale; `None` for a harness chasmd
    /// can't list commands of without a run. `session`'s actor is told
    /// ([`Engine::catalog_changed`]) once a list read after this is in.
    pub(crate) fn get(
        self: &Arc<Self>,
        engine: &Weak<Engine>,
        paths: &ChannelPaths,
        plugins: &crate::plugin::Plugins,
        session: &str,
        harness: Harness,
        cwd: &Path,
    ) -> Option<CommandCatalog> {
        let driver = crate::harness::driver(harness);
        let profile = engine.upgrade()?.profile_of(session).ok()?;
        // A harness its profile can't start isn't probed for its commands.
        if profile.unavailable(harness).is_some() {
            return None;
        }
        let key = (harness, cwd.to_owned(), profile);
        self.warm(&key);
        let now = Instant::now();
        let due = {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.entry(key.clone()).or_default();
            entry.sessions.insert(session.to_owned());
            let fresh = entry.fresh_until.is_some_and(|until| now < until);
            let due = fresh && !entry.probing && entry.checked.is_none_or(|at| now - at >= RECHECK);
            if due {
                entry.checked = Some(now);
            }
            due
        };
        // Off the lock: it reads the disk.
        let stamped = match due {
            true => {
                let env = crate::launch::agent_env(&key.2, driver, None).ok()?;
                let env = reader_env(engine, &key.2, harness, env, cwd);
                Some(stamp(&driver.command_sources(&env, cwd)))
            }
            false => None,
        };
        let (catalog, submit) = {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.entry(key.clone()).or_default();
            let stale = entry.fresh_until.is_none_or(|until| now >= until)
                || stamped.is_some_and(|s| entry.stamp != Some(s));
            let submit = stale && !entry.probing;
            entry.probing |= submit;
            let catalog = CommandCatalog {
                commands: entry.commands.clone(),
                models: entry.models.clone(),
                pending: entry.probing,
            };
            (catalog, submit)
        };
        let job = Job {
            key: key.clone(),
            paths: paths.clone(),
            plugins: plugins.clone(),
            engine: engine.clone(),
        };
        if submit && !self.submit(job) {
            if let Some(entry) = self.entries.lock().unwrap().get_mut(&key) {
                entry.probing = false;
            }
            return Some(CommandCatalog {
                pending: false,
                ..catalog
            });
        }
        Some(catalog)
    }

    /// Queues `job` for a worker, starting them first; `false` if none
    /// runs.
    fn submit(self: &Arc<Self>, job: Job) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let tx = jobs.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            let rx = Arc::new(Mutex::new(rx));
            for n in 0..WORKERS {
                let (rx, slash) = (rx.clone(), Arc::downgrade(self));
                let spawned = thread::Builder::new()
                    .name(format!("slash-{n}"))
                    .spawn(move || {
                        loop {
                            let job = rx.lock().unwrap().recv();
                            let (Ok(job), Some(slash)) = (job, slash.upgrade()) else {
                                return;
                            };
                            let key = job.key.clone();
                            let work = std::panic::AssertUnwindSafe(|| slash.work(job));
                            if std::panic::catch_unwind(work).is_err() {
                                slash.failed(&key);
                            }
                        }
                    });
                if let Err(e) = spawned {
                    eprintln!("chasmd: cannot start a command lister: {e}");
                }
            }
            tx
        });
        if tx.send(job).is_ok() {
            return true;
        }
        // No worker runs: nothing will read it, or a later one.
        *jobs = None;
        false
    }

    /// Reads the list of `job`'s key and tells the sessions that asked for
    /// it.
    fn work(&self, job: Job) {
        let (harness, cwd, profile) = &job.key;
        let driver = crate::harness::driver(*harness);
        let listed = crate::launch::agent_env(profile, driver, None).map(|env| {
            let reader = reader_env(&job.engine, profile, *harness, env.clone(), cwd);
            let stamp = stamp(&driver.command_sources(&reader, cwd));
            (
                list(driver, &job.paths, &job.plugins, env, &reader, cwd),
                stamp,
            )
        });
        let project = crate::profile::common_git_dir(cwd);
        let ((mut listing, ttl), stamp) = match listed {
            Ok(listed) => listed,
            Err(e) => {
                eprintln!(
                    "chasmd: cannot list {harness} commands in {}: {e}",
                    cwd.display()
                );
                ((Listing::default(), RETRY), 0)
            }
        };
        bound(&mut listing.commands);
        listing.models.truncate(MAX_MODELS);
        let (sessions, models_changed) = self.read(&job.key, listing, ttl, stamp, project);
        if let Some(engine) = job.engine.upgrade() {
            for session in sessions {
                engine.catalog_changed(&session, models_changed);
            }
        }
    }

    /// Takes what a probe of `key` read, keeping it on disk if the agent
    /// answered and it changed: the sessions to tell, and whether its
    /// models or start settings changed.
    fn read(
        &self,
        key: &Key,
        listing: Listing,
        ttl: Duration,
        stamp: u64,
        project: Option<PathBuf>,
    ) -> (HashSet<String>, bool) {
        let (harness, cwd, profile) = key;
        let answered = ttl != RETRY;
        let read_at = kept::now_ms();
        let fingerprint = kept::fingerprint(profile);
        let (sessions, models_changed, record) = {
            let mut entries = self.entries.lock().unwrap();
            let entry = entries.entry(key.clone()).or_default();
            let now = Instant::now();
            // A probe that failed lists none: the models it last read stand.
            let models = answered || !listing.models.is_empty();
            let started = answered || !listing.started.is_empty();
            let models_changed = (models && entry.models != listing.models)
                || (started && entry.started != listing.started);
            entry.commands = listing.commands;
            if models {
                entry.models = listing.models;
            }
            if started {
                entry.started = listing.started;
            }
            entry.fresh_until = Some(now + ttl);
            entry.stamp = Some(stamp);
            entry.checked = Some(now);
            entry.probing = false;
            entry.project = project;
            entry.last_failed = !answered;
            entry.seeded_loaded = true;
            if answered {
                entry.read_at = Some(read_at);
            }
            let record = answered.then(|| kept::Record {
                harness: *harness,
                cwd: cwd.clone(),
                profile: profile.id.clone(),
                fingerprint,
                project: entry.project.clone(),
                read_at,
                commands: entry.commands.clone(),
                models: entry.models.clone(),
                started: entry.started.clone(),
            });
            (std::mem::take(&mut entry.sessions), models_changed, record)
        };
        if let Some(record) = record {
            self.kept.store(record);
        }
        (sessions, models_changed)
    }

    /// The models `harness` lists in `cwd` in `profile`: those last read,
    /// else read now, on the caller's thread, waiting up to [`TIMEOUT`].
    /// Empty when they can't be known.
    pub(crate) fn models_now(
        self: &Arc<Self>,
        engine: &Weak<Engine>,
        paths: &ChannelPaths,
        plugins: &crate::plugin::Plugins,
        harness: Harness,
        cwd: &Path,
        profile: Profile,
    ) -> Vec<ModelOption> {
        if profile.unavailable(harness).is_some() {
            return Vec::new();
        }
        let key = (harness, cwd.to_owned(), profile);
        let cached = self.read_models(&key);
        if !cached.is_empty() {
            return cached;
        }
        self.work(Job {
            key: key.clone(),
            paths: paths.clone(),
            plugins: plugins.clone(),
            engine: engine.clone(),
        });
        self.read_models(&key)
    }

    /// The models the agent listed for `harness` in `cwd` in `profile`
    /// since chasmd started; none if it didn't. A list only taken from
    /// others ([`seed`]) is shown, never checked against.
    pub(crate) fn models(
        &self,
        harness: Harness,
        cwd: &Path,
        profile: &Profile,
    ) -> Vec<ModelOption> {
        self.read_models(&(harness, cwd.to_owned(), profile.clone()))
    }

    /// The models to show for `harness` in `cwd` in `profile`: those last
    /// read there, else elsewhere ([`seed`]); none if never read.
    pub(crate) fn shown_models(
        &self,
        harness: Harness,
        cwd: &Path,
        profile: &Profile,
    ) -> Vec<ModelOption> {
        let key = (harness, cwd.to_owned(), profile.clone());
        self.warm(&key);
        let entries = self.entries.lock().unwrap();
        (entries.get(&key)).map_or_else(Vec::new, |e| e.models.clone())
    }

    fn read_models(&self, key: &Key) -> Vec<ModelOption> {
        let entries = self.entries.lock().unwrap();
        (entries.get(key))
            .filter(|e| e.read_at.is_some())
            .map(|e| e.models.clone())
            .unwrap_or_default()
    }

    /// The cached model and starting effort for this directory and profile.
    /// The agent's answer takes precedence over the model's default effort.
    pub(crate) fn start_model(
        &self,
        harness: Harness,
        cwd: &Path,
        profile: &Profile,
        model: Option<&str>,
    ) -> (Option<Box<ModelOption>>, Option<String>) {
        let key = (harness, cwd.to_owned(), profile.clone());
        self.warm(&key);
        let entries = self.entries.lock().unwrap();
        let Some(entry) = entries.get(&key) else {
            return (None, None);
        };
        let listed = match model {
            Some(m) => ModelOption::find(&entry.models, m),
            None => entry.models.iter().find(|m| m.default),
        };
        let started = match model {
            Some(m) => (entry.started.iter()).find(|s| same_model(&entry.models, m, &s.model)),
            None => entry.started.first(),
        };
        let effort = match started {
            Some(started) => started.effort.clone(),
            None => listed.and_then(|m| m.default_effort.clone()),
        };
        (listed.cloned().map(Box::new), effort)
    }

    /// A worker gave up on `key`'s list: it is asked for again after
    /// [`RETRY`].
    fn failed(&self, key: &Key) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(key) {
            entry.probing = false;
            entry.fresh_until = Some(Instant::now() + RETRY);
        }
    }
}

/// A list for `key`, which has none, to show until its probe answers,
/// from what was read of its harness in its profile, here and kept
/// (`records`): its models as most recently read anywhere, as they are the
/// account's; its commands and starting settings as read in its own
/// directory, else most recently in another of `project`, as another
/// project's are its own. The list is stale, so the first ask probes.
fn seed(
    entries: &HashMap<Key, Entry>,
    key: &Key,
    project: Option<PathBuf>,
    records: Vec<kept::Record>,
) -> Entry {
    struct Seen<'a> {
        read_at: u64,
        cwd: &'a Path,
        project: &'a Option<PathBuf>,
        commands: &'a Vec<AgentCommand>,
        models: &'a Vec<ModelOption>,
        started: &'a Vec<Started>,
    }
    let (harness, cwd, profile) = key;
    let live = (entries.iter())
        .filter(|((h, _, p), e)| h == harness && p == profile && !e.last_failed)
        .filter_map(|((_, cwd, _), e)| {
            Some(Seen {
                read_at: e.read_at?,
                cwd,
                project: &e.project,
                commands: &e.commands,
                models: &e.models,
                started: &e.started,
            })
        });
    let kept = records.iter().map(|r| Seen {
        read_at: r.read_at,
        cwd: &r.cwd,
        project: &r.project,
        commands: &r.commands,
        models: &r.models,
        started: &r.started,
    });
    let seen: Vec<Seen> = live.chain(kept).collect();
    let mut entry = Entry::default();
    if let Some(latest) = seen.iter().max_by_key(|s| s.read_at) {
        entry.models = latest.models.clone();
    }
    let local = (seen.iter())
        .filter(|s| *s.project == project && (s.cwd == cwd.as_path() || project.is_some()))
        .max_by_key(|s| (s.cwd == cwd.as_path(), s.read_at));
    if let Some(local) = local {
        entry.commands = local.commands.clone();
        entry.started = local.started.clone();
    }
    entry.project = project;
    entry
}

/// Whether models `a` and `b` are one: by ID, or an alias such as `opus`
/// and the ID of the version it stands for among `models`, as listed.
pub(crate) fn same_model(models: &[ModelOption], a: &str, b: &str) -> bool {
    let resolved = |m| {
        ModelOption::find(models, m)
            .and_then(|o| o.resolved.as_deref())
            .unwrap_or(m)
    };
    a == b
        || chasm_model::model_short_name(resolved(a)) == chasm_model::model_short_name(resolved(b))
}

/// The most commands a list keeps.
const MAX_COMMANDS: usize = 1000;
/// The most models a list keeps.
const MAX_MODELS: usize = 2000;
/// The longest description a listed command keeps, in bytes.
const MAX_DESCRIPTION: usize = 1024;

/// Cuts `commands` to [`MAX_COMMANDS`] and their descriptions to
/// [`MAX_DESCRIPTION`], so a list always fits a message to the app.
fn bound(commands: &mut Vec<AgentCommand>) {
    commands.truncate(MAX_COMMANDS);
    for command in commands {
        for text in [&mut command.description, &mut command.argument_hint]
            .into_iter()
            .flatten()
        {
            if text.len() > MAX_DESCRIPTION {
                let mut end = MAX_DESCRIPTION;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push('…');
            }
        }
    }
}

/// `env`, the environment an agent of `harness` starts with in `profile`,
/// as what reads its files in `cwd` without running it takes it. For
/// Claude in the implicit profile, with the configuration directory a
/// Claude run there last reported, which a `claude` wrapper or Claude's
/// settings may have chosen out of chasm's sight; a configured profile
/// names it. The agent itself still starts with `env`.
fn reader_env(
    engine: &Weak<Engine>,
    profile: &Profile,
    harness: Harness,
    mut env: BTreeMap<String, String>,
    cwd: &Path,
) -> BTreeMap<String, String> {
    if harness == Harness::Claude
        && !profile.is_configured()
        && let Some(engine) = engine.upgrade()
        && let Some(config) = engine.claude_config_for(cwd)
        && let Some(config) = config.to_str()
    {
        env.insert("CLAUDE_CONFIG_DIR".to_owned(), config.to_owned());
    }
    env
}

/// `driver`'s commands in `cwd` and how long they hold: as its agent lists
/// them, or as its files define them if it can't. The agent starts with
/// `env`; its files are read as `reader` says.
fn list(
    driver: &dyn HarnessDriver,
    paths: &ChannelPaths,
    plugins: &crate::plugin::Plugins,
    mut env: BTreeMap<String, String>,
    reader: &BTreeMap<String, String>,
    cwd: &Path,
) -> (Listing, Duration) {
    let Some(probe) = driver.command_probe(reader, plugins, cwd) else {
        return (Listing::default(), RETRY);
    };
    let launch = crate::harness::Launch {
        moved_to: None,
        resume: None,
        fork_at: None,
        ask_approvals: false,
        allow_rules: &[],
        disable_idle_compact: false,
        probe: true,
    };
    let argv = match driver
        .configure(&mut env, plugins)
        .and_then(|()| driver.argv(&env, plugins, launch))
    {
        Ok(argv) => argv,
        Err(e) => {
            eprintln!("chasmd: cannot list commands in {}: {e}", cwd.display());
            return ((probe.fallback)().into(), RETRY);
        }
    };
    crate::launch::managed_env(paths, &mut env, None);
    env.insert(PROBE_ENV.to_owned(), "1".to_owned());
    let Probe {
        args,
        own_args,
        input,
        read,
        fallback,
    } = probe;
    let mut argv = argv;
    if own_args {
        argv.truncate(1);
    }
    argv.extend(args);
    match run(&argv, &env, cwd, &input, read, TIMEOUT) {
        Ok(listing) => (listing, TTL),
        Err(e) => {
            eprintln!(
                "chasmd: {} listed no commands in {}: {e}",
                argv[0],
                cwd.display()
            );
            (fallback().into(), RETRY)
        }
    }
}

/// The longest line read of a probe's output.
const MAX_LINE: u64 = 8 << 20;

/// Runs `argv` in `cwd` with only `env`, writes `input` to it and gives
/// each JSON line it prints to `read` until `read` is done or `timeout`
/// passes. An agent that answered is then left [`GRACE`] to exit on the
/// end of its input; its process group is killed in any case.
pub(crate) fn run(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
    input: &[u8],
    mut read: Box<dyn FnMut(&Value) -> Read + Send>,
    timeout: Duration,
) -> Result<Listing, String> {
    let (program, args) = argv.split_first().ok_or("no command")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(env)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    chasm_core::spawn::reset_signal_mask(&mut command);
    #[cfg(windows)]
    let (job, mut child) = chasm_run::procs::Job::spawn(&mut command)
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    #[cfg(unix)]
    let mut child = chasm_core::spawn::spawn(&mut command)
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    #[cfg(unix)]
    let pid = child.id() as libc::pid_t;
    #[cfg(unix)]
    let mut stdin = child.stdin.take();
    #[cfg(windows)]
    let mut stdin = {
        // Keep the deadline thread responsive even if the child never reads.
        let mut pipe = child.stdin.take().expect("piped");
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
        thread::Builder::new()
            .spawn(move || {
                for bytes in rx {
                    if pipe.write_all(&bytes).and_then(|()| pipe.flush()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("cannot write to {program}: {e}"))?;
        Some(tx)
    };
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    // Bounded, so an agent printing faster than it is read waits.
    let (lines_tx, lines) = mpsc::sync_channel(16);
    let reader = thread::Builder::new().spawn(move || {
        let mut stdout = BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            let line = match (&mut stdout).take(MAX_LINE).read_until(b'\n', &mut line) {
                Ok(0) => return,
                Ok(_) if !line.ends_with(b"\n") && line.len() as u64 == MAX_LINE => {
                    Err(format!("a line is longer than {MAX_LINE} bytes"))
                }
                Ok(_) => Ok(line),
                Err(e) => Err(format!("cannot read its output: {e}")),
            };
            let end = line.is_err();
            if lines_tx.send(line).is_err() || end {
                return;
            }
        }
    });
    let (said_tx, said) = mpsc::channel();
    let tail = thread::Builder::new().spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stderr.read(&mut buf) {
            kept.extend_from_slice(&buf[..n]);
            if kept.len() > STDERR_KEPT {
                kept.drain(..kept.len() - STDERR_KEPT);
            }
        }
        let _ = said_tx.send(String::from_utf8_lossy(&kept).trim().to_owned());
    });
    // A write that fails ends the writing.
    #[cfg(windows)]
    let write = |stdin: &mut Option<mpsc::SyncSender<Vec<u8>>>, bytes: &[u8]| {
        if let Some(tx) = stdin
            && tx.try_send(bytes.to_vec()).is_err()
        {
            *stdin = None;
        }
    };
    #[cfg(unix)]
    let write = |stdin: &mut Option<std::process::ChildStdin>, bytes: &[u8]| {
        if let Some(pipe) = stdin
            && pipe.write_all(bytes).and_then(|()| pipe.flush()).is_err()
        {
            *stdin = None;
        }
    };
    let result = match (reader, tail) {
        (Ok(_), Ok(_)) => {
            write(&mut stdin, input);
            let deadline = Instant::now() + timeout;
            let mut deferred: Option<(Instant, Vec<u8>)> = None;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let timed_out = Err(format!("no answer in {}s", timeout.as_secs()));
                if left.is_zero() {
                    break timed_out;
                }
                let wait = if let Some((at, _)) = &deferred {
                    let wait = at.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        let (_, bytes) = deferred.take().unwrap();
                        write(&mut stdin, &bytes);
                        continue;
                    }
                    wait.min(left)
                } else {
                    left
                };
                match lines.recv_timeout(wait) {
                    Ok(Ok(line)) => {
                        let value = serde_json::from_slice::<Value>(&line).unwrap_or_else(|_| {
                            let text = String::from_utf8_lossy(&line);
                            Value::String(text.trim_end_matches(['\r', '\n']).to_owned())
                        });
                        match read(&value) {
                            Read::More => {}
                            Read::Write(bytes) => {
                                deferred = None;
                                write(&mut stdin, &bytes);
                            }
                            Read::WriteAfter(delay, bytes) => {
                                deferred = Some((Instant::now() + delay.min(left / 2), bytes));
                            }
                            Read::Done(listing) => break Ok(listing),
                            Read::Failed(e) => break Err(e),
                        }
                    }
                    Ok(Err(e)) => break Err(e),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => match read(&Value::Null) {
                        Read::Done(listing) => break Ok(listing),
                        Read::Failed(e) => break Err(e),
                        Read::More | Read::Write(_) | Read::WriteAfter(..) => {
                            break Err("it exited without answering".into());
                        }
                    },
                }
            }
        }
        (Err(e), _) | (_, Err(e)) => Err(format!("cannot read it: {e}")),
    };
    drop(stdin);
    drop(lines);
    let grace = Instant::now()
        + if result.is_ok() {
            GRACE
        } else {
            Duration::ZERO
        };
    #[cfg(windows)]
    {
        while Instant::now() < grace && matches!(child.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(20));
        }
        drop(job);
    }
    #[cfg(unix)]
    while !exited(pid) && Instant::now() < grace {
        thread::sleep(Duration::from_millis(20));
    }
    // SAFETY: the group is the agent's own, led by the child, which isn't
    // reaped yet, so its ID is no one else's.
    #[cfg(unix)]
    unsafe {
        libc::killpg(pid, libc::SIGKILL)
    };
    let status = child.wait().ok();
    // A process that left the group may hold stderr open.
    let said = said
        .recv_timeout(Duration::from_millis(200))
        .unwrap_or_default();
    result.map_err(|e| {
        let mut e = e;
        if let Some(status) = status.filter(|s| !s.success() && s.code().is_some()) {
            e = format!("{e} ({status})");
        }
        if !said.is_empty() {
            e = format!("{e}: {said}");
        }
        e
    })
}

/// Whether child `pid` has exited, leaving it to be reaped.
#[cfg(unix)]
fn exited(pid: libc::pid_t) -> bool {
    // SAFETY: waitid writes only `info`; WNOWAIT leaves the child to wait.
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) == 0 && info.si_pid() == pid
    }
}

/// The deepest a source directory is looked into for [`stamp`].
const STAMP_DEPTH: usize = 4;
/// The most entries [`stamp`] looks at.
const STAMP_ENTRIES: usize = 4000;

/// A hash of what `paths` are now: whether each is there, its size and
/// when it last changed, and the same of what a directory holds, a few
/// levels down.
fn stamp(paths: &[PathBuf]) -> u64 {
    fn add(path: &Path, depth: usize, budget: &mut usize, hash: &mut DefaultHasher) {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        path.hash(hash);
        let Ok(meta) = std::fs::metadata(path) else {
            0u8.hash(hash);
            return;
        };
        (meta.len(), meta.modified().ok()).hash(hash);
        if meta.is_dir() && depth < STAMP_DEPTH {
            let Ok(entries) = std::fs::read_dir(path) else {
                return;
            };
            let mut inside: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            inside.sort();
            for path in inside {
                add(&path, depth + 1, budget, hash);
            }
        }
    }
    let mut hash = DefaultHasher::new();
    let mut budget = STAMP_ENTRIES;
    for path in paths {
        add(path, 0, &mut budget, &mut hash);
    }
    hash.finish()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    fn command(name: &str) -> AgentCommand {
        AgentCommand {
            kind: chasm_model::CommandKind::Command,
            name: name.into(),
            description: None,
            argument_hint: None,
            source: None,
        }
    }

    /// Answers `"done"` lines with their `name`, and asks for one more
    /// line on `"more"`.
    fn reader() -> Box<dyn FnMut(&Value) -> Read + Send> {
        Box::new(|v: &Value| match v["kind"].as_str() {
            Some("done") => Read::Done(vec![command(v["name"].as_str().unwrap())].into()),
            Some("more") => Read::Write(b"next\n".to_vec()),
            Some("fail") => Read::Failed("it said no".into()),
            _ => Read::More,
        })
    }

    fn run_sh(script: &str, timeout: Duration) -> Result<Vec<AgentCommand>, String> {
        let env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
        run(
            &sh(script),
            &env,
            Path::new("/"),
            b"go\n",
            reader(),
            timeout,
        )
        .map(|listing| listing.commands)
    }

    #[test]
    fn a_probe_reads_lines_answers_them_and_takes_the_list() {
        let script = r#"read a; echo 'not json'; echo '{"kind":"other"}';
            echo '{"kind":"more"}'; read b; [ "$a $b" = "go next" ] || exit 3;
            echo '{"kind":"done","name":"ok"}'; cat >/dev/null"#;
        assert_eq!(run_sh(script, TIMEOUT), Ok(vec![command("ok")]));
    }

    #[test]
    fn a_probe_that_hangs_is_killed_with_its_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child");
        let script = format!(
            "sleep 30 & echo $! > {}; trap '' TERM; sleep 30",
            pid_file.display()
        );
        let started = Instant::now();
        let e = run_sh(&script, Duration::from_millis(300)).unwrap_err();
        assert!(e.contains("no answer"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(gone(&pid_file), "the probe's own child outlived it");
    }

    /// Waits up to five seconds for `pid`, named in `file`, to be gone.
    fn gone(file: &Path) -> bool {
        let pid: libc::pid_t = std::fs::read_to_string(file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only checks the process exists.
        let alive = || unsafe { libc::kill(pid, 0) } == 0;
        let by = Instant::now() + Duration::from_secs(5);
        while alive() && Instant::now() < by {
            thread::sleep(Duration::from_millis(20));
        }
        !alive()
    }

    #[test]
    fn a_probe_that_answered_and_exited_leaves_no_child_behind() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child");
        // The child keeps stdout and stderr open after its parent exits.
        let script = format!(
            r#"sleep 30 & echo $! > {}; echo '{{"kind":"done","name":"ok"}}'"#,
            pid_file.display()
        );
        let started = Instant::now();
        assert_eq!(run_sh(&script, TIMEOUT), Ok(vec![command("ok")]));
        assert!(started.elapsed() < GRACE + Duration::from_secs(2));
        assert!(gone(&pid_file), "the probe's own child outlived it");
    }
}
#[cfg(all(test, windows))]
#[test]
fn probe_deadline_includes_blocked_input() {
    let start = Instant::now();
    let result = run(
        &[
            "cmd.exe".into(),
            "/d".into(),
            "/c".into(),
            "ping -n 5 127.0.0.1".into(),
        ],
        &std::env::vars().collect(),
        &std::env::current_dir().unwrap(),
        &vec![b'a'; 1 << 20],
        Box::new(|_| Read::More),
        Duration::from_millis(250),
    );
    assert!(result.is_err());
    assert!(start.elapsed() < Duration::from_secs(3));
}

#[cfg(test)]
mod warm_tests {
    use super::*;

    fn model(id: &str, name: &str) -> ModelOption {
        ModelOption {
            description: None,
            resolved: None,
            id: id.into(),
            name: name.into(),
            provider: None,
            efforts: Vec::new(),
            default: true,
            default_effort: Some("medium".into()),
            speeds: Vec::new(),
        }
    }

    fn listing(command: &str, model_name: &str) -> Listing {
        Listing {
            commands: vec![AgentCommand {
                kind: chasm_model::CommandKind::Command,
                name: command.into(),
                description: None,
                argument_hint: None,
                source: None,
            }],
            models: vec![model("openai/gpt", model_name)],
            // As its settings there say.
            started: vec![Started {
                model: "openai/gpt".into(),
                effort: Some("high".into()),
            }],
        }
    }

    /// Two folders of one repository, and a folder of another.
    fn folders(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (one, other) = (root.join("one"), root.join("other"));
        for repo in [&one, &other] {
            std::fs::create_dir_all(repo.join(".git")).unwrap();
        }
        let sub = one.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        (one, sub, other)
    }

    impl Slash {
        /// Keeps lists in `file`, read at once.
        fn kept_in(file: PathBuf) -> Self {
            let slash = Self {
                kept: kept::Kept::new(file),
                ..Self::default()
            };
            slash.kept.load();
            slash
        }
    }

    fn probed(slash: &Slash, key: &Key, listing: Listing) -> bool {
        let project = crate::profile::common_git_dir(&key.1);
        slash.read(key, listing, TTL, 0, project).1
    }

    fn commands(slash: &Slash, key: &Key) -> Vec<String> {
        let entries = slash.entries.lock().unwrap();
        (entries.get(key).unwrap().commands.iter())
            .map(|c| c.name.clone())
            .collect()
    }

    #[test]
    fn a_folder_never_read_starts_with_its_harness_s_latest_list() {
        let root = tempfile::tempdir().unwrap();
        let (one, sub, other) = folders(root.path());
        let slash = Slash::default();
        let profile = Profile::implicit();
        let read = (Harness::Pi, one, profile.clone());
        probed(&slash, &read, listing("release", "GPT Astra"));

        let (listed, effort) = slash.start_model(Harness::Pi, &sub, &profile, None);
        assert_eq!(listed.unwrap().name, "GPT Astra");
        assert_eq!(effort.as_deref(), Some("high"));
        let cold = (Harness::Pi, sub.clone(), profile.clone());
        assert_eq!(commands(&slash, &cold), ["release"]);
        // Seeded, not read: it is probed on its first ask, and nothing
        // is checked against it.
        assert!(slash.entries.lock().unwrap()[&cold].fresh_until.is_none());
        assert!(slash.models(Harness::Pi, &sub, &profile).is_empty());

        // Another project gets the models, but neither the commands nor
        // the effort its settings may choose otherwise.
        let (listed, effort) = slash.start_model(Harness::Pi, &other, &profile, None);
        assert_eq!(listed.unwrap().name, "GPT Astra");
        assert_eq!(effort.as_deref(), Some("medium"));
        assert!(commands(&slash, &(Harness::Pi, other, profile.clone())).is_empty());
        // Another harness gets nothing.
        let (listed, _) = slash.start_model(Harness::Codex, &sub, &profile, None);
        assert!(listed.is_none());
    }

    #[test]
    fn a_list_read_before_a_restart_is_known_after_it() {
        let root = tempfile::tempdir().unwrap();
        let (one, sub, _) = folders(root.path());
        let file = root.path().join(kept::FILE);
        let profile = Profile::implicit();
        {
            let slash = Slash::kept_in(file.clone());
            probed(
                &slash,
                &(Harness::Pi, one.clone(), profile.clone()),
                listing("release", "GPT Astra"),
            );
        }
        assert!(file.exists());

        let slash = Slash::kept_in(file);
        let (listed, _) = slash.start_model(Harness::Pi, &one, &profile, None);
        assert_eq!(listed.unwrap().name, "GPT Astra");
        assert_eq!(
            commands(&slash, &(Harness::Pi, one, profile.clone())),
            ["release"]
        );
        // And stands in for another folder of the project.
        let (listed, _) = slash.start_model(Harness::Pi, &sub, &profile, None);
        assert_eq!(listed.unwrap().name, "GPT Astra");
    }
}
