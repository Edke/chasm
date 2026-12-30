//! Simulators that don't exist, for tests and demos. They follow the rules
//! of the real ones that matter to chasmd: a booted simulator can't be
//! cloned, a clone's apps keep to the disk of what it was cloned from until
//! it is detached, and what a caller didn't wait for happens all the same.
//!
//! With a file to keep them in they outlive the process, as the real ones
//! do.

use chasm_device_protocol::run::BackendIntent;
use chasm_protocol::DevicePlatform;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use chasm_device_protocol::AppOutput;
use chasm_run::sample::Pressure;
use serde::{Deserialize, Serialize};

use super::memory::Room;
use super::sim::{Containment, DeviceDriver, DriverError, Kind, Power, Runtime, Sim, Watch};
use super::slim::Profile;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct FakeSim {
    pub name: String,
    pub udid: String,
    /// The number of its boot, while it is booted.
    pub boot: Option<u64>,
    /// Installed apps, with the simulator whose disk each keeps its data on.
    pub apps: BTreeMap<String, String>,
    /// The profile it boots with.
    #[serde(default)]
    pub services: String,
    /// The one it is a copy of, until all of it is copied.
    #[serde(default)]
    pub copied_from: Option<String>,
}

type Then = Arc<dyn Fn(&Fake) -> Result<(), DriverError> + Send + Sync>;

/// What happens to the next call of an operation.
#[derive(Clone)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Fault {
    /// It fails with nothing done.
    Fail(DriverError),
    /// It does its work, then this decides what the caller is told.
    After(Then),
    /// It never ends, until it is told to stop or runs out of time.
    Hang,
}

#[derive(Default, Serialize, Deserialize)]
struct World {
    sims: Vec<FakeSim>,
    made: u64,
    boots: u64,
    /// Booted simulators outside the set.
    elsewhere: Vec<String>,
    #[serde(skip)]
    faults: HashMap<&'static str, Vec<Fault>>,
    /// The operations that fail each time, and how.
    #[serde(skip)]
    failing: HashMap<&'static str, DriverError>,
    #[serde(skip)]
    calls: Vec<String>,
    #[serde(skip)]
    crashed: Option<SystemTime>,
    #[serde(skip)]
    pressure: Option<Pressure>,
    #[serde(skip)]
    room: Option<Room>,
    /// What each booted simulator takes.
    #[serde(skip)]
    each: u64,
    #[serde(skip)]
    free: Option<u64>,
    /// Clones keep to their base's disk whatever is done.
    #[serde(skip)]
    leaky: bool,
    /// The most that were booted at once in the set.
    #[serde(skip)]
    most: usize,
    /// The copy being made goes on after its call has returned, until it is
    /// told to end.
    #[serde(skip)]
    lingers: bool,
    /// What was done to a simulator being copied.
    #[serde(skip)]
    broken: Vec<String>,
}

pub(crate) struct Fake {
    platform: DevicePlatform,
    set: PathBuf,
    /// How long a boot takes.
    boot_time: Duration,
    keep: Option<PathBuf>,
    world: Mutex<World>,
}

impl Fake {
    #[cfg(test)]
    pub fn new() -> Arc<Self> {
        Self::for_platform(DevicePlatform::Ios)
    }
    #[cfg(test)]
    pub fn for_platform(platform: DevicePlatform) -> Arc<Self> {
        Arc::new(Self {
            platform,
            set: match platform {
                DevicePlatform::Ios => "/fake/device-set",
                DevicePlatform::Android => "/fake/avds",
            }
            .into(),
            boot_time: Duration::ZERO,
            keep: None,
            world: Mutex::default(),
        })
    }

