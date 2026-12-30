//! Starting and stopping devices, and making the bases they are cloned from.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chasm_device_protocol::run::About;
use chasm_protocol::{DeviceProblem, DeviceStep};
use rusqlite::Connection;

use super::copies::{Copy, Copying};
use super::core::{BaseWork, Core, Live, Stage, State, internal, lock, problem, sim_name};
use super::runs::Run;
use super::sim::{DeviceDriver, DriverError, Watch};
use super::slim::Profile;
use super::store::{self, Base, Device, Of};
use crate::now_ms;
use chasm_protocol::DevicePlatform;

/// Free space below which no simulator is made. A clone shares its base's
/// blocks, but one in use writes gigabytes of its own.
const SPACE: u64 = 5 << 30;

/// Why a start didn't lead to a device that can be used.
pub(super) enum Failed {
    /// It was called off.
    Stopped,
    /// This chasmd stops: everything stays as it is for the next one.
    Leaving,
    Sim(DriverError),
    Problem(DeviceProblem),
}

impl From<DriverError> for Failed {
    fn from(e: DriverError) -> Self {
        match e {
            DriverError::Stopped => Failed::Stopped,
            e => Failed::Sim(e),
        }
    }
}

impl From<rusqlite::Error> for Failed {
    fn from(e: rusqlite::Error) -> Self {
        Failed::Problem(internal(e))
    }
}

impl Failed {
    pub(super) fn problem(&self) -> Option<DeviceProblem> {
        match self {
            Failed::Stopped | Failed::Leaving => None,
            Failed::Sim(e) => Some(e.problem()),
            Failed::Problem(p) => Some(p.clone()),
        }
    }
}

/// Waits until a device shows something to use, which it does a while after it
/// counts as booted, and no longer than `limit`. `look` says whether it does,
/// or `None` if that can't be known.
pub(super) fn wait_shown(
    limit: Duration,
    look: impl Fn(Instant) -> Option<bool>,
    check: impl Fn() -> Result<(), Failed>,
) -> Result<(), Failed> {
    const AGAIN: Duration = Duration::from_millis(100);
    let until = Instant::now() + limit;
    while Instant::now() < until {
        check()?;
        if look(until) != Some(false) {
            break;
        }
        thread::sleep(AGAIN);
    }
    check()
}

/// A start or preparation in progress, as the operations it waits for see
/// it.
struct Progress<'a> {
    core: &'a Core,
    driver: &'a dyn DeviceDriver,
    cancel: &'a AtomicBool,
    /// The device whose row tells of it.
    device: Option<&'a str>,
}

impl Watch for Progress<'_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::SeqCst) || self.core.leaving()
    }

    fn says(&self, what: &str) {
        let Some(device) = self.device else { return };
        if what.is_empty() {
            return;
        }
        self.core.with_live(device, |l| {
            if let Stage::Starting { detail, .. } = &mut l.stage {
                *detail = Some(what.to_owned());
            }
        });
    }
}

impl Progress<'_> {
    pub(super) fn check(&self) -> Result<(), Failed> {
        if self.core.leaving() {
            Err(Failed::Leaving)
        } else if self.cancel.load(Ordering::SeqCst) {
            Err(Failed::Stopped)
        } else {
            Ok(())
        }
    }

    /// The result of an operation. One that ended as this chasmd stops
    /// goes unrecorded, as if chasmd had died: the next finds it.
    fn did<T>(&self, result: Result<T, DriverError>) -> Result<T, Failed> {
        if self.core.leaving() {
            return Err(Failed::Leaving);
        }
        Ok(result?)
    }

    pub(super) fn step(&self, step: DeviceStep) -> Result<(), Failed> {
        self.check()?;
        if let Some(device) = self.device {
            self.core.with_live(device, |l| {
                l.stage = Stage::Starting {
                    step,
                    since_ms: now_ms(),
                    detail: None,
                };
            });
        }
        Ok(())
    }
}

