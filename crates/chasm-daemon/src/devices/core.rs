//! Who has which device, and what each is doing.
//!
//! One thread, [`Core::manage`], decides: what runs, what waits, what stops.
//! What takes long runs on threads of its own, one per device or base at a
//! time: [`Core::start`], [`Core::stop`], [`Core::prepare_base`] and
//! [`Core::empty_trash`].
//!
//! # Lock ordering
//!
//! `subs` → `state` → `db`, and none is held during a simulator operation.
//! A [`super::copies::Copying`] takes them when it is dropped.
//!
//! # Crashes
//!
//! Every step is recorded before it is taken ([`store`]), so a chasmd that
//! starts finds what the one before it left: a simulator that was being
//! made goes to the trash, a booted one is taken up again through the same
//! [`Core::start`] that boots one, and so is checked again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chasm_protocol::{
    DEVICE_UNUSED_MINS, DevicePhase, DevicePlatform, DeviceProblem, DeviceReport, DeviceStep,
    DeviceSystem, DeviceWait, UnrecordedDevice, WorktreeRef,
};
use chasm_run::sample::Pressure;
use rusqlite::Connection;

use super::asks::Teller;
use super::builds::Builds;
use super::copies::{Copies, Copy};
use super::hold::{Holder, Who};
use super::memory::{self, CEILING, Room};
use super::probe::Probes;
use super::runs::{Run, Shims};
use super::sim::{DeviceDriver, DriverRegistry};
use super::slim::Profile;
use super::snapshot::Subs;
use super::store::{self, Base, Device, Of};
use crate::now_ms;

/// How long things take, shorter in tests.
#[derive(Clone, Debug)]
pub(super) struct Timings {
    /// How often the booted simulators are counted.
    pub tick: Duration,
    /// How long after a simulator stopped by itself it is known whether
    /// the others did too.
    pub settle: Duration,
    /// How long a device nobody has or uses keeps running.
    pub idle: Duration,
    /// How long a worktree keeps a device it doesn't use.
    pub lapse: Duration,
    pub first_boot: Duration,
    pub boot: Duration,
    /// How long after its boot a device may show nothing to use before it is
    /// let go all the same.
    pub shows: Duration,
    /// How long the system may take to list the apps on a clone.
    pub listing: Duration,
    /// How long a simulator whose making was cut off may still turn up.
    pub late: Duration,
    /// The wait before the first start after an outage, and after the ones
    /// that follow it.
    pub backoff: [Duration; 4],
    /// How long without an outage until the next counts as the first.
    pub quiet: Duration,
    pub housekeeping: Duration,
    /// How often the memory of a device is measured, and how long after it
    /// is ready first: it grows for minutes after it boots.
    pub measure: Duration,
    /// How long an agent waits to know who has control of a device. The
    /// shim of one gets as long to serve.
    pub known: Duration,
    /// How often it is seen whether the projects still are what they were.
    pub projects: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        let secs = Duration::from_secs;
        Self {
            tick: secs(2),
            settle: secs(10),
            idle: secs(120),
            lapse: secs(u64::from(DEVICE_UNUSED_MINS) * 60),
            first_boot: secs(900),
            boot: secs(300),
            shows: crate::test_time::or_env("CHASM_TEST_DEVICE_SHOWS_MS", secs(20)),
            listing: secs(60),
            late: secs(600),
            backoff: [secs(5), secs(30), secs(120), secs(600)],
            quiet: secs(1800),
            housekeeping: secs(600),
            measure: secs(60),
            known: secs(30),
            projects: secs(15),
        }
    }
}

pub(super) fn problem(message: impl Into<String>, hint: impl Into<String>) -> DeviceProblem {
    DeviceProblem {
        message: message.into(),
        hint: hint.into(),
        ..DeviceProblem::default()
    }
}

pub(super) fn internal(e: impl ToString) -> DeviceProblem {
    problem(format!("chasmd's records failed: {}", e.to_string()), "")
}

/// A device that isn't off.
pub(super) struct Live {
    pub(super) platform: DevicePlatform,
    pub(super) stage: Stage,
    pub(super) udid: Option<String>,
    /// Which boot of the simulator was checked.
    pub(super) boot: Option<u64>,
    pub(super) cancel: Arc<AtomicBool>,
    /// An earlier chasmd booted it.
    pub(super) taken_up: bool,
    pub(super) run: Option<Arc<Run>>,
    pub(super) used_ms: i64,
    /// Operations in progress on it.
    pub(super) busy: usize,
    /// When it became ready, for telling what was counted before.
    pub(super) ready: Instant,
    /// What it runs with; `None` until it is about to boot.
    pub(super) profile: Option<Profile>,
    /// The physical memory it takes.
    pub(super) memory: Option<u64>,
    /// When its memory was last measured, or began to be.
    pub(super) measured: Instant,
}

pub(super) enum Stage {
    Starting {
        step: DeviceStep,
        since_ms: i64,
        detail: Option<String>,
    },
    Ready,
    /// It stopped by itself; what else did is being found out.
    Lost {
        since: Instant,
        /// What was booted before.
        before: HashMap<String, u64>,
        at: SystemTime,
    },
    Stopping,
}

pub(super) struct BaseWork {
    pub(super) platform: DevicePlatform,
    pub(super) since_ms: i64,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) udid: Option<String>,
    /// Whether it takes a place of its own, and not that of the device it
    /// is prepared for.
    pub(super) own: bool,
}

pub(super) struct Outage {
    pub(super) at: Instant,
    pub(super) count: u32,
    pub(super) retry: Instant,
    pub(super) retry_ms: i64,
    pub(super) worktrees: Vec<WorktreeRef>,
    pub(super) over: bool,
}

pub(super) struct PlatformState {
    pub(super) recovered: bool,
    pub(super) counted_ok: bool,
    pub(super) discovery: Option<DeviceProblem>,
    pub(super) copies: Copies,
    pub(super) booted: HashMap<String, u64>,
    /// When `booted` was counted.
    pub(super) counted: SystemTime,
    pub(super) problem: Option<DeviceProblem>,
    /// Why the simulators there are couldn't be listed when last tried.
    pub(super) unlisted: Option<DeviceProblem>,
    pub(super) unrecorded: Vec<UnrecordedDevice>,
    /// `None` until it was looked for.
    pub(super) installed: Option<Vec<DeviceSystem>>,
    pub(super) outage: Option<Outage>,
}