    /// Those kept in a file in `dir`, which take a moment to boot.
    pub fn kept_in(dir: &Path) -> Self {
        let keep = dir.join("fake-devices.json");
        let world = (fs::read(&keep).ok()).and_then(|t| serde_json::from_slice(&t).ok());
        Self {
            platform: DevicePlatform::Ios,
            set: dir.join("device-set"),
            boot_time: crate::test_time::or_env(
                "CHASM_TEST_DEVICE_BOOT_MS",
                Duration::from_secs(2),
            ),
            keep: Some(keep),
            world: Mutex::new(world.unwrap_or_default()),
        }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self) {
        if let Some(keep) = &self.keep
            && let Ok(text) = serde_json::to_vec(&*self.world())
        {
            let _ = fs::write(keep, text);
        }
    }

    /// Notes the call and what is to go wrong with it. `Ok` holds what
    /// decides the answer once the work is done.
    fn call(&self, op: &'static str, of: &str) -> Result<Option<Then>, DriverError> {
        let fault = {
            let mut w = self.world();
            w.calls.push(format!("{op} {of}"));
            let faults = w.faults.entry(op).or_default();
            let next = (!faults.is_empty()).then(|| faults.remove(0));
            next.or_else(|| w.failing.get(op).cloned().map(Fault::Fail))
        };
        match fault {
            None => Ok(None),
            Some(Fault::Fail(e)) => Err(e),
            Some(Fault::After(then)) => Ok(Some(then)),
            Some(Fault::Hang) => Err(DriverError::TimedOut(op)),
        }
    }

    fn told(&self, then: Option<Then>) -> Result<(), DriverError> {
        self.save();
        then.map_or(Ok(()), |then| then(self))
    }

    fn with<T>(&self, udid: &str, f: impl FnOnce(&mut FakeSim) -> T) -> Result<T, DriverError> {
        let mut w = self.world();
        let sim = w.sims.iter_mut().find(|s| s.udid == udid);
        sim.map(f).ok_or(DriverError::Gone)
    }

    /// Notes `op` on a simulator that has to be left alone, as it or a copy
    /// of it is being made.
    fn touches(&self, op: &str, udid: &str) {
        let mut w = self.world();
        let is = |s: &FakeSim| {
            let from = s.copied_from.as_deref();
            from == Some(udid) || (from.is_some() && s.udid == udid)
        };
        if w.sims.iter().any(is) {
            w.broken.push(format!("{op} {udid}"));
        }
    }

    fn add(&self, mut sim: FakeSim) -> String {
        let mut w = self.world();
        w.made += 1;
        sim.udid = format!("FAKE-{}", w.made);
        w.sims.push(sim);
        w.sims.last().expect("just added").udid.clone()
    }
}

#[cfg(test)]
impl Fake {
    pub fn fault(&self, op: &'static str, fault: Fault) {
        self.world().faults.entry(op).or_default().push(fault);
    }

    /// `op` fails with nothing done until it [`works`](Self::works) again.
    pub fn fails(&self, op: &'static str, why: DriverError) {
        self.world().failing.insert(op, why);
    }

    pub fn works(&self, op: &'static str) {
        self.world().failing.remove(op);
    }

    pub fn after(
        &self,
        op: &'static str,
        then: impl Fn(&Fake) -> Result<(), DriverError> + Send + Sync + 'static,
    ) {
        self.fault(op, Fault::After(Arc::new(then)));
    }

    pub fn sims(&self) -> Vec<FakeSim> {
        self.world().sims.clone()
    }

    pub fn broken(&self) -> Vec<String> {
        self.world().broken.clone()
    }

    /// The copy that is being made goes on after its call has returned, until
    /// [`Self::end_copies`].
    pub fn linger(&self) {
        self.world().lingers = true;
    }

    pub fn end_copies(&self) {
        let mut w = self.world();
        w.sims.iter_mut().for_each(|s| s.copied_from = None);
    }

    pub fn calls(&self) -> Vec<String> {
        self.world().calls.clone()
    }

    pub fn most_booted(&self) -> usize {
        self.world().most
    }