impl Core {
    // Starting

    pub(super) fn spawn_start(self: &Arc<Self>, id: &str, live: &Live) {
        let (core, id, cancel) = (self.clone(), id.to_owned(), live.cancel.clone());
        let started = SystemTime::now();
        let platform = live.platform;
        thread::spawn(move || core.start(platform, &id, &cancel, started));
    }

    /// Brings a device from wherever it is to being ready, or gives up and
    /// shuts it down.
    pub(super) fn start(
        self: &Arc<Self>,
        platform: DevicePlatform,
        id: &str,
        cancel: &AtomicBool,
        started: SystemTime,
    ) {
        let progress = Progress {
            core: self,
            driver: self.drivers.get(platform).expect("scheduled driver"),
            cancel,
            device: Some(id),
        };
        let failed = match self.bring_up(id, &progress) {
            Ok(()) => return self.poke(),
            Err(failed) => failed,
        };
        // The operation may have been cut off by chasmd's own end.
        if matches!(failed, Failed::Leaving) || self.leaving() {
            return;
        }
        let ours = cancel.load(Ordering::SeqCst);
        let sick = matches!(
            failed,
            Failed::Sim(DriverError::Failed(_) | DriverError::TimedOut(_))
        );
        let by_outage = !ours && sick && self.outage_since(progress.driver, started);
        if !by_outage && !ours {
            let db = self.db();
            let _ = store::release(&db, id);
            // What is wrong may be on the simulator there is.
            let made = store::device(&db, id).ok().flatten();
            let made = made.is_some_and(|d| d.sim.udid.is_some());
            let mut why = failed.problem();
            if let Some(why) = why.as_mut().filter(|_| sick && made) {
                why.start_over = true;
            }
            let _ = store::set_problem(&db, Of::Device(id), why.as_ref());
        }
        self.with_live(id, |l| l.stage = Stage::Stopping);
        self.stop(id);
    }

    /// Whether every simulator stopped after `started`. Waits a while for
    /// the system to say so.
    fn outage_since(&self, driver: &dyn DeviceDriver, started: SystemTime) -> bool {
        let end = Instant::now() + self.t.settle;
        loop {
            if driver.service_crashed_since(started) {
                self.declare_outage(&mut self.state(), driver.platform());
                return true;
            }
            let since = started.elapsed().unwrap_or_default();
            if (self.state().platforms[&driver.platform()].outage.as_ref())
                .is_some_and(|o| o.at.elapsed() < since && !o.over)
            {
                return true;
            }
            if Instant::now() >= end || self.leaving() {
                return false;
            }
            thread::sleep(self.t.tick.min(Duration::from_millis(200)));
        }
    }