impl State {
    pub(super) fn platform(&mut self, platform: DevicePlatform) -> &mut PlatformState {
        self.platforms
            .get_mut(&platform)
            .expect("registered platform")
    }
}

pub(super) struct State {
    pub(super) enabled: bool,
    /// The config was read: `enabled` is the user's word.
    pub(super) configured: bool,
    /// How many devices the user allows, if they set it.
    pub(super) limit: Option<usize>,
    /// The machine's memory.
    pub(super) room: Option<Room>,
    /// What the device that starts next is expected to take.
    pub(super) need: u64,
    /// The same of one that a worktree without any opens.
    pub(super) need_new: u64,
    /// This chasmd stops.
    pub(super) leaving: bool,
    /// The manager is asked to look again at once.
    pub(super) poked: bool,
    /// Turned off, with simulators left to shut down.
    pub(super) winding_down: bool,
    pub(super) live: BTreeMap<String, Live>,
    pub(super) bases: HashMap<String, BaseWork>,
    pub(super) platforms: HashMap<DevicePlatform, PlatformState>,
    pub(super) pressure: Pressure,
    pub(super) unused: HashSet<String>,
    pub(super) emptying: bool,
    pub(super) trash_at: Instant,
    pub(super) housekeeping_at: Instant,
    /// The projects are being looked at, or are next at `look_at`.
    pub(super) looking: bool,
    pub(super) look_at: Instant,
}

pub(super) struct Core {
    pub drivers: DriverRegistry,
    pub shims: Shims,
    /// Launches apps so that they tell where their views come from.
    pub probes: Probes,
    /// Names this boot of the machine.
    pub(super) boot: String,
    pub(super) t: Timings,
    db: Mutex<Connection>,
    state: Mutex<State>,
    wake: Condvar,
    pub(super) subs: Mutex<Subs>,
    pub(super) builds: Builds,
    /// Held by whoever boots, shuts down or clones a base.
    pub(super) base_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Prompts agents. Not set where there are none.
    pub teller: OnceLock<Teller>,
    /// Tells of agents by their session. Not set where there are none.
    pub who: OnceLock<Who>,
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What waits for a place, first come, first served.
pub(super) enum Waiting {
    Device(String),
    Base(String),
}

impl Core {
    pub fn new(
        drivers: DriverRegistry,
        shims: Shims,
        boot: String,
        db: Connection,
        t: Timings,
    ) -> Arc<Self> {
        let now = Instant::now();
        let platforms = drivers
            .iter()
            .map(|(p, _)| {
                (
                    p,
                    PlatformState {
                        recovered: false,
                        counted_ok: false,
                        discovery: None,
                        copies: Copies::default(),
                        booted: HashMap::new(),
                        counted: SystemTime::now(),
                        problem: None,
                        unlisted: None,
                        unrecorded: Vec::new(),
                        installed: None,
                        outage: None,
                    },
                )
            })
            .collect();
        Arc::new(Self {
            drivers,
            probes: Probes::new(shims.paths.runtime_dir.join("probe")),
            shims,
            boot,
            t,
            db: Mutex::new(db),
            state: Mutex::new(State {
                enabled: false,
                configured: false,
                limit: Some(1),
                room: None,
                need: memory::guess(true),
                need_new: memory::guess(true),
                leaving: false,
                platforms,
                poked: false,
                winding_down: false,
                live: BTreeMap::new(),
                bases: HashMap::new(),
                pressure: Pressure::Normal,
                unused: HashSet::new(),
                emptying: false,
                trash_at: now,
                housekeeping_at: now,
                looking: false,
                look_at: now,
            }),
            wake: Condvar::new(),
            subs: Mutex::default(),
            builds: Builds::default(),
            base_locks: Mutex::default(),
            teller: OnceLock::new(),
            who: OnceLock::new(),
        })
    }

    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn db(&self) -> MutexGuard<'_, Connection> {
        lock(&self.db)
    }

    pub fn leaving(&self) -> bool {
        self.state().leaving
    }

    pub fn enabled(&self) -> bool {
        let st = self.state();
        st.enabled && !st.leaving
    }

    /// Runs `f` on a device that isn't off and publishes what it changed.
    pub(super) fn with_live(&self, id: &str, f: impl FnOnce(&mut Live)) {
        if let Some(live) = self.state().live.get_mut(id) {
            f(live);
        }
        self.changed();
    }

    pub fn poke(&self) {
        self.state().poked = true;
        self.wake.notify_all();
    }

    /// Without a `limit`, as many devices may run as there is memory for.
    pub fn configure(&self, enabled: bool, limit: Option<usize>) {
        {
            let mut st = self.state();
            st.limit = limit.map(|n| n.clamp(1, CEILING));
            if st.enabled && !enabled {
                for state in st.platforms.values_mut() {
                    state.problem = None;
                    state.unlisted = None;
                    state.discovery = None;
                    state.outage = None;
                    state.unrecorded.clear();
                }
                self.close_all(&mut st);
            }
            if enabled && !st.enabled {
                // What is wrong was forgotten when they were turned off.
                st.housekeeping_at = Instant::now();
            }
            st.enabled = enabled;
            st.configured = true;
        }
        self.changed();
        self.poke();
    }

    /// While devices are off, has what is to be deleted deleted.
    pub fn wind_down(&self) {
        {
            let mut st = self.state();
            if st.enabled || !self.has_trash() {
                return;
            }
            st.winding_down = true;
        }
        self.poke();
    }

    fn has_trash(&self) -> bool {
        !store::trash(&self.db()).unwrap_or_default().is_empty()
    }