    /// Someone else makes a simulator in Chasm's set.
    pub fn stranger(&self, name: &str) -> String {
        self.add(FakeSim {
            name: name.into(),
            ..FakeSim::default()
        })
    }

    pub fn boot_elsewhere(&self, udids: &[&str]) {
        self.world().elsewhere = udids.iter().map(|u| u.to_string()).collect();
    }

    pub fn delete_outside(&self, udid: &str) {
        self.world().sims.retain(|s| s.udid != udid);
    }

    pub fn shut_down_outside(&self, udid: &str) {
        self.with(udid, |s| s.boot = None).unwrap();
    }

    /// Shut down and booted again behind chasmd's back.
    pub fn reboot_outside(&self, udid: &str) {
        let boot = {
            let mut w = self.world();
            w.boots += 1;
            w.boots
        };
        self.with(udid, |s| s.boot = Some(boot)).unwrap();
    }

    /// Every simulator on the machine stops, with a report or without.
    pub fn crash(&self, reported: bool) {
        let mut w = self.world();
        w.elsewhere.clear();
        w.sims.iter_mut().for_each(|s| s.boot = None);
        if reported {
            w.crashed = Some(SystemTime::now());
        }
    }

    pub fn set_pressure(&self, pressure: Pressure) {
        self.world().pressure = Some(pressure);
    }

    /// The machine has `total` bytes of memory, of which `used` are taken
    /// without the set's simulators, and each of those takes `each`.
    pub fn set_memory(&self, total: u64, used: u64, each: u64) {
        let mut w = self.world();
        w.room = Some(Room { total, used });
        w.each = each;
    }

    pub fn set_free(&self, bytes: u64) {
        self.world().free = Some(bytes);
    }

    pub fn set_leaky(&self) {
        self.world().leaky = true;
    }
}

impl DeviceDriver for Fake {
    fn platform(&self) -> DevicePlatform {
        self.platform
    }
    fn backend(&self, udid: &str) -> Result<BackendIntent, DriverError> {
        if self.platform == DevicePlatform::Android {
            return Ok(BackendIntent::AndroidEmulator {
                avd_name: udid.into(),
                avd_dir: self.set.join(udid),
                avd_home: self.set.clone(),
                sdk_root: self.set.clone(),
                adb_serial: udid.into(),
                adb_port: None,
                adb_server_pid: None,
                adb_server_start_us: None,
                grpc_port: 0,
                pid: 0,
                start_us: 0,
                launch_home: self.set.clone(),
            });
        }
        Ok(BackendIntent::IosSimulator {
            udid: udid.to_owned(),
            device_set: Some(self.set.clone()),
        })
    }
    fn validate_app(&self, path: &Path) -> Result<(), chasm_protocol::DeviceProblem> {
        let ext = match self.platform {
            DevicePlatform::Ios => "app",
            DevicePlatform::Android => "apk",
        };
        if path.is_absolute() && path.extension().is_some_and(|e| e == ext) {
            Ok(())
        } else {
            Err(super::core::problem("invalid app path", ""))
        }
    }
    fn set(&self) -> &Path {
        &self.set
    }

    fn runtimes(&self) -> Result<Vec<Runtime>, DriverError> {
        self.call("runtimes", "")?;
        let kind = |name: &str| Kind {
            name: name.into(),
            id: format!("id.{}", name.replace(' ', "-")),
        };
        let runtime = |system, models: &[&str]| Runtime {
            system: kind(system),
            models: models.iter().copied().map(kind).collect(),
        };
        if self.platform == DevicePlatform::Android {
            return Ok(vec![runtime("Android 36", &["Pixel 6"])]);
        }
        Ok(vec![
            runtime("iOS 26.5", &["iPhone 17", "iPhone 16", "iPad Air"]),
            runtime("iOS 27.3", &["iPhone 18 Pro", "iPhone 18", "iPhone 17"]),
        ])
    }