    fn bring_up(self: &Arc<Self>, id: &str, progress: &Progress<'_>) -> Result<(), Failed> {
        progress.check()?;
        let gone = || Failed::Stopped;
        let mut device = store::device(&self.db(), id)?.ok_or_else(gone)?;
        let mut note = None;
        if let Some(udid) = device.sim.udid.clone() {
            let sims = progress.did(progress.driver.list())?;
            if !sims.iter().any(|s| s.udid == udid) {
                store::drop_sim(&mut self.db(), Of::Device(id), now_ms())?;
                device = store::device(&self.db(), id)?.ok_or_else(gone)?;
                note = Some(problem(
                    "this is a new, empty simulator",
                    "The old one was deleted outside Chasm. Install your app again",
                ));
            }
        }
        let udid = match device.sim.udid.clone() {
            Some(udid) => udid,
            None => self.clone_for(&device, progress)?,
        };
        // One that runs was booted by an earlier chasmd, or behind this
        // one's back, and keeps what it was last given.
        let runs = progress.did(progress.driver.booted())?.contains_key(&udid);
        let profile = if device.platform == DevicePlatform::Android {
            Profile::Stock
        } else if runs {
            Profile::named(device.profile.as_deref().unwrap_or("stock"))
        } else {
            let leases = store::leases(&self.db())?;
            let lease = leases.iter().find(|l| l.device == id);
            let asked = lease
                .map(|l| l.profile.as_str())
                .or(device.profile.as_deref());
            let profile = Profile::named(asked.unwrap_or("stock")).on(&device.system);
            progress.did(progress.driver.set_services(&udid, &profile))?;
            store::set_profile(&self.db(), id, &profile.to_string())?;
            profile
        };
        self.with_live(id, |l| {
            l.udid = Some(udid.clone());
            l.profile = Some(profile.clone());
        });

        // Android's shim needs the running emulator's process identity.
        // iOS can follow the screen from the first picture of boot.
        let boot_device = || -> Result<(), Failed> {
            progress.step(DeviceStep::Boot {})?;
            store::booted(&self.db(), Of::Device(id), Some(&self.boot))?;
            progress.did(progress.driver.boot(&udid, self.t.boot, progress))
        };
        if device.platform == DevicePlatform::Android {
            boot_device()?;
        }
        let old = self.state().live.get(id).and_then(|l| l.run.clone());
        let run = match old {
            Some(run) if device.platform == DevicePlatform::Ios => run,
            previous => {
                if let Some(run) = previous {
                    run.end_or_drop();
                }
                self.follow_run(&device, &udid, &profile, !runs)?
            }
        };
        if !runs {
            run.lock(true);
        }
        self.with_live(id, |l| l.run = Some(run.clone()));
        if device.platform == DevicePlatform::Ios {
            boot_device()?;
        }
        let boot = progress.did(progress.driver.booted())?.get(&udid).copied();

        progress.step(DeviceStep::Check {})?;
        self.check(&udid, progress).map_err(|failed| {
            if let Failed::Problem(_) = failed {
                // Neither the clone nor what it was made from can be
                // trusted with an app's data.
                let mut db = self.db();
                let _ = store::drop_sim(&mut db, Of::Device(id), now_ms());
                let _ = store::prepared(&db, &device.base, None);
            }
            failed
        })?;

        progress.driver.put_back(&udid);

        progress.step(DeviceStep::Connect {})?;
        if !runs {
            let look = |until| run.shows_interface(until);
            wait_shown(self.t.shows, look, || progress.check())?;
        }
        {
            let db = self.db();
            store::used(&db, Of::Device(id), now_ms())?;
            store::set_problem(&db, Of::Device(id), note.as_ref())?;
        }
        // Agents are let in by the stage, which comes after.
        run.lock(false);
        self.with_live(id, |l| {
            l.boot = boot;
            l.ready = Instant::now();
            l.measured = Instant::now();
            l.used_ms = now_ms();
            l.stage = Stage::Ready;
        });
        Ok(())
    }

    /// Takes up the run of the device whose simulator is `udid`, or starts
    /// one. `fresh`: it is off.
    fn follow_run(
        self: &Arc<Self>,
        device: &Device,
        udid: &str,
        profile: &Profile,
        fresh: bool,
    ) -> Result<Arc<Run>, Failed> {
        let core = Arc::downgrade(self);
        let run = Run::follow(
            &self.shims,
            &device.id,
            self.shims
                .backend(udid, self.drivers.get(device.platform)?)?,
            &profile.to_string(),
            fresh,
            About {
                worktree: Some(device.worktree.path.clone()),
                model: device.model.clone(),
                system: device.system.clone(),
                since_ms: 0,
            },
            move || {
                if let Some(core) = core.upgrade() {
                    core.changed();
                    core.settle_asks();
                }
            },
        );
        run.map_err(|e| {
            Failed::Problem(problem(
                format!("cannot record the device's use: {e}"),
                "Check that the disk isn't full",
            ))
        })
    }