    /// Gives every device up and calls off what is being prepared.
    fn close_all(&self, st: &mut State) {
        st.winding_down = true;
        st.trash_at = Instant::now();
        {
            let db = self.db();
            for lease in store::leases(&db).unwrap_or_default() {
                let _ = store::release(&db, &lease.device);
            }
            for base in store::bases(&db).unwrap_or_default() {
                let _ = store::ask_base(&db, &base.id, None);
            }
        }
        for work in st.bases.values() {
            work.cancel.store(true, Ordering::SeqCst);
        }
        for live in st.live.values() {
            live.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Shuts every device down, for a channel that goes away.
    pub fn end(self: &Arc<Self>, limit: Duration) {
        self.configure(false, Some(1));
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            let st = self.state();
            if st.live.is_empty() && st.bases.is_empty() {
                return;
            }
            drop(st);
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Leaves every device as it is, for the next chasmd.
    pub fn leave(&self) {
        let runs: Vec<_> = {
            let mut st = self.state();
            st.leaving = true;
            self.wake.notify_all();
            st.live.values().filter_map(|l| l.run.clone()).collect()
        };
        for run in runs {
            run.leave();
        }
    }

    // Deciding

    pub(super) fn platform_wait(st: &State, p: DevicePlatform) -> Option<DeviceWait> {
        let Some(state) = st.platforms.get(&p).filter(|state| state.counted_ok) else {
            return Some(DeviceWait::Slot {});
        };
        if let Some(o) = &state.outage
            && !o.over
        {
            if Instant::now() < o.retry {
                return Some(DeviceWait::Outage {
                    retry_ms: o.retry_ms,
                });
            }
            let starting = |l: &Live| !matches!(l.stage, Stage::Ready);
            if st.live.values().any(|l| l.platform == p && starting(l))
                || st.bases.values().any(|b| b.platform == p)
            {
                return Some(DeviceWait::Slot {});
            }
        }
        None
    }

    pub(super) fn wait(&self, st: &State) -> Option<DeviceWait> {
        let (ours, elsewhere) = (ours(st), elsewhere(st));
        let stopping =
            |l: &Live| matches!(l.stage, Stage::Stopping) || l.cancel.load(Ordering::SeqCst);
        let wait = if ours >= st.limit.unwrap_or(CEILING) {
            Some(DeviceWait::Slot {})
        } else if ours + elsewhere >= CEILING {
            Some(DeviceWait::Elsewhere {})
        } else if st.pressure == Pressure::Critical
            // The user's own number holds however little is left.
            || (st.limit.is_none()
                && ours + elsewhere > 0
                && (st.pressure == Pressure::Warning || more(st) == 0))
        {
            Some(DeviceWait::Memory {})
        } else {
            None
        };
        // One of Chasm's own is about to give back what is missing, so
        // nobody needs to make room outside it.
        match wait {
            Some(_) if st.live.values().any(stopping) => Some(DeviceWait::Slot {}),
            wait => wait,
        }
    }

    /// Runs until chasmd stops.
    pub fn manage(self: Arc<Self>) {
        loop {
            {
                let mut st = self.state();
                loop {
                    if st.leaving {
                        return;
                    }
                    // While off, all there is to do is to shut down what
                    // records say was booted, and to delete what they say
                    // is to go.
                    let busy = !st.live.is_empty() || !st.bases.is_empty();
                    if st.enabled || st.winding_down || busy {
                        break;
                    }
                    if st.platforms.values().any(|p| !p.recovered)
                        && (self.left_booted() || self.has_trash())
                    {
                        break;
                    }
                    st = self.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            }
            self.tick();
            self.changed();
            let st = self.state();
            let idle = |st: &mut State| !st.leaving && !st.poked;
            let waited = self.wake.wait_timeout_while(st, self.t.tick, idle);
            waited.unwrap_or_else(|e| e.into_inner()).0.poked = false;
        }
    }

    fn left_booted(&self) -> bool {
        let db = self.db();
        let devices = store::devices(&db).unwrap_or_default();
        let bases = store::bases(&db).unwrap_or_default();
        let boot = Some(&self.boot);
        devices.iter().any(|d| d.sim.booted_in.as_ref() == boot)
            || bases.iter().any(|b| b.sim.booted_in.as_ref() == boot)
    }

    pub(super) fn tick(self: &Arc<Self>) {
        let begun = Instant::now();
        let at = SystemTime::now();
        let counts: Vec<_> = self
            .drivers
            .iter()
            .map(|(p, driver)| {
                let booted = driver.booted();
                let lost = self
                    .state()
                    .live
                    .values()
                    .filter(|l| l.platform == p)
                    .filter_map(|l| match l.stage {
                        Stage::Lost { at, .. } => Some(at),
                        _ => None,
                    })
                    .min();
                let crashed = lost.is_some_and(|at| driver.service_crashed_since(at));
                self.settle_copies(p, driver);
                (p, booted, crashed)
            })
            .collect();
        let pressure = self.drivers.host.pressure();
        let room = self.drivers.host.room();
        let host = self.drivers.host.host();

        let mut st = self.state();
        if st.leaving {
            return;
        }
        self.look_at_projects(&mut st);
        st.pressure = pressure.unwrap_or(Pressure::Normal);
        st.room = room;
        for (p, booted, crashed) in counts {
            let state = st.platform(p);
            state.counted_ok = booted.is_ok();
            match booted {
                Ok(booted) => {
                    let before = std::mem::replace(&mut state.booted, booted);
                    let last = std::mem::replace(&mut state.counted, at);
                    if state
                        .problem
                        .as_ref()
                        .is_some_and(|e| e.message.starts_with(UNCOUNTED))
                    {
                        state.problem = None;
                    }
                    if !state.recovered {
                        state.recovered = true;
                        self.recover(&mut st, p);
                    }
                    self.look_for_lost(&mut st, p, &before, last, begun);
                    self.settle_lost(&mut st, p, crashed);
                }
                Err(e) if st.enabled => {
                    let why = e.problem();
                    st.platform(p).problem =
                        Some(problem(format!("{UNCOUNTED}: {}", why.message), why.hint));
                }
                Err(_) => {}
            }
        }
        if st.enabled {
            self.look_at_costs(&mut st, &host);
        }
        self.release_unused(&mut st);
        if st.enabled {
            self.schedule(&mut st);
            for (p, _) in self.drivers.iter() {
                self.end_outage(&mut st, p);
            }
        }
        self.clean_up(&mut st);
        drop(st);
        self.end_holds();
        self.settle_asks();
    }

    /// Works out what the next device needs, and measures devices that are
    /// due.
    fn look_at_costs(self: &Arc<Self>, st: &mut State, host: &str) {
        let (costs, leases, bases, devices) = {
            let db = self.db();
            (
                store::costs(&db, host).unwrap_or_default(),
                store::leases(&db).unwrap_or_default(),
                store::bases(&db).unwrap_or_default(),
                store::devices(&db).unwrap_or_default(),
            )
        };
        let cost = |platform: DevicePlatform, system: &str, profile: &Profile| {
            let name = profile.to_string();
            let known = costs
                .iter()
                .find(|c| c.platform == platform && c.system == system && c.profile == name);
            known.map_or_else(|| memory::guess(*profile != Profile::Stock), |c| c.bytes)
        };
        // A new device is of the kind used last, else of the newest system.
        let last = bases
            .iter()
            .max_by_key(|b| b.used_ms)
            .map(|b| (b.platform, &b.system));
        let system = last.or_else(|| {
            self.drivers
                .iter()
                .find_map(|(p, _)| Some((p, &st.platforms[&p].installed.as_ref()?.last()?.system)))
        });
        st.need_new = system.map_or_else(
            || memory::guess(true),
            |(p, system)| {
                let profile = devices
                    .iter()
                    .filter(|d| d.platform == p)
                    .max_by_key(|d| d.used_ms)
                    .and_then(|d| d.profile.as_deref());
                cost(
                    p,
                    system,
                    &if p == DevicePlatform::Ios {
                        Profile::named(profile.unwrap_or("slim")).on(system)
                    } else {
                        Profile::Stock
                    },
                )
            },
        );
        st.need = match next(st, &leases, &bases).as_ref() {
            Some(Waiting::Base(id)) => (bases.iter().find(|b| b.id == *id)).map_or_else(
                || memory::guess(false),
                |b| cost(b.platform, &b.system, &Profile::Stock),
            ),
            Some(Waiting::Device(id)) => {
                let device = devices.iter().find(|d| d.id == *id);
                let lease = leases.iter().find(|l| l.device == *id);
                match (device, lease) {
                    (Some(d), Some(l)) => cost(
                        d.platform,
                        &d.system,
                        &Profile::named(&l.profile).on(&d.system),
                    ),
                    _ => memory::guess(false),
                }
            }
            None => st.need_new,
        };
        for (id, l) in &mut st.live {
            let due = matches!(l.stage, Stage::Ready) && l.measured.elapsed() >= self.t.measure;
            let (true, Some(udid), Some(profile)) = (due, &l.udid, &l.profile) else {
                continue;
            };
            let Some(d) = devices.iter().find(|d| d.id == *id) else {
                continue;
            };
            l.measured = Instant::now();
            let kind = (
                d.platform,
                host.to_owned(),
                d.system.clone(),
                profile.to_string(),
            );
            let (core, id, udid) = (self.clone(), id.clone(), udid.clone());
            thread::spawn(move || core.measure(&id, &udid, kind));
        }
    }

    /// Measures what a device takes and remembers it for the next of its
    /// `kind`: the version of macOS, the system and the profile.
    fn measure(&self, id: &str, udid: &str, kind: (DevicePlatform, String, String, String)) {
        let (platform, host, system, profile) = kind;
        let Ok(driver) = self.drivers.get(platform) else {
            return;
        };
        // One being shut down can't be measured, or has no processes left,
        // which is no news.
        let Some(bytes) = driver.memory(udid).ok().filter(|b| *b > 0) else {
            return;
        };
        self.with_live(id, |l| l.memory = Some(bytes));
        let same =
            |c: &store::Cost| c.platform == platform && c.system == system && c.profile == profile;
        let known = (store::costs(&self.db(), &host)
            .unwrap_or_default()
            .into_iter())
        .find(same);
        let cost = store::Cost {
            platform,
            system,
            profile,
            bytes: memory::expected(known.map(|c| c.bytes), bytes),
        };
        let _ = store::set_cost(&self.db(), &host, &cost);
    }

    /// Takes up what an earlier chasmd left.
    fn recover(self: &Arc<Self>, st: &mut State, p: DevicePlatform) {
        st.winding_down |= !st.enabled;
        let result = (|| -> rusqlite::Result<()> {
            let mut db = self.db();
            let now = now_ms();
            for base in store::bases(&db)?.into_iter().filter(|b| b.platform == p) {
                // One not prepared to the end is made anew. The trash shuts
                // down what is booted.
                if base.sim.name.is_some() && base.prepared_ms.is_none() {
                    store::drop_sim(&mut db, Of::Base(&base.id), now)?;
                }
            }
            for (platform, name, source) in store::copies(&db, &self.boot)? {
                if platform != p {
                    continue;
                }
                st.platform(p).copies.add(Copy {
                    name,
                    source,
                    left: Some(Instant::now()),
                });
            }
            let mut stopped = HashSet::new();
            for d in store::devices(&db)?.into_iter().filter(|d| d.platform == p) {
                if d.sim.name.is_some() && d.sim.udid.is_none() {
                    store::drop_sim(&mut db, Of::Device(&d.id), now)?;
                }
                let Some(booted_in) = &d.sim.booted_in else {
                    continue;
                };
                let udid = d.sim.udid.clone().unwrap_or_default();
                if *booted_in != self.boot {
                    // The machine restarted: whoever used it is gone.
                    store::booted(&db, Of::Device(&d.id), None)?;
                    store::release(&db, &d.id)?;
                } else if !st.platforms[&p].booted.contains_key(&udid) {
                    store::booted(&db, Of::Device(&d.id), None)?;
                    stopped.insert(d.id);
                } else {
                    let mut live = Live::new(p, Some(udid), DeviceStep::Check {}, d.used_ms);
                    live.taken_up = true;
                    live.cancel.store(!st.enabled, Ordering::SeqCst);
                    self.spawn_start(&d.id, &live);
                    st.live.insert(d.id.clone(), live);
                }
            }
            let lapse = self.t.lapse.as_millis() as i64;
            let boot_ms = (chasm_run::procs::boot_time_us()).map_or(0, |us| (us / 1000) as i64);
            for lease in store::leases(&db)?.into_iter().filter(|l| l.platform == p) {
                // One that waits for a place isn't used, however long.
                let lapsed = stopped.contains(&lease.device) && now - lease.used_ms > lapse;
                if !st.enabled || lapsed || lease.asked_ms < boot_ms {
                    store::release(&db, &lease.device)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            st.platform(p).problem = Some(internal(e));
        }
    }

    fn look_for_lost(
        self: &Arc<Self>,
        st: &mut State,
        p: DevicePlatform,
        before: &HashMap<String, u64>,
        last: SystemTime,
        begun: Instant,
    ) {
        let booted = &st.platforms[&p].booted;
        let live = &mut st.live;
        for (id, l) in live.iter_mut() {
            if l.platform != p || l.ready > begun {
                continue;
            }
            if let Stage::Lost { since, .. } = &l.stage
                && since.elapsed() < self.t.settle
                && let (Some(udid), Some(boot)) = (&l.udid, l.boot)
                && booted.get(udid) == Some(&boot)
            {
                l.stage = Stage::Ready;
            }
            if !matches!(l.stage, Stage::Ready) {
                continue;
            }
            let Some(udid) = &l.udid else { continue };
            match (booted.get(udid), l.boot) {
                (Some(n), Some(checked)) if *n != checked => {
                    // Booted again outside Chasm: what was checked isn't
                    // what runs.
                    l.stage = Stage::Starting {
                        step: DeviceStep::Check {},
                        since_ms: now_ms(),
                        detail: None,
                    };
                    self.spawn_start(id, l);
                }
                (Some(n), None) => l.boot = Some(*n),
                (Some(_), Some(_)) => {}
                (None, _) => {
                    let mut before = before.clone();
                    if let Some(boot) = l.boot {
                        before.insert(udid.clone(), boot);
                    }
                    l.stage = Stage::Lost {
                        since: Instant::now(),
                        before,
                        at: last,
                    };
                }
            }
        }
    }

    /// Decides whether what stopped by itself did so alone.
    fn settle_lost(self: &Arc<Self>, st: &mut State, p: DevicePlatform, crashed: bool) {
        let mut alone = Vec::new();
        let mut together = Vec::new();
        // `before` lacks a device that became ready after the last count.
        let lost = |l: &&Live| l.platform == p && matches!(l.stage, Stage::Lost { .. });
        let several = st.live.values().filter(lost).count() > 1;
        for (id, l) in st.live.iter().filter(|(_, l)| l.platform == p) {
            let Stage::Lost { since, before, .. } = &l.stage else {
                continue;
            };
            let left = before
                .iter()
                .any(|(u, n)| st.platforms[&p].booted.get(u) == Some(n));
            if !left && (crashed || several || before.len() > 1) {
                together.push(id.clone());
            } else if since.elapsed() >= self.t.settle {
                alone.push(id.clone());
            }
        }
        if !together.is_empty() {
            self.declare_outage(st, p);
            for id in &together {
                self.spawn_stop(st, id);
            }
        }
        for id in alone {
            let db = self.db();
            let model = store::device(&db, &id).ok().flatten().map(|d| d.model);
            let why = problem(
                format!("{} stopped unexpectedly", model.unwrap_or_default()),
                "Open it again. Its apps and their data are still there",
            );
            let _ = store::release(&db, &id);
            let _ = store::set_problem(&db, Of::Device(&id), Some(&why));
            drop(db);
            self.spawn_stop(st, &id);
        }
    }

    /// Every simulator stopped at once: leases stay, and their devices
    /// start again after a while that grows if it happens again.
    pub(super) fn declare_outage(&self, st: &mut State, p: DevicePlatform) {
        let now = Instant::now();
        let count = match &st.platforms[&p].outage {
            // Another part of the same one.
            Some(o) if now.duration_since(o.at) < self.t.settle => return,
            Some(o) if now.duration_since(o.at) < self.t.quiet => o.count + 1,
            _ => 1,
        };
        let wait = self.t.backoff[(count as usize - 1).min(self.t.backoff.len() - 1)];
        let db = self.db();
        let leases = store::leases(&db).unwrap_or_default();
        let devices = store::devices(&db).unwrap_or_default();
        drop(db);
        let worktrees = (devices.into_iter())
            .filter(|d| {
                d.platform == p
                    && st.live.contains_key(&d.id)
                    && leases.iter().any(|l| l.device == d.id)
            })
            .map(|d| d.worktree)
            .collect();
        eprintln!("chasmd: every simulator stopped at once ({count} in a row)");
        st.platform(p).outage = Some(Outage {
            at: now,
            count,
            retry: now + wait,
            retry_ms: now_ms() + wait.as_millis() as i64,
            worktrees,
            over: false,
        });
    }

    fn end_outage(&self, st: &mut State, p: DevicePlatform) {
        let Some(o) = &st.platforms[&p].outage else {
            return;
        };
        if o.over {
            if o.at.elapsed() >= self.t.quiet {
                st.platform(p).outage = None;
            }
            return;
        }
        let db = self.db();
        let devices = store::devices(&db).unwrap_or_default();
        let leases = store::leases(&db).unwrap_or_default();
        drop(db);
        let back = |w: &WorktreeRef| {
            // One given up meanwhile isn't waited for.
            !devices.iter().any(|d| {
                let ready = (st.live.get(&d.id)).is_some_and(|l| matches!(l.stage, Stage::Ready));
                d.platform == p
                    && d.worktree == *w
                    && !ready
                    && leases.iter().any(|l| l.device == d.id)
            })
        };
        if Instant::now() >= o.retry && o.worktrees.iter().all(back) {
            st.platform(p).outage.as_mut().expect("there is one").over = true;
        }
    }

    /// Ends leases nobody used for long, and shuts down devices nobody
    /// leases.
    fn release_unused(self: &Arc<Self>, st: &mut State) {
        let now = now_ms();
        let mut stop = Vec::new();
        {
            let db = self.db();
            let leases = store::leases(&db).unwrap_or_default();
            let bases = store::bases(&db).unwrap_or_default();
            let crowded = matches!(
                self.wait(st),
                Some(DeviceWait::Slot {} | DeviceWait::Elsewhere {} | DeviceWait::Memory {})
            );
            let mut wanted = crowded && next(st, &leases, &bases).is_some();
            let State { live, unused, .. } = st;
            for (id, l) in live {
                if !matches!(l.stage, Stage::Ready) {
                    continue;
                }
                let run = l.run.as_ref();
                let in_use = l.busy > 0 || run.is_some_and(|r| r.in_use());
                l.used_ms = l.used_ms.max(run.map_or(0, |r| r.used_ms()));
                if in_use {
                    l.used_ms = now;
                }
                let since = Duration::from_millis((now - l.used_ms).max(0) as u64);
                let mut lease = leases.iter().find(|lease| lease.device == *id);
                if let Some(held) = lease {
                    if since >= self.t.lapse {
                        let _ = store::release(&db, id);
                        unused.insert(id.clone());
                        lease = None;
                    } else if l.used_ms - held.used_ms > 30_000 {
                        let _ = store::used(&db, Of::Device(id), l.used_ms);
                    }
                }
                let off = l.cancel.load(Ordering::SeqCst);
                if off || (lease.is_none() && !in_use && (wanted || since >= self.t.idle)) {
                    stop.push(id.clone());
                    // One place is enough for the first that waits.
                    wanted = false;
                }
            }
        }
        for id in stop {
            self.spawn_stop(st, &id);
        }
    }

    /// Starts what waits longest while there is room.
    fn schedule(self: &Arc<Self>, st: &mut State) {
        loop {
            let (leases, bases) = {
                let db = self.db();
                (
                    store::leases(&db).unwrap_or_default(),
                    store::bases(&db).unwrap_or_default(),
                )
            };
            if self.wait(st).is_some() {
                return;
            }
            match next(st, &leases, &bases) {
                None => return,
                Some(Waiting::Device(id)) => {
                    let device = store::device(&self.db(), &id).ok().flatten();
                    let Some(device) = device else { return };
                    let live = Live::new(
                        device.platform,
                        device.sim.udid,
                        DeviceStep::Boot {},
                        now_ms(),
                    );
                    self.spawn_start(&id, &live);
                    st.live.insert(id, live);
                }
                Some(Waiting::Base(id)) => {
                    let work = BaseWork::new(
                        bases
                            .iter()
                            .find(|b| b.id == id)
                            .expect("queued base")
                            .platform,
                        true,
                    );
                    let platform = work.platform;
                    let cancel = work.cancel.clone();
                    st.bases.insert(id.clone(), work);
                    let core = self.clone();
                    thread::spawn(move || core.prepare_asked(platform, &id, &cancel));
                }
            }
        }
    }

    // Requests

    /// Leases the worktree's device, which starts once there is room.
    pub fn open(
        &self,
        worktree: &WorktreeRef,
        base: Option<&Base>,
        session: Option<&str>,
        profile: &Profile,
    ) -> Result<String, DeviceProblem> {
        let opened = (|| -> rusqlite::Result<Option<String>> {
            let db = self.db();
            let now = now_ms();
            let (id, platform) = match store::of_worktree(&db, &worktree.path)? {
                Some(device) => {
                    if device.sim.name.is_none() {
                        let Some(base) = base else { return Ok(None) };
                        store::rebase(&db, &device.id, base)?;
                        (device.id, base.platform)
                    } else {
                        if base.is_some_and(|b| b.platform != device.platform) {
                            return Ok(None);
                        }
                        (device.id, device.platform)
                    }
                }
                None => {
                    let Some(base) = base else { return Ok(None) };
                    let id = ulid::Ulid::generate().to_string();
                    let device = Device {
                        platform: base.platform,
                        id: id.clone(),
                        worktree: worktree.clone(),
                        base: base.id.clone(),
                        model: base.model.clone(),
                        system: base.system.clone(),
                        sim: Default::default(),
                        used_ms: now,
                        problem: None,
                        profile: None,
                    };
                    store::add_device(&db, &device)?;
                    (id, device.platform)
                }
            };
            let profile = if platform == DevicePlatform::Ios {
                profile.to_string()
            } else {
                "stock".into()
            };
            store::lease(&db, &id, session, &profile, now)?;
            store::set_problem(&db, Of::Device(&id), None)?;
            Ok(Some(id))
        })();
        let result = opened.map_err(internal)?.ok_or_else(no_base)?;
        {
            let mut st = self.state();
            st.unused.remove(&result);
            if let Some(live) = st.live.get_mut(&result) {
                live.used_ms = now_ms();
            }
        }
        self.changed();
        self.poke();
        Ok(result)
    }

    /// Gives the worktree's device up and shuts it down. With `delete`,
    /// deletes its simulator and all that is kept of it.
    pub fn close(self: &Arc<Self>, worktree: &str, delete: bool) -> Result<String, DeviceProblem> {
        let device = store::of_worktree(&self.db(), worktree).map_err(internal)?;
        let none = || problem("this worktree has no device to close", "");
        let id = device.ok_or_else(none)?.id;
        {
            let mut st = self.state();
            st.unused.remove(&id);
            let mut db = self.db();
            store::release(&db, &id).map_err(internal)?;
            store::set_problem(&db, Of::Device(&id), None).map_err(internal)?;
            if delete {
                // What is still running is shut down below, and deleted
                // from the trash once it is.
                store::remove(&mut db, Of::Device(&id), now_ms()).map_err(internal)?;
                st.trash_at = Instant::now();
            }
            drop(db);
            self.shut_down(&mut st, &id);
        }
        self.changed();
        self.poke();
        Ok(id)
    }

    /// Has a device that isn't off shut down, whatever it is doing.
    pub(super) fn shut_down(self: &Arc<Self>, st: &mut State, id: &str) {
        if let Some(live) = st.live.get(id) {
            match live.stage {
                Stage::Starting { .. } => live.cancel.store(true, Ordering::SeqCst),
                _ => self.spawn_stop(st, id),
            }
        }
    }

    /// `session` works in another worktree now, whose device is the one it
    /// may use, so it gives up `worktree`'s if it took it. That one makes
    /// room for others and keeps what is on it. One the user or another
    /// agent took stays theirs, without the session's control of it.
    pub fn session_left(&self, worktree: &str, session: &str) {
        let gone = store::with_side_chats(&self.db(), session);
        if let Some((device, run)) = self.run_of(worktree) {
            for session in gone.unwrap_or_default() {
                run.release_agent(&session);
                let _ = store::forget_ask(&self.db(), &device, Some(&session));
            }
        }
        let released = store::release_taken_by(&self.db(), worktree, session);
        match released {
            Ok(true) => {
                self.changed();
                self.poke();
            }
            Ok(false) => self.changed(),
            Err(e) => eprintln!("chasmd: giving up the device of {worktree}: {e}"),
        }
    }

    /// A worktree is gone for good, and what was its device with it.
    pub fn forget_worktree(self: &Arc<Self>, worktree: &str) {
        let _ = self.close(worktree, true);
    }

    /// Runs `f` on the worktree's device, which must be ready, and keeps
    /// the device from being shut down meanwhile.
    pub fn using<T>(
        &self,
        worktree: &str,
        session: Option<&str>,
        f: impl FnOnce(&dyn DeviceDriver, &str, &Arc<Run>) -> Result<T, DeviceProblem>,
    ) -> Result<(String, T), DeviceProblem> {
        let (id, udid, platform, run) = {
            let mut st = self.state();
            let db = self.db();
            let device = store::of_worktree(&db, worktree).map_err(internal)?;
            let device = device.ok_or_else(no_device)?;
            let id = device.id.clone();
            let live = st.live.get_mut(&id);
            let ready = live.filter(|l| matches!(l.stage, Stage::Ready));
            let Some(live) = ready else {
                return Err(no_device());
            };
            // One about to be shut down for want of use is wanted again.
            let leased = store::leases(&db).map_err(internal)?;
            if !leased.iter().any(|l| l.device == id) {
                let profile = device.profile.as_deref().unwrap_or("stock");
                store::lease(&db, &id, session, profile, now_ms()).map_err(internal)?;
            }
            let run = live.run.clone().ok_or_else(no_device)?;
            live.busy += 1;
            live.used_ms = now_ms();
            (
                id,
                live.udid.clone().unwrap_or_default(),
                live.platform,
                run,
            )
        };
        let result = self
            .drivers
            .get(platform)
            .map_err(|e| e.problem())
            .and_then(|driver| f(driver, &udid, &run));
        self.with_live(&id, |l| {
            l.busy = l.busy.saturating_sub(1);
            l.used_ms = now_ms();
        });
        result.map(|done| (id, done))
    }

    /// Runs `f` on the run of the worktree's device, which must be ready,
    /// with its simulator's ID.
    pub fn driving(
        &self,
        worktree: &str,
        session: Option<&str>,
        f: impl FnOnce(&dyn DeviceDriver, &Arc<Run>, &str) -> DeviceReport,
    ) -> Result<DeviceReport, DeviceProblem> {
        if !self.enabled() {
            return Err(turned_off());
        }
        self.using(worktree, session, |driver, udid, run| {
            Ok(f(driver, run, udid))
        })
        .map(|(_, report)| report)
        .map_err(|_| self.why_not_ready(worktree))
    }

    /// The run of the worktree's device, and the device's ID, if it is
    /// ready.
    pub(super) fn run_of(&self, worktree: &str) -> Option<(String, Arc<Run>)> {
        let st = self.state();
        let device = store::of_worktree(&self.db(), worktree).ok()??;
        let live = st.live.get(&device.id)?;
        let ready = matches!(live.stage, Stage::Ready);
        let run = live.run.clone().filter(|_| ready)?;
        Some((device.id, run))
    }

    /// What the worktree's device is doing instead of being ready.
    pub(super) fn why_not_ready(&self, worktree: &str) -> DeviceProblem {
        let snapshot = self.snapshot();
        let row = (snapshot.devices.iter()).find(|d| d.worktree.path == worktree);
        let Some(row) = row else {
            return no_device();
        };
        let outage = snapshot
            .platforms
            .into_iter()
            .find(|s| s.platform == row.platform)
            .and_then(|s| s.outage)
            .filter(|o| !o.over);
        match &row.phase {
            _ if let Some(outage) = outage => problem(
                format!(
                    "{}, and with it this worktree's device, which is started again",
                    outage.problem.message
                ),
                "Not the app's fault. `chasm device open` returns once it is ready; then launch \
                 the app again",
            ),
            DevicePhase::Queued { position, .. } => problem(
                format!("the device waits for room to run, at place {position}"),
                "`chasm device open` returns once it is ready. `chasm device list` says what it \
                 waits for",
            ),
            DevicePhase::Starting { .. } => problem(
                "the device is still starting",
                "`chasm device open` returns once it is ready",
            ),
            DevicePhase::Ready {} | DevicePhase::Stopping {} | DevicePhase::Off {} => {
                match &row.problem {
                    Some(p) => p.clone(),
                    None => no_device(),
                }
            }
        }
    }

    /// Who has control of the worktree's device, and its run.
    pub(super) fn held_by(&self, worktree: &str) -> (Holder, Option<Arc<Run>>) {
        let st = self.state();
        let device = store::of_worktree(&self.db(), worktree).ok().flatten();
        let Some(device) = device.filter(|_| st.enabled) else {
            return (Holder::Nobody, None);
        };
        // Whoever had one an earlier chasmd booted may have it still.
        let booted = device.sim.booted_in.as_ref() == Some(&self.boot);
        match st.live.get(&device.id) {
            Some(l) if matches!(l.stage, Stage::Stopping) => (Holder::Nobody, None),
            Some(l) => match &l.run {
                Some(run) => (run.holder(), Some(run.clone())),
                None if l.taken_up => (Holder::Unknown, None),
                None => (Holder::Nobody, None),
            },
            None if !st
                .platforms
                .get(&device.platform)
                .is_some_and(|p| p.recovered)
                && booted =>
            {
                (Holder::Unknown, None)
            }
            None => (Holder::Nobody, None),
        }
    }

    /// Has a base prepared for its own sake, with `anew` also if it is.
    pub fn ask_base(&self, id: &str, anew: bool) -> Result<(), DeviceProblem> {
        {
            let st = self.state();
            let mut db = self.db();
            let base = store::base(&db, id)
                .map_err(internal)?
                .ok_or_else(no_base)?;
            if !anew
                && (base.prepared_ms.is_some()
                    || base.asked_ms.is_some()
                    || st.bases.contains_key(id))
            {
                return Ok(());
            }
            if base.prepared_ms.is_some() {
                store::prepared(&db, id, None).map_err(internal)?;
                store::drop_sim(&mut db, Of::Base(id), now_ms()).map_err(internal)?;
            }
            store::ask_base(&db, id, Some(now_ms())).map_err(internal)?;
            store::set_problem(&db, Of::Base(id), None).map_err(internal)?;
        }
        self.changed();
        self.poke();
        Ok(())
    }

    pub fn delete_base(&self, id: &str) -> Result<(), DeviceProblem> {
        {
            let mut st = self.state();
            if let Some(work) = st.bases.get(id) {
                if !work.own {
                    return Err(problem(
                        "a device is being made from the base",
                        "Wait until it is ready, or close it",
                    ));
                }
                work.cancel.store(true, Ordering::SeqCst);
            }
            let mut db = self.db();
            store::base(&db, id)
                .map_err(internal)?
                .ok_or_else(no_base)?;
            store::remove(&mut db, Of::Base(id), now_ms()).map_err(internal)?;
            st.trash_at = Instant::now();
        }
        self.changed();
        self.poke();
        Ok(())
    }
}

/// How the problem starts that says the booted simulators can't be counted.
const UNCOUNTED: &str = "Chasm can't tell which simulators are booted";

pub(super) fn no_device() -> DeviceProblem {
    problem(
        "this worktree has no running device",
        "Open one with `chasm device open`",
    )
}

pub(super) fn turned_off() -> DeviceProblem {
    if crate::remote::on_server() {
        return problem(
            "a server has no devices",
            "They are of the machine Chasm runs on, for the worktrees there",
        );
    }
    problem(
        "devices are turned off",
        "The user can turn them on in Chasm's Settings under Devices, or with \
         `devices.enabled: true` in its config.yaml",
    )
}

pub(super) fn no_base() -> DeviceProblem {
    problem(
        "there is no such base",
        "List them with `chasm device bases`",
    )
}

/// A name for a simulator that no other has.
pub(super) fn sim_name() -> String {
    format!("Chasm {}", ulid::Ulid::generate())
}

impl Live {
    fn new(platform: DevicePlatform, udid: Option<String>, step: DeviceStep, used_ms: i64) -> Self {
        Self {
            platform,
            stage: Stage::Starting {
                step,
                since_ms: now_ms(),
                detail: None,
            },
            udid,
            boot: None,
            cancel: Arc::default(),
            taken_up: false,
            run: None,
            used_ms,
            busy: 0,
            ready: Instant::now(),
            profile: None,
            memory: None,
            measured: Instant::now(),
        }
    }
}

impl BaseWork {
    pub(super) fn new(platform: DevicePlatform, own: bool) -> Self {
        Self {
            platform,
            since_ms: now_ms(),
            cancel: Arc::default(),
            udid: None,
            own,
        }
    }
}

/// How many places Chasm's devices and bases take.
pub(super) fn ours(st: &State) -> usize {
    st.live.len() + st.bases.values().filter(|b| b.own).count()
}

/// How many more devices there is memory for, those that run having grown
/// to what they are expected to take.
fn more(st: &State) -> usize {
    let Some(room) = st.room else { return 0 };
    let growth = |l: &Live| st.need.saturating_sub(l.memory.unwrap_or(0));
    let preparing = st.bases.values().filter(|b| b.own).count() as u64 * st.need;
    let growing: u64 = st.live.values().map(growth).sum::<u64>() + preparing;
    (room.free().saturating_sub(growing) / st.need.max(1)) as usize
}

/// How many devices may run: the user's number, or those that do and as many
/// more as there is room for. One always may.
pub(super) fn limit(st: &State) -> usize {
    let ours = ours(st);
    let left = CEILING.saturating_sub(elsewhere(st));
    (st.limit).unwrap_or_else(|| (ours + more(st)).min(left).max(ours).max(1))
}

pub(super) fn is_active(st: &State, p: DevicePlatform, udid: &str) -> bool {
    st.live
        .values()
        .any(|l| l.platform == p && l.udid.as_deref() == Some(udid))
        || st
            .bases
            .values()
            .any(|b| b.platform == p && b.udid.as_deref() == Some(udid))
}

/// How many simulators are booted that Chasm isn't using.
pub(super) fn elsewhere(st: &State) -> usize {
    st.platforms
        .iter()
        .map(|(&p, state)| state.booted.keys().filter(|u| !is_active(st, p, u)).count())
        .sum()
}

pub(super) fn waiting(
    st: &State,
    leases: &[store::Lease],
    bases: &[Base],
) -> Vec<(DevicePlatform, Waiting)> {
    let devices = (leases.iter())
        .filter(|l| !st.live.contains_key(&l.device))
        .map(|l| (l.asked_ms, l.platform, Waiting::Device(l.device.clone())));
    let bases = (bases.iter())
        .filter(|b| !st.bases.contains_key(&b.id))
        .filter_map(|b| Some((b.asked_ms?, b.platform, Waiting::Base(b.id.clone()))));
    let mut all: Vec<_> = devices.chain(bases).collect();
    all.sort_by_key(|(asked, ..)| *asked);
    all.into_iter().map(|(_, p, w)| (p, w)).collect()
}

fn next(st: &State, leases: &[store::Lease], bases: &[Base]) -> Option<Waiting> {
    waiting(st, leases, bases)
        .into_iter()
        .find(|(p, _)| Core::platform_wait(st, *p).is_none())
        .map(|(_, w)| w)
}
