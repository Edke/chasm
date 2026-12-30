//! chasmd's side of a device run (`chasm_device_protocol::run`): starting
//! its shim, following it, starting another if it dies, and ending it.
//!
//! A run is served by one shim after another and followed by one chasmd
//! after another. A new chasmd takes the run it finds up again, and closes
//! the connection of the one before it by its higher epoch. The device runs
//! with or without a shim, so what fails here never stops it: the run's
//! [`DeviceLink`] says why it can't be shown.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use chasm_core::channel::ChannelPaths;
use chasm_core::ipc::IpcStream;
use chasm_device_protocol::journal::{Cursor, Entry, JournalReader, Kinds, Record};
use chasm_device_protocol::run::{self, About, BackendIntent, Intent, Limits, Retention, Status};
use chasm_device_protocol::{
    Act, ActionResult, Actor, DeviceState, Event, Features, Hello, PROTOCOL, Refusal, Request,
    RequestId, Role, Step, UiTree, read_msg, write_gated,
};
use chasm_protocol::{DeviceControl, DeviceLink, DeviceRun};
use chasm_run::session_dir::{self, INTENT, SHIM_LOG};

use super::hold::Holder;
use crate::now_ms;

/// Overrides where chasmd finds `chasm-device-shim`; by default it is the
/// one next to chasmd's executable.
pub const SHIM_BIN_ENV: &str = "CHASM_DEVICE_SHIM_BIN";

/// How often a shim is looked for.
const POLL: Duration = Duration::from_millis(50);
/// How long a shim that was started may take to serve its socket.
const START: Duration = Duration::from_secs(30);
/// How many shims in a row may die before serving.
const TRIES: u32 = 3;
/// How long a shim gets to finish its recordings and end the run.
const END: Duration = Duration::from_secs(12);
const KEEP: Retention = Retention {
    runs: 20,
    age: Duration::from_secs(14 * 24 * 3600),
};

/// What the runs of all devices may take together.
const KEEP_BYTES: u64 = 10 << 30;

/// How to start shims, and what they drive.
#[derive(Clone)]
pub(super) struct Shims {
    pub paths: ChannelPaths,
    pub epoch: u64,
    /// The executable, or why there is none.
    pub bin: Result<PathBuf, String>,
    /// The script of the pretended device they drive, for tests and demos.
    pub script: Option<PathBuf>,
}

impl Shims {
    pub fn new(paths: ChannelPaths, epoch: u64, script: Option<PathBuf>) -> Self {
        let bin = match std::env::var_os(SHIM_BIN_ENV) {
            Some(bin) => Ok(PathBuf::from(bin)),
            None => chasm_core::executable()
                .map(|exe| exe.with_file_name(chasm_core::os::binary("chasm-device-shim")))
                .map_err(|e| format!("cannot find chasmd's executable: {e}")),
        };
        let bin = bin.and_then(|bin| {
            if bin.is_file() {
                Ok(bin)
            } else {
                Err("this build of Chasm has no device viewer".to_owned())
            }
        });
        Self {
            paths,
            epoch,
            bin,
            script,
        }
    }

    pub fn backend(
        &self,
        udid: &str,
        driver: &dyn super::sim::DeviceDriver,
    ) -> Result<BackendIntent, super::sim::DriverError> {
        match &self.script {
            Some(script) => Ok(BackendIntent::Fake {
                script: script.clone(),
            }),
            None => driver.backend(udid),
        }
    }

    /// The directory with all that is kept of a device.
    fn device_dir(&self, device: &str) -> io::Result<PathBuf> {
        let runs = run::runs_dir(&self.paths, device)?;
        Ok(runs.parent().expect("it has one").to_owned())
    }

    /// Ends every run of a device that has none, and deletes the old ones.
    pub fn tidy(&self, device: &str, keep: Option<&str>) {
        let Ok(runs) = run::runs_dir(&self.paths, device) else {
            return;
        };
        for id in unfinished(&runs) {
            if keep != Some(id.as_str()) {
                end_unfollowed(&runs.join(id));
            }
        }
        if let Err(e) = run::prune(&runs, KEEP, now_ms().max(0) as u64) {
            eprintln!("chasmd: cannot delete old runs of device {device}: {e}");
        }
    }