    /// Refuses a device whose apps keep anything outside it, or that has to
    /// do with the files of another.
    fn check(&self, udid: &str, progress: &Progress<'_>) -> Result<(), Failed> {
        let end = Instant::now() + self.t.listing;
        loop {
            progress.check()?;
            let found = progress.did(progress.driver.containment(udid))?;
            if let Some((app, place)) = found.outside.first() {
                return Err(shared(format!("{app} would keep its data in {place}")));
            }
            if let Some(place) = found.strays.first() {
                return Err(shared(format!("It uses {}", place.display())));
            }
            if found.unlisted == 0 {
                return Ok(());
            }
            if Instant::now() >= end {
                return Err(Failed::Sim(DriverError::TimedOut("list its apps")));
            }
            thread::sleep(self.t.tick.min(Duration::from_millis(500)));
        }
    }

    /// Makes the device's simulator from its base.
    fn clone_for(&self, device: &Device, progress: &Progress<'_>) -> Result<String, Failed> {
        let base = store::base(&self.db(), &device.base)?
            .filter(|b| b.platform == device.platform)
            .ok_or_else(base_gone)?;
        // Nothing is said of a base that is ready.
        progress.step(match base.prepared_ms {
            Some(_) => DeviceStep::Clone {},
            None => DeviceStep::Base {},
        })?;
        let lock_of_base = self.base_lock(&base.id);
        let _held = loop {
            progress.check()?;
            match lock_of_base.try_lock() {
                Ok(held) => break held,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        };
        let name = sim_name();
        let (from, mut copying) = loop {
            let from = self.ready_base(&base.id, progress)?;
            self.state().platform(device.platform).copies.add(Copy {
                name: name.clone(),
                source: from.clone(),
                left: None,
            });
            let mut copying = Copying::new(self, device.platform, &name);
            // Given up before that was noted, it may be about to be deleted.
            let now = store::base(&self.db(), &base.id)?;
            if now.and_then(|b| b.sim.udid).as_ref() == Some(&from) {
                copying.begins(&from)?;
                break (from, copying);
            }
        };
        self.has_space()?;

        progress.step(DeviceStep::Clone {})?;
        progress.did(progress.driver.shutdown(&from))?;
        store::making(&self.db(), Of::Device(&device.id), &name)?;
        // Recorded once detached: one cut off before that must never boot.
        let made = copying.ended(progress.driver.clone_of(&from, &name));
        let made = made.and_then(|udid| progress.driver.detach(&udid, &from).map(|()| udid));
        let made = progress.did(made);
        let udid = match made {
            Ok(udid) => udid,
            Err(Failed::Leaving) => return Err(Failed::Leaving),
            Err(e) => {
                // It may exist all the same.
                store::drop_sim(&mut self.db(), Of::Device(&device.id), now_ms())?;
                return Err(e);
            }
        };
        if !store::was_made(&self.db(), Of::Device(&device.id), &name, &udid)? {
            return Err(Failed::Stopped);
        }
        store::used(&self.db(), Of::Base(&base.id), now_ms())?;
        Ok(udid)
    }

    pub(super) fn has_space(&self) -> Result<(), Failed> {
        match self.drivers.host.free_bytes() {
            Some(free) if free < SPACE => Err(Failed::Sim(DriverError::DiskFull)),
            _ => Ok(()),
        }
    }

    // Bases

    fn base_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = lock(&self.base_locks);
        locks.entry(id.to_owned()).or_default().clone()
    }

    /// The simulator of a base that is prepared, now if it wasn't. The
    /// base's lock is held.
    fn ready_base(&self, id: &str, progress: &Progress<'_>) -> Result<String, Failed> {
        let base = store::base(&self.db(), id)?.ok_or_else(base_gone)?;
        if let (Some(udid), Some(_)) = (&base.sim.udid, base.prepared_ms) {
            let sims = progress.did(progress.driver.list())?;
            if sims.iter().any(|s| s.udid == *udid) {
                return Ok(udid.clone());
            }
        }
        progress.step(DeviceStep::Base {})?;
        let mut work = BaseWork::new(base.platform, false);
        // Called off only together with the device it is for.
        work.cancel = Arc::default();
        self.state().bases.insert(id.to_owned(), work);
        let made = self.prepare_base(&base, progress);
        self.state().bases.remove(id);
        self.changed();
        made
    }