    fn list(&self) -> Result<Vec<Sim>, DriverError> {
        let then = self.call("list", "")?;
        let sims = (self.world().sims.iter())
            .filter(|s| s.copied_from.is_none())
            .map(|s| Sim {
                udid: s.udid.clone(),
                name: s.name.clone(),
                power: match s.boot {
                    Some(_) => Power::On,
                    None => Power::Off,
                },
            })
            .collect();
        then.map_or(Ok(()), |then| then(self))?;
        Ok(sims)
    }

    fn booted(&self) -> Result<HashMap<String, u64>, DriverError> {
        self.call("booted", "")?;
        let w = self.world();
        let own = w
            .sims
            .iter()
            .filter_map(|s| Some((s.udid.clone(), s.boot?)));
        let others = w.elsewhere.iter().map(|u| (u.clone(), 1));
        Ok(own.chain(others).collect())
    }

    fn service_crashed_since(&self, time: SystemTime) -> bool {
        self.world().crashed.is_some_and(|at| at >= time)
    }

    fn create(&self, name: &str, _model: &str, _system: &str) -> Result<String, DriverError> {
        let then = self.call("create", name)?;
        let udid = self.add(FakeSim {
            name: name.into(),
            ..FakeSim::default()
        });
        self.told(then).map(|()| udid)
    }

    fn clone_of(&self, udid: &str, name: &str) -> Result<String, DriverError> {
        let then = self.call("clone", udid)?;
        let base = self.with(udid, |s| s.clone())?;
        if base.boot.is_some() {
            return Err(DriverError::Failed("it is booted".into()));
        }
        let clone = self.add(FakeSim {
            name: name.into(),
            boot: None,
            copied_from: Some(udid.to_owned()),
            ..base.clone()
        });
        let told = self.told(then);
        if !std::mem::take(&mut self.world().lingers) {
            self.with(&clone, |s| s.copied_from = None)?;
        }
        told.map(|()| clone)
    }

    fn is_copying(&self) -> bool {
        let w = self.world();
        w.sims.iter().any(|s| s.copied_from.is_some())
    }