    /// Ends the runs of a device that was deleted. They stay for as long as
    /// the worktree that had it, and as others do. Whether that is done.
    pub fn retire(&self, device: &str) -> bool {
        self.tidy(device, None);
        let runs = run::kept(&self.paths).into_iter();
        for run in runs.filter(|r| r.device_id == device) {
            let had = run.about.worktree.as_deref();
            if had.is_none_or(|path| !Path::new(path).exists()) && !delete_run(&run.dir) {
                return false;
            }
        }
        self.forget_if_empty(device)
    }

    /// Ends and deletes the runs that needn't be kept, except of the devices
    /// that `run`: those of deleted devices too.
    pub fn sweep(&self, is_live: impl Fn(&str) -> bool) {
        let devices = self.paths.data_dir.join(run::DEVICES_DIR);
        let entries = fs::read_dir(devices).into_iter().flatten().flatten();
        for device in entries.filter_map(|e| e.file_name().into_string().ok()) {
            if !is_live(&device) {
                self.tidy(&device, None);
            }
        }
        for run in run::kept(&self.paths) {
            // Without the parent too, the disk may just not be mounted.
            let gone = run.about.worktree.as_deref().is_some_and(|path| {
                let path = Path::new(path);
                !path.exists() && path.parent().is_some_and(Path::exists)
            });
            if gone && !is_live(&run.device_id) {
                delete_run(&run.dir);
                self.forget_if_empty(&run.device_id);
            }
        }
        if let Err(e) = run::make_room(&self.paths, KEEP_BYTES) {
            eprintln!("chasmd: cannot make room for device runs: {e}");
        }
    }

    /// Deletes a device's directory if it has no runs.
    fn forget_if_empty(&self, device: &str) -> bool {
        let Ok(dir) = self.device_dir(device) else {
            return true;
        };
        let mut runs = fs::read_dir(dir.join(run::RUNS_DIR)).into_iter().flatten();
        if runs.next().is_some() {
            return true;
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => {
                eprintln!("chasmd: cannot delete {}: {e}", dir.display());
                false
            }
        }
    }
}

fn delete_run(dir: &Path) -> bool {
    run::delete(dir).unwrap_or_else(|e| {
        eprintln!("chasmd: cannot delete {}: {e}", dir.display());
        false
    })
}

/// The IDs of the runs in `runs` that haven't ended, the latest first.
fn unfinished(runs: &Path) -> Vec<String> {
    let entries = fs::read_dir(runs).into_iter().flatten().flatten();
    let mut ids: Vec<_> = entries
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|id| !id.starts_with('.'))
        .filter(|id| !matches!(run::status(&runs.join(id)), Ok(Status::Ended(_)) | Err(_)))
        .collect();
    ids.sort_unstable_by(|a, b| b.cmp(a));
    ids
}

/// Ends a run chasmd has no connection to, with the shim that serves it.
fn end_unfollowed(dir: &Path) {
    #[cfg(unix)]
    if let Ok(Status::Served(Some(info))) = run::status(dir) {
        let shim = chasm_run::sample::proc(info.pid).filter(|p| p.start_us == info.start_us);
        if let Some(shim) = shim {
            chasm_run::procs::signal_stray(&shim, libc::SIGKILL);
        }
        let end = Instant::now() + Duration::from_secs(2);
        while matches!(run::status(dir), Ok(Status::Served(_))) && Instant::now() < end {
            thread::sleep(POLL);
        }
    }
    if let Err(e) = run::end_dead(dir) {
        eprintln!("chasmd: cannot end {}: {e}", dir.display());
    }
}

/// A run chasmd follows.
pub(super) struct Run {
    pub id: String,
    device: String,
    /// The [`super::slim::Profile`] the device runs with.
    profile: String,
    dir: PathBuf,
    shims: Shims,
    /// Told on every change of [`Run::row`].
    changed: Box<dyn Fn() + Send + Sync>,
    inner: Mutex<Inner>,
    /// When it was last used, in milliseconds since the Unix epoch.
    used_ms: AtomicI64,
    /// chasmd stops following it. The run goes on.
    left: AtomicBool,
    /// It began with this start of the device, which nobody has used yet.
    unused: AtomicBool,
    /// It is being ended: no shim is started for it anymore.
    ending: AtomicBool,
    /// What agents were shown of it, and who acts now.
    pub shown: super::drive::Shown,
    /// When an agent last did something on it.
    pub work: super::hold::Work,
}