    /// Prepares a base that was asked for by itself.
    pub(super) fn prepare_asked(&self, platform: DevicePlatform, id: &str, cancel: &AtomicBool) {
        let progress = Progress {
            core: self,
            driver: self.drivers.get(platform).expect("scheduled driver"),
            cancel,
            device: None,
        };
        let base_lock = self.base_lock(id);
        let _held = lock(&base_lock);
        let base = store::base(&self.db(), id);
        let result = match base {
            Ok(Some(base)) if base.asked_ms.is_some() => self.prepare_base(&base, &progress),
            _ => Err(Failed::Stopped),
        };
        if !matches!(result, Err(Failed::Leaving)) {
            let _ = store::ask_base(&self.db(), id, None);
        }
        self.state().bases.remove(id);
        self.changed();
        self.poke();
    }

    /// Makes a base's simulator anew: boots it once, sets it up, installs
    /// its apps and shuts it down.
    fn prepare_base(&self, base: &Base, progress: &Progress<'_>) -> Result<String, Failed> {
        let of = Of::Base(&base.id);
        match self.make_base(base, progress) {
            Ok(udid) => {
                let db = self.db();
                store::booted(&db, of, None)?;
                store::prepared(&db, &base.id, Some(now_ms()))?;
                store::ask_base(&db, &base.id, None)?;
                store::set_problem(&db, of, None)?;
                Ok(udid)
            }
            Err(Failed::Leaving) => Err(Failed::Leaving),
            Err(failed) => {
                let mut db = self.db();
                store::drop_sim(&mut db, of, now_ms())?;
                store::set_problem(&db, of, failed.problem().as_ref())?;
                Err(failed)
            }
        }
    }

    fn make_base(&self, base: &Base, progress: &Progress<'_>) -> Result<String, Failed> {
        let of = Of::Base(&base.id);
        progress.check()?;
        self.has_space()?;
        store::drop_sim(&mut self.db(), of, now_ms())?;
        let name = sim_name();
        store::making(&self.db(), of, &name)?;
        let made = progress
            .driver
            .create(&name, &base.model_id, &base.system_id);
        let udid = progress.did(made)?;
        if !store::was_made(&self.db(), of, &name, &udid)? {
            return Err(Failed::Stopped);
        }
        if let Some(work) = self.state().bases.get_mut(&base.id) {
            work.udid = Some(udid.clone());
        }
        store::booted(&self.db(), of, Some(&self.boot))?;
        progress.did(progress.driver.boot(&udid, self.t.first_boot, progress))?;
        progress.did(progress.driver.configure(&udid))?;
        for app in &base.apps {
            progress.check()?;
            progress.did(progress.driver.install(&udid, Path::new(app)))?;
        }
        progress.did(progress.driver.shutdown(&udid))?;
        // A base with widgets does as well.
        if let Err(e) = progress.driver.remove_widgets(&udid) {
            eprintln!("chasmd: cannot take the widgets off {udid}: {e:?}");
        }
        Ok(udid)
    }

    // Stopping

    pub(super) fn spawn_stop(self: &Arc<Self>, st: &mut State, id: &str) {
        let Some(live) = st.live.get_mut(id) else {
            return;
        };
        if matches!(live.stage, Stage::Stopping) {
            return;
        }
        live.stage = Stage::Stopping;
        let (core, id) = (self.clone(), id.to_owned());
        thread::spawn(move || core.stop(&id));
    }