    fn boot(&self, udid: &str, limit: Duration, watch: &dyn Watch) -> Result<(), DriverError> {
        let begun = Instant::now();
        let hang = {
            let mut w = self.world();
            let faults = w.faults.entry("boot").or_default();
            let hang = matches!(faults.first(), Some(Fault::Hang));
            if hang {
                faults.remove(0);
            }
            hang
        };
        let then = self.call("boot", udid)?;
        self.touches("boot", udid);
        watch.says("Waiting on System App");
        while hang || begun.elapsed() < self.boot_time {
            if watch.stopped() {
                return Err(DriverError::Stopped);
            }
            if begun.elapsed() >= limit {
                return Err(DriverError::TimedOut("boot"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let boot = {
            let mut w = self.world();
            w.boots += 1;
            w.boots
        };
        self.with(udid, |s| s.boot.get_or_insert(boot).to_owned())?;
        let mut w = self.world();
        let on = w.sims.iter().filter(|s| s.boot.is_some()).count();
        w.most = w.most.max(on);
        drop(w);
        self.told(then)
    }

    fn shutdown(&self, udid: &str) -> Result<(), DriverError> {
        let then = self.call("shutdown", udid)?;
        self.with(udid, |s| s.boot = None)?;
        self.told(then)
    }

    fn delete(&self, udid: &str) -> Result<(), DriverError> {
        let then = self.call("delete", udid)?;
        self.touches("delete", udid);
        if self.with(udid, |s| s.boot)?.is_some() {
            return Err(DriverError::Failed("it is booted".into()));
        }
        self.world().sims.retain(|s| s.udid != udid);
        self.told(then)
    }

    fn detach(&self, udid: &str, _from: &str) -> Result<(), DriverError> {
        let then = self.call("detach", udid)?;
        if !self.world().leaky {
            self.with(udid, |s| {
                s.apps.values_mut().for_each(|home| *home = udid.to_owned());
            })?;
        }
        self.told(then)
    }

    fn configure(&self, udid: &str) -> Result<(), DriverError> {
        let then = self.call("configure", udid)?;
        self.told(then)
    }

    fn containment(&self, udid: &str) -> Result<Containment, DriverError> {
        self.call("containment", udid)?;
        self.with(udid, |s| Containment {
            outside: (s.apps.iter())
                .filter(|(_, home)| *home != udid)
                .map(|(app, home)| (app.clone(), home.clone()))
                .collect(),
            strays: Vec::new(),
            unlisted: 0,
        })
    }

    fn set_services(&self, udid: &str, profile: &Profile) -> Result<(), DriverError> {
        let then = self.call("services", udid)?;
        let done = self.with(udid, |s| {
            s.services = profile.to_string();
            s.boot.is_none()
        })?;
        if !done {
            return Err(DriverError::Failed("it is booted".into()));
        }
        self.told(then)
    }

    fn memory(&self, _udid: &str) -> Result<u64, DriverError> {
        Ok(self.world().each)
    }

    fn install(&self, udid: &str, app: &Path) -> Result<String, DriverError> {
        let then = self.call("install", udid)?;
        let bundle = app.file_stem().unwrap_or_default().to_string_lossy();
        let bundle = format!("test.{bundle}");
        self.with(udid, |s| s.apps.insert(bundle.clone(), udid.to_owned()))?;
        self.told(then).map(|()| bundle)
    }

    fn launch(
        &self,
        udid: &str,
        bundle: &str,
        _args: &[String],
        _env: &BTreeMap<String, String>,
        _output: Option<&AppOutput>,
    ) -> Result<u32, DriverError> {
        let then = self.call("launch", udid)?;
        if !self.with(udid, |s| s.apps.contains_key(bundle))? {
            return Err(DriverError::Failed(format!("no app {bundle} is installed")));
        }
        self.told(then).map(|()| 4242)
    }

    fn apps(&self, udid: &str) -> Vec<String> {
        let apps = self.with(udid, |s| s.apps.keys().cloned().collect());
        apps.unwrap_or_default()
    }

    fn app(&self, udid: &str, bundle: &str) -> Option<PathBuf> {
        let has = self.with(udid, |s| s.apps.contains_key(bundle)).ok()?;
        let name = bundle.strip_prefix("test.")?;
        has.then(|| PathBuf::from(format!("/build/{name}.app")))
    }

    fn pid(&self, udid: &str, bundle: &str) -> Option<u32> {
        // Its apps never end.
        self.app(udid, bundle).map(|_| 1)
    }

    fn name(&self, _udid: &str) -> Option<String> {
        None
    }

    fn open_url(&self, udid: &str, _url: &str) -> Result<(), DriverError> {
        let then = self.call("openurl", udid)?;
        self.told(then)
    }

    fn reset_app(&self, udid: &str, bundle: &str) -> Result<(), DriverError> {
        let then = self.call("reset", udid)?;
        let had = self.with(udid, |s| s.apps.contains_key(bundle))?;
        if !had {
            return Err(DriverError::Failed(format!("no app {bundle} is installed")));
        }
        self.told(then)
    }

    fn put_back(&self, _udid: &str) {}
}
impl super::sim::Host for Fake {
    fn free_bytes(&self) -> Option<u64> {
        Some(self.world().free.unwrap_or(1 << 40))
    }

    fn pressure(&self) -> Option<Pressure> {
        Some(self.world().pressure.unwrap_or(Pressure::Normal))
    }

    fn room(&self) -> Option<Room> {
        let w = self.world();
        let on = w.sims.iter().filter(|s| s.boot.is_some()).count() as u64;
        let mut room = w.room?;
        room.used += on * w.each;
        Some(room)
    }

    fn host(&self) -> String {
        "26.7.3".into()
    }
}