struct Inner {
    link: DeviceLink,
    state: DeviceState,
    features: Features,
    /// How often the user was seen to take control.
    user_came: u64,
    features: Features,
    stream: Option<IpcStream>,
    /// Whether nobody may use the device yet, which each shim of the run is
    /// told. `None` leaves it as the shim has it.
    locked: Option<bool>,
    /// Whoever waits for an answer of the shim's, by the `req` of a read or
    /// the `id` of an act. Dropped with the connection.
    asked: HashMap<u128, mpsc::Sender<Answer>>,
    last_req: u64,
}

impl Inner {
    /// Tells the shim whether the device is locked.
    fn tell_lock(&mut self) {
        let Some(locked) = self.locked else { return };
        if let Some(stream) = self.stream.as_mut() {
            let _ = write_gated(stream, Features::EMPTY, &Request::Lock { locked });
        }
    }

    fn follow(&mut self, state: DeviceState) {
        let user = Some(Actor::User);
        if state.control == user && self.state.control != user {
            self.user_came += 1;
        }
        self.state = state;
    }
}

/// What a shim answers a request with.
#[derive(Debug)]
pub(super) enum Answer {
    Acted(Box<ActionResult>),
    Tree(Box<UiTree>),
    Screenshot(PathBuf),
    Refused(Refusal, String),
}

/// No answer came.
#[derive(Debug)]
pub(super) struct NoAnswer {
    /// The shim may have the request, and may have carried it out.
    pub sent: bool,
    pub why: String,
}

/// Hands `f` the records of the journal in `dir` from `from` on, and
/// returns the number to read on from.
pub(super) fn each(
    dir: &Path,
    from: Cursor,
    kinds: Kinds,
    mut f: impl FnMut(Record),
) -> io::Result<u64> {
    let mut reader = JournalReader::open(dir, from)?;
    loop {
        let chunk = reader.read(kinds, 4 << 20)?;
        for record in chunk.records().map_err(io::Error::other)? {
            if !matches!(record.entry, Entry::Unknown) {
                f(record);
            }
        }
        if chunk.end {
            return Ok(chunk.next_seq);
        }
    }
}