    /// Ends the device's run and shuts it down.
    fn stop(self: &Arc<Self>, id: &str) {
        let (run, udid, platform) = match self.state().live.get(id) {
            Some(l) => (l.run.clone(), l.udid.clone(), l.platform),
            None => return,
        };
        // First, so that its recordings are finished.
        if let Some(run) = run {
            run.end_or_drop();
        }
        if let Some(udid) = udid {
            let result = self.shut_down_for_good(platform, id, &udid);
            if self.leaving() {
                return;
            }
            let db = self.db();
            match result {
                Ok(()) => {
                    let _ = store::booted(&db, Of::Device(id), None);
                }
                Err(DriverError::Gone) => {
                    let why = problem(
                        "the simulator was deleted outside Chasm",
                        "Open the device for a new one, and install your app again",
                    );
                    let _ = store::set_problem(&db, Of::Device(id), Some(&why));
                    let _ = store::booted(&db, Of::Device(id), None);
                }
                // Whoever wants it now finds it booted.
                Err(_) => {}
            }
        }
        let mut st = self.state();
        if let Some(live) = st.live.remove(id)
            && let Some(udid) = live.udid
        {
            // Not to be counted as someone else's until the next look.
            st.platform(platform).booted.remove(&udid);
        }
        // It may be to be deleted, which had to wait for this.
        st.trash_at = Instant::now();
        drop(st);
        self.changed();
        self.poke();
    }

    /// Tries until the simulator is off, since it keeps its memory until
    /// then and nobody else knows of it. Gives up, with the last error, only
    /// once the device is wanted again.
    fn shut_down_for_good(
        &self,
        platform: DevicePlatform,
        id: &str,
        udid: &str,
    ) -> Result<(), DriverError> {
        let of = Of::Device(id);
        let driver = self.drivers.get(platform)?;
        let told = |db: &Connection| store::device(db, id).ok().flatten()?.problem;
        // What the user was told before, and of this.
        let mut instead: Option<(Option<DeviceProblem>, DeviceProblem)> = None;
        let mut tries = 0;
        let result = loop {
            let result = driver.shutdown(udid);
            let e = match result {
                Err(e) if !matches!(e, DriverError::Gone) && !self.leaving() => e,
                result => break result,
            };
            tries += 1;
            // Most often the next one does it.
            let Some(round) = (tries / 3_usize).checked_sub(1).filter(|_| tries % 3 == 0) else {
                continue;
            };
            // It may have done it and said otherwise.
            if (driver.booted()).is_ok_and(|all| !all.contains_key(udid)) {
                break Ok(());
            }
            {
                let db = self.db();
                let why = e.problem();
                let before = match instead.take() {
                    Some((before, _)) => before,
                    None => told(&db),
                };
                let _ = store::set_problem(&db, of, Some(&why));
                instead = Some((before, why));
            }
            self.changed();
            let end = Instant::now() + self.t.backoff[round.min(self.t.backoff.len() - 1)];
            while Instant::now() < end && !self.leaving() && !self.is_wanted(id) {
                thread::sleep(self.t.tick.min(Duration::from_millis(200)));
            }
            if self.leaving() || self.is_wanted(id) {
                break Err(e);
            }
        };
        if let Some((before, why)) = instead
            && !self.leaving()
        {
            let db = self.db();
            if told(&db).as_ref() == Some(&why) {
                let _ = store::set_problem(&db, of, before.as_ref());
            }
        }
        result
    }

    /// Whether the device is to run, though it is being shut down.
    fn is_wanted(&self, id: &str) -> bool {
        let st = self.state();
        let leases = store::leases(&self.db()).unwrap_or_default();
        st.enabled && leases.iter().any(|l| l.device == id)
    }
}

/// The new device isn't apart from another, as `how` says.
fn shared(how: String) -> Failed {
    Failed::Problem(DeviceProblem {
        detail: how,
        ..problem(
            "the new device shared files with another, so Chasm deleted it",
            "Open the device again. It is made anew, which takes a minute or more",
        )
    })
}

fn base_gone() -> Failed {
    Failed::Problem(DeviceProblem {
        start_over: true,
        ..problem("the base it was made from is gone", "")
    })
}