impl Run {
    /// Takes the device's run up again, or starts one, whose device is locked
    /// until [`Run::lock`] says otherwise. `fresh`: it is off, and chasmd is
    /// about to boot it.
    pub fn follow(
        shims: &Shims,
        device: &str,
        backend: BackendIntent,
        profile: &str,
        fresh: bool,
        about: About,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Arc<Self>> {
        let runs = run::runs_dir(&shims.paths, device)?;
        let same = |id: &String| {
            let intent = session_dir::read_json::<Intent>(&runs.join(id), INTENT);
            matches!(intent, Ok(Some(i)) if i.backend == backend)
        };
        let old = unfinished(&runs).into_iter().find(same);
        shims.tidy(device, old.as_deref());
        let unused = old.is_none();
        let (id, dir) = match old {
            Some(id) => {
                let dir = runs.join(&id);
                (id, dir)
            }
            None => {
                let id = ulid::Ulid::generate().to_string();
                let intent = Intent {
                    device_id: device.to_owned(),
                    run_id: id.clone(),
                    channel: shims.paths.channel.to_string(),
                    backend,
                    limits: Limits::default(),
                    user_away_ms: (cfg!(debug_assertions))
                        .then(|| std::env::var(super::AWAY_ENV).ok()?.parse().ok())
                        .flatten()
                        .unwrap_or_else(run::user_away_ms),
                    fresh,
                    locked: true,
                    about: About {
                        since_ms: now_ms().max(0) as u64,
                        ..about
                    },
                };
                let dir = run::create(&shims.paths, &intent)?;
                (id, dir)
            }
        };
        let run = Arc::new(Self {
            id,
            device: device.to_owned(),
            profile: profile.to_owned(),
            dir,
            shims: shims.clone(),
            changed: Box::new(changed),
            inner: Mutex::new(Inner {
                link: DeviceLink::Connecting {},
                state: DeviceState::default(),
                features: Features::EMPTY,
                user_came: 0,
                features: Features::EMPTY,
                stream: None,
                locked: None,
                asked: HashMap::new(),
                last_req: 0,
            }),
            used_ms: AtomicI64::new(0),
            left: AtomicBool::new(false),
            unused: AtomicBool::new(unused),
            ending: AtomicBool::new(false),
            shown: Default::default(),
            work: Default::default(),
        });
        let following = run.clone();
        thread::spawn(move || following.keep());
        Ok(run)
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn row(&self) -> DeviceRun {
        let inner = self.inner();
        let state = &inner.state;
        DeviceRun {
            id: self.id.clone(),
            profile: Some(self.profile.clone()),
            link: inner.link.clone(),
            control: state.control.as_ref().map(|c| match c {
                Actor::User => DeviceControl::User {},
                Actor::Agent { session, .. } => DeviceControl::Agent {
                    session: session.clone(),
                },
            }),
            ask: None,
            locked: inner.link == DeviceLink::Connected {} && state.locked,
        }
    }

    /// The device's state, while its shim is connected.
    pub fn state(&self) -> Option<DeviceState> {
        let inner = self.inner();
        (inner.link == DeviceLink::Connected {}).then(|| inner.state.clone())
    }

    /// Who has control. Without a viewer that can be had nobody does.
    pub fn holder(&self) -> Holder {
        let inner = self.inner();
        match inner.link {
            DeviceLink::Connected {} => inner.state.control.as_ref().into(),
            // Nobody was let in before.
            DeviceLink::Connecting {} if self.unused.load(Ordering::SeqCst) => Holder::Nobody,
            DeviceLink::Connecting {} => Holder::Unknown,
            DeviceLink::Unavailable { .. } => Holder::Nobody,
        }
    }

    /// How often the user was seen to take control.
    pub fn user_came(&self) -> u64 {
        self.inner().user_came
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn journal(&self) -> PathBuf {
        self.dir.join(run::JOURNAL_DIR)
    }

    /// The number the next record of the journal gets.
    pub fn next_seq(&self) -> io::Result<u64> {
        JournalReader::open(&self.journal(), Cursor::End).map(|j| j.next_seq())
    }

    /// Performs an action, once: if the shim dies, the next one is asked
    /// for the result by the same ID. Once `gone` is set the action is
    /// called off, and its result still awaited.
    pub fn act(&self, act: Act, gone: &AtomicBool) -> Result<Answer, NoAnswer> {
        // The shim ends it at its limit. More is for a shim to be started.
        let deadline = Instant::now() + act.limit() + START;
        self.ask(act.id, &Request::Act(Box::new(act)), deadline, gone)
    }

    pub fn tree(&self, offscreen: bool) -> Result<UiTree, String> {
        match self.read(|req| Request::Tree { req, offscreen })? {
            Answer::Tree(tree) => Ok(*tree),
            Answer::Refused(_, detail) => Err(detail),
            other => Err(format!("the device's viewer answered {other:?}")),
        }
    }

    /// Whether there is anything on the screen to use, the home screen or an
    /// app: until then iOS shows its logo, and has no interface to tell of.
    /// `None` where nothing ever tells.
    pub fn shows_interface(&self, until: Instant) -> Option<bool> {
        /// For one look, so that whoever calls it off isn't kept waiting.
        const LOOK: Duration = Duration::from_secs(2);
        if let DeviceLink::Unavailable { .. } = self.inner().link {
            return None;
        }
        let deadline = until.min(Instant::now() + LOOK);
        let offscreen = false;
        match self.read_by(deadline, |req| Request::Tree { req, offscreen }) {
            Ok(Answer::Tree(tree)) => Some(tree.app.is_some() && !tree.nodes.is_empty()),
            _ => Some(false),
        }
    }

    /// Takes a picture of the screen, a PNG file.
    pub fn screenshot(&self) -> Result<PathBuf, String> {
        match self.read(|req| Request::Screenshot { req })? {
            Answer::Screenshot(file) => Ok(file),
            Answer::Refused(_, detail) => Err(detail),
            other => Err(format!("the device's viewer answered {other:?}")),
        }
    }

    /// Lets nobody use the device, or lets them again.
    pub fn lock(&self, locked: bool) {
        if !locked {
            self.unused.store(false, Ordering::SeqCst);
        }
        self.set(|inner| {
            inner.locked = Some(locked);
            inner.tell_lock();
        });
    }

    /// Gives up the control `actor` has, if it has it.
    pub fn release(&self, actor: &Actor) {
        self.tell(&Request::Release {
            actor: actor.clone(),
        });
    }

    /// Has the shim record this of a step, for people to follow it by.
    pub fn note_step(&self, step: Step) {
        self.tell(&Request::Step(Box::new(step)));
    }

    fn tell(&self, request: &Request) {
        let mut inner = self.inner();
        let features = inner.features;
        if let Some(stream) = &mut inner.stream {
            let _ = write_gated(stream, features, request);
        }
    }

    fn read(&self, request: impl FnOnce(u64) -> Request) -> Result<Answer, String> {
        self.read_by(Instant::now() + START, request)
    }

    fn read_by(
        &self,
        deadline: Instant,
        request: impl FnOnce(u64) -> Request,
    ) -> Result<Answer, String> {
        let req = {
            let mut inner = self.inner();
            inner.last_req += 1;
            inner.last_req
        };
        let never = AtomicBool::new(false);
        self.ask(req.into(), &request(req), deadline, &never)
            .map_err(|e| e.why)
    }

    /// Sends a request and waits for its answer, over as many shims as it
    /// takes.
    fn ask(
        &self,
        id: u128,
        request: &Request,
        deadline: Instant,
        gone: &AtomicBool,
    ) -> Result<Answer, NoAnswer> {
        let mut sent = false;
        let mut canceled = false;
        loop {
            let failed = |why: &str| {
                Err(NoAnswer {
                    sent,
                    why: why.to_owned(),
                })
            };
            if self.ending.load(Ordering::SeqCst) {
                return failed("the device is being closed");
            }
            if self.stopped() {
                return failed("Chasm is restarting");
            }
            if Instant::now() >= deadline {
                return failed("the device's viewer doesn't answer");
            }
            let answer = {
                let mut inner = self.inner();
                if let DeviceLink::Unavailable { why } = &inner.link {
                    return failed(why);
                }
                let Inner {
                    stream,
                    asked,
                    features,
                    ..
                } = &mut *inner;
                let features = *features;
                match stream.as_mut() {
                    Some(stream) => {
                        let (tx, rx) = mpsc::channel();
                        asked.insert(id, tx);
                        match write_gated(stream, features, request) {
                            Ok(()) => Some(rx),
                            Err(chasm_device_protocol::Error::NotNegotiated(_)) => {
                                asked.remove(&id);
                                return Ok(Answer::Refused(
                                    Refusal::Unsupported,
                                    "the device was started by an older version of Chasm; \
                                     close and reopen it"
                                        .to_owned(),
                                ));
                            }
                            Err(_) => {
                                asked.remove(&id);
                                Some(rx)
                            }
                        }
                    }
                    None => None,
                }
            };
            let Some(answer) = answer else {
                thread::sleep(POLL);
                continue;
            };
            sent = true;
            loop {
                match answer.recv_timeout(POLL * 2) {
                    Ok(answer) => return Ok(answer),
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                if Instant::now() >= deadline {
                    self.inner().asked.remove(&id);
                    break;
                }
                if !canceled && gone.load(Ordering::SeqCst) {
                    canceled = true;
                    if let Some(stream) = &mut self.inner().stream {
                        let _ = write_gated(stream, Features::EMPTY, &Request::CancelAct { id });
                    }
                }
            }
            // The connection is about to be noticed as lost.
            thread::sleep(POLL);
        }
    }

    fn answered(&self, id: u128, answer: Answer) {
        let waiting = self.inner().asked.remove(&id);
        if let Some(waiting) = waiting {
            let _ = waiting.send(answer);
        }
    }

    /// Whether someone watches the device or acts on it now.
    pub fn in_use(&self) -> bool {
        let inner = self.inner();
        inner.state.watched || inner.state.acting
    }

    pub fn used_ms(&self) -> i64 {
        self.used_ms.load(Ordering::Relaxed)
    }

    /// Stops following the run, leaving it to the next chasmd.
    pub fn leave(&self) {
        self.left.store(true, Ordering::SeqCst);
        if let Some(stream) = self.inner().stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Ends the run and waits until it is over, recordings included.
    pub fn end(&self) {
        self.ending.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + END;
        let mut asked = false;
        while Instant::now() < deadline {
            match run::status(&self.dir) {
                Ok(Status::Ended(_)) | Err(_) => return self.leave(),
                Ok(Status::Unserved) => break,
                Ok(Status::Served(_)) => {}
            }
            if !asked && let Some(stream) = &mut self.inner().stream {
                asked = write_gated(stream, Features::EMPTY, &Request::Shutdown {}).is_ok();
            }
            thread::sleep(POLL);
        }
        self.leave();
        end_unfollowed(&self.dir);
    }

    /// Ends the run, and deletes it if the device was called off before
    /// anybody could use it: nobody looks back on that.
    pub fn end_or_drop(&self) {
        self.end();
        if self.unused.load(Ordering::SeqCst) {
            delete_run(&self.dir);
        }
    }

    /// Has it look as if its shim were connected and `control` had it, or,
    /// with `None`, weren't yet. Nothing answers on it. An agent in control
    /// last acted `ago`.
    #[cfg(test)]
    pub fn pretend(&self, control: Option<Option<Actor>>, ago: Duration) {
        self.ending.store(true, Ordering::SeqCst);
        self.work.pretend(ago);
        self.set(|inner| {
            inner.link = match control {
                Some(_) => DeviceLink::Connected {},
                None => DeviceLink::Connecting {},
            };
            inner.state.control = control.flatten();
        });
    }

    fn stopped(&self) -> bool {
        self.left.load(Ordering::SeqCst)
    }

    fn set(&self, f: impl FnOnce(&mut Inner)) {
        f(&mut self.inner());
        (self.changed)();
    }

    fn fail(&self, why: String) {
        eprintln!("chasmd: device {}: {why}", self.device);
        self.set(|inner| {
            inner.link = DeviceLink::Unavailable { why };
            inner.stream = None;
            inner.asked.clear();
            inner.state = DeviceState::default();
        });
    }

    /// Keeps the run served and followed until it is over or left.
    fn keep(&self) {
        let mut tries = 0;
        while !self.stopped() {
            match run::status(&self.dir) {
                Ok(Status::Ended(_)) if self.ending.load(Ordering::SeqCst) => return,
                Ok(Status::Ended(_)) => return self.fail("the device's viewer ended".to_owned()),
                Err(e) => return self.fail(format!("cannot read the device's run: {e}")),
                Ok(Status::Unserved) if self.ending.load(Ordering::SeqCst) => return,
                Ok(Status::Unserved) => {
                    if tries == TRIES {
                        return self.fail(self.why_not_served());
                    }
                    tries += 1;
                    if let Err(e) = self.spawn() {
                        return self.fail(e);
                    }
                }
                Ok(Status::Served(_)) => {}
            }
            match self.connect() {
                Ok(Some(reader)) => {
                    tries = 0;
                    self.listen(reader);
                    if !self.stopped() {
                        self.set(|inner| {
                            inner.link = DeviceLink::Connecting {};
                            inner.stream = None;
                            inner.asked.clear();
                        });
                    }
                }
                Ok(None) => {}
                Err(why) => return self.fail(why),
            }
            thread::sleep(POLL);
        }
    }

    /// What the shim last said, if it died before it served.
    fn why_not_served(&self) -> String {
        let log = fs::read_to_string(self.dir.join(SHIM_LOG)).unwrap_or_default();
        let last = log.lines().rev().find(|l| !l.trim().is_empty());
        last.map_or("the device's viewer doesn't start".to_owned(), |l| {
            l.trim()
                .trim_start_matches("chasm-device-shim: ")
                .to_owned()
        })
    }

    fn spawn(&self) -> Result<(), String> {
        let bin = self.shims.bin.as_ref()?;
        // The Xcode chosen for simctl is the shim's too.
        let mut env = crate::launch::child_env(
            &crate::profile::Profile::implicit(),
            None,
            std::env::vars_os(),
            |key| key == "DEVELOPER_DIR",
        )?;
        crate::launch::managed_env(&self.shims.paths, &mut env, None);
        let mut command = Command::new(bin);
        command
            .arg(&self.dir)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        match session_dir::open_append(&self.dir.join(SHIM_LOG)) {
            Ok(log) => command.stderr(log),
            Err(_) => command.stderr(Stdio::null()),
        };
        chasm_core::spawn::reset_signal_mask(&mut command);
        #[cfg(windows)]
        let child = chasm_core::spawn::detached(&mut command);
        #[cfg(unix)]
        let child = chasm_core::spawn::spawn(&mut command);
        let mut child = child.map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
        // It takes the run's lock at once, or ends.
        let end = Instant::now() + START;
        while Instant::now() < end {
            if !matches!(run::status(&self.dir), Ok(Status::Unserved)) {
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                return Ok(());
            }
            thread::sleep(POLL);
        }
        thread::spawn(move || child.wait());
        Ok(())
    }

    /// Connects to the shim. `None` if it died first, or this was left.
    fn connect(&self) -> Result<Option<BufReader<IpcStream>>, String> {
        let socket = run::socket_path(&self.shims.paths, &self.device, &self.id)
            .map_err(|e| e.to_string())?;
        let end = Instant::now() + START;
        let stream = loop {
            if self.stopped() || !matches!(run::status(&self.dir), Ok(Status::Served(_))) {
                return Ok(None);
            }
            match IpcStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(_) if Instant::now() < end => thread::sleep(POLL),
                Err(e) => return Err(format!("the device's viewer doesn't answer: {e}")),
            }
        };
        let hello = Hello {
            protocol: PROTOCOL,
            channel: self.shims.paths.channel.to_string(),
            role: Role::Daemon,
            epoch: self.shims.epoch,
            device_id: self.device.clone(),
            run_id: self.id.clone(),
            features: Features(Features::FOLD.0 | Features::ANDROID_BUTTONS.0),
        };
        let Ok(mut write) = stream.try_clone() else {
            return Ok(None);
        };
        let _ = stream.set_read_timeout(Some(START));
        let mut reader = BufReader::new(stream);
        if write_gated(&mut write, Features::EMPTY, &Request::Hello(hello)).is_err() {
            return Ok(None);
        }
        let welcome = match read_msg::<Event>(&mut reader) {
            Ok(Some(Event::Welcome(welcome))) => welcome,
            Ok(Some(Event::Refused { reason, detail, .. })) => {
                return Err(match reason {
                    Refusal::UnsupportedProtocol => {
                        "the device's viewer is of another version of Chasm; \
                         close the device and open it again"
                            .to_owned()
                    }
                    reason => format!("the device's viewer refused chasmd: {reason:?} {detail}"),
                });
            }
            _ => return Ok(None),
        };
        let _ = reader.get_ref().set_read_timeout(None);
        let tail = Request::Tail {
            from: Cursor::End,
            kinds: Kinds::INPUT.or(Kinds::ACTION),
        };
        if write_gated(&mut write, Features::EMPTY, &tail).is_err() {
            return Ok(None);
        }
        self.set(|inner| {
            inner.link = DeviceLink::Connected {};
            inner.features = welcome.features;
            inner.follow(welcome.state);
            inner.features = welcome.features.intersection(Features::ANDROID_BUTTONS);
            inner.stream = Some(write);
            // Before anything else, which it might let through.
            inner.tell_lock();
        });
        if self.stopped() {
            // Left meanwhile, when there was no stream to close.
            self.leave();
        }
        Ok(Some(reader))
    }

    /// Follows the shim until the connection ends.
    fn listen(&self, mut reader: BufReader<IpcStream>) {
        while let Ok(Some(event)) = read_msg::<Event>(&mut reader) {
            match event {
                Event::State(state) => self.set(|inner| inner.follow(*state)),
                Event::Tailed(chunk) if !chunk.frames.is_empty() => {
                    self.used_ms.store(now_ms(), Ordering::Relaxed);
                }
                Event::Refused {
                    reason: Refusal::Fenced,
                    ..
                } => {
                    // A later chasmd follows it.
                    self.left.store(true, Ordering::SeqCst);
                    return;
                }
                Event::ActDone { id, result } => self.answered(id, Answer::Acted(result)),
                Event::Tree { req, tree } => self.answered(req.into(), Answer::Tree(tree)),
                Event::Screenshot { req, file } => {
                    let file = self.dir.join(run::MEDIA_DIR).join(file);
                    self.answered(req.into(), Answer::Screenshot(file));
                }
                Event::Refused {
                    reason,
                    request: Some(request),
                    detail,
                } => {
                    let id = match request {
                        RequestId::Req(req) => req.into(),
                        RequestId::Act(id) => id,
                    };
                    self.answered(id, Answer::Refused(reason, detail));
                }
                Event::Ended { .. } => return,
                _ => {}
            }
        }
    }
}
