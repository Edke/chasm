//! What chasmd needs of the system's simulators, behind a trait so that
//! races and failures can be scripted ([`super::fake`]). The real one is
//! [`super::simctl`].

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chasm_device_protocol::AppOutput;
use chasm_device_protocol::run::BackendIntent;
use chasm_protocol::{DevicePlatform, DeviceProblem};
use std::sync::Arc;

use super::memory::Room;
use super::slim::Profile;

/// A simulator in Chasm's device set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sim {
    pub udid: String,
    pub name: String,
    pub power: Power,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Power {
    Off,
    On,
    /// Being made, booting or shutting down.
    Changing,
}

/// A model of device or a version of the system, by its name and the ID
/// the system knows it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Kind {
    pub name: String,
    pub id: String,
}

/// A system version and the models it runs on, the newest last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Runtime {
    pub system: Kind,
    pub models: Vec<Kind>,
}

/// Why a simulator operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DriverError {
    MissingToolchain {
        platform: DevicePlatform,
        detail: String,
    },
    /// The simulator doesn't exist.
    Gone,
    DiskFull,
    /// It didn't finish in time.
    TimedOut(&'static str),
    /// [`Watch::stopped`] said to stop.
    Stopped,
    Failed(String),
}

impl DriverError {
    pub fn problem(&self) -> DeviceProblem {
        let mut detail = String::new();
        let (message, hint) = match self {
            DriverError::MissingToolchain {
                platform: DevicePlatform::Android,
                detail: e,
            } => {
                detail.clone_from(e);
                (
                    "Chasm needs the Android SDK for Android devices".into(),
                    "Install the Android SDK and emulator",
                )
            }
            DriverError::MissingToolchain {
                platform: DevicePlatform::Ios,
                detail: e,
            } => {
                detail.clone_from(e);
                (
                    "Chasm needs Xcode for its devices".to_owned(),
                    "Install Xcode and open it once, then try again",
                )
            }
            DriverError::Gone => (
                "the simulator was deleted outside Chasm".to_owned(),
                "Open the device again to get a new one",
            ),
            DriverError::DiskFull => (
                "the disk is too full for another simulator".to_owned(),
                "Free some space, then open it again",
            ),
            DriverError::TimedOut(what) => (
                // What is done to it is passive: `be cloned`.
                match what.strip_prefix("be ") {
                    Some(done) => format!("the simulator wasn't {done} in time"),
                    None => format!("the simulator didn't {what} in time"),
                },
                "The Mac may be too busy; try again when it is quieter",
            ),
            DriverError::Stopped => ("stopped".to_owned(), ""),
            DriverError::Failed(e) => (e.clone(), ""),
        };
        DeviceProblem {
            message,
            hint: hint.to_owned(),
            detail,
            start_over: false,
        }
    }
}

/// Follows an operation that takes long.
pub(crate) trait Watch {
    /// Whether to give it up.
    fn stopped(&self) -> bool;
    /// What the system says it is doing.
    fn says(&self, what: &str);
}

/// What a booted simulator has to do with any other.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Containment {
    /// Apps whose bundle, data or shared data are outside the simulator's
    /// own directory, with where they are.
    pub outside: Vec<(String, String)>,
    /// Files of other simulators that its processes have open or that links
    /// on its disk lead to.
    pub strays: Vec<PathBuf>,
    /// Apps on the simulator's disk that the system doesn't list yet.
    pub unlisted: usize,
}

/// Outcome of preparing the on-device Android JVMTI probe for a package.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum AndroidProbeStage {
    /// Staged `.so` path inside the app's `code_cache/` and the device ABI.
    Staged { path: String, abi: String },
    /// App cannot be probed (for example, non-debuggable or unsupported ABI).
    Unavailable(String),
}

/// Devices, all in the one device set that is Chasm's own. Nothing here
/// can name a simulator in another set.
pub(crate) trait DeviceDriver: Send + Sync {
    fn platform(&self) -> DevicePlatform;
    fn backend(&self, udid: &str) -> Result<BackendIntent, DriverError>;
    fn validate_app(&self, path: &Path) -> Result<(), DeviceProblem> {
        let (extension, hint) = match self.platform() {
            DevicePlatform::Ios => (
                "app",
                "Name the .app directory a build for the iOS Simulator made",
            ),
            DevicePlatform::Android => ("apk", "Name the .apk file built for Android"),
        };
        if path.is_absolute()
            && path.extension().is_some_and(|e| e == extension)
            && path.metadata().is_ok_and(|m| match self.platform() {
                DevicePlatform::Ios => m.is_dir(),
                DevicePlatform::Android => m.is_file(),
            })
        {
            Ok(())
        } else {
            Err(super::core::problem(
                format!("{} isn't the path of an app bundle", path.display()),
                hint,
            ))
        }
    }
    /// The path of the device set, for people and tools.
    fn set(&self) -> &Path;
    /// The systems there are with the models each runs, oldest first.
    fn runtimes(&self) -> Result<Vec<Runtime>, DriverError>;
    /// The simulators in the set.
    fn list(&self) -> Result<Vec<Sim>, DriverError>;
    /// The IDs of the simulators booted on the machine, whatever set they
    /// are in, each with a number that differs from one boot to the next.
    fn booted(&self) -> Result<HashMap<String, u64>, DriverError>;
    /// Whether the service every simulator depends on crashed after `time`.
    /// The report of a crash comes some seconds after it.
    fn service_crashed_since(&self, _time: SystemTime) -> bool {
        false
    }

    fn create(&self, name: &str, model: &str, system: &str) -> Result<String, DriverError>;
    /// Clones a simulator that is shut down. The clone's processes would
    /// follow paths into that one: [`detach`](Self::detach) it before it
    /// boots.
    fn clone_of(&self, udid: &str, name: &str) -> Result<String, DriverError>;
    /// Whether any simulator in the set is being copied, asked for by this
    /// process or not. [`list`](Self::list) leaves the copy out until it is
    /// whole.
    fn is_copying(&self) -> bool {
        false
    }
    /// Boots it and waits until apps can run. Does nothing more for one
    /// that is booted.
    fn boot(&self, udid: &str, limit: Duration, watch: &dyn Watch) -> Result<(), DriverError>;
    /// Does nothing for one that is shut down.
    fn shutdown(&self, udid: &str) -> Result<(), DriverError>;
    fn delete(&self, udid: &str) -> Result<(), DriverError>;

    /// Has a clone that never booted keep to its own disk, and not to that
    /// of `from`, which it was cloned from.
    fn detach(&self, _udid: &str, _from: &str) -> Result<(), DriverError> {
        Ok(())
    }
    /// Sets a booted base up for use without a person: no introductions,
    /// and no questions over the app.
    fn configure(&self, udid: &str) -> Result<(), DriverError>;
    /// Takes the widgets off the home screen of a simulator that is shut
    /// down and has been booted before. Without the services that draw them
    /// they are blank.
    fn remove_widgets(&self, _udid: &str) -> Result<(), DriverError> {
        Ok(())
    }
    fn containment(&self, _udid: &str) -> Result<Containment, DriverError> {
        Ok(Default::default())
    }
    /// Has one that is shut down run with the services of `profile` from
    /// its next boot.
    fn set_services(&self, _udid: &str, _profile: &Profile) -> Result<(), DriverError> {
        Ok(())
    }
    /// The physical memory a booted one takes, in bytes.
    fn memory(&self, udid: &str) -> Result<u64, DriverError>;

    /// Installs an app bundle and returns its ID.
    fn install(&self, udid: &str, app: &Path) -> Result<String, DriverError>;
    /// Launches an app, ending the one that runs, and returns its pid. It
    /// prints to `output`.
    fn launch(
        &self,
        udid: &str,
        bundle: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        output: Option<&AppOutput>,
    ) -> Result<u32, DriverError>;
    /// The apps that were installed on it.
    fn apps(&self, udid: &str) -> Vec<String>;
    /// Where the bundle of an app that was installed on it is.
    fn app(&self, udid: &str, bundle: &str) -> Option<PathBuf>;
    /// The process of an app that was installed on it.
    fn pid(&self, udid: &str, bundle: &str) -> Option<u32>;
    /// What the simulator is called.
    fn name(&self, udid: &str) -> Option<String>;
    /// Has the system open a URL, in the app it belongs to.
    fn open_url(&self, udid: &str, url: &str) -> Result<(), DriverError>;
    /// Installs an app the simulator has anew, without its data.
    fn reset_app(&self, udid: &str, bundle: &str) -> Result<(), DriverError>;
    /// Installs the apps that a reset which was cut off left out.
    fn put_back(&self, _udid: &str) {}

    /// Stages the Android JVMTI probe agent into `bundle`'s `code_cache/`.
    fn stage_android_probe(
        &self,
        _udid: &str,
        _bundle: &str,
    ) -> Result<AndroidProbeStage, DriverError> {
        Ok(AndroidProbeStage::Unavailable("unsupported".into()))
    }
    /// Launches an Android app with `am start --attach-agent <attach>`.
    /// Returns `Ok(Some(pid))` if running, `Ok(None)` if confirmed exited
    /// immediately after launch, or `Err` on transport/launch failure.
    fn launch_android_with_agent(
        &self,
        _udid: &str,
        _bundle: &str,
        _attach: &str,
    ) -> Result<Option<u32>, DriverError> {
        Err(DriverError::Failed("unsupported".into()))
    }
    /// Attaches the Android JVMTI probe agent to an already-running process.
    fn attach_android_agent(
        &self,
        _udid: &str,
        _bundle: &str,
        _attach: &str,
    ) -> Result<(), DriverError> {
        Err(DriverError::Failed("unsupported".into()))
    }
    /// Checks readiness of an attached Android probe on `@<socket>`.
    fn android_probe_hello(
        &self,
        _udid: &str,
        _socket: &str,
        _limit: Duration,
    ) -> Result<(), chasm_device_probe::Unread> {
        Err(chasm_device_probe::Unread::Absent)
    }
    /// Captures a screen snapshot from an attached Android probe on `@<socket>`.
    fn android_probe_snap(
        &self,
        _udid: &str,
        _socket: &str,
        _limit: Duration,
    ) -> Result<chasm_device_probe::android::RawAndroidScreen, chasm_device_probe::Unread> {
        Err(chasm_device_probe::Unread::Absent)
    }
    /// Checks whether `bundle` is running on Android within `limit`.
    /// Returns `Ok(Some(pid))` if running, `Ok(None)` if confirmed absent,
    /// or `Err` on transport failure or timeout.
    fn android_pid(
        &self,
        udid: &str,
        bundle: &str,
        _limit: Duration,
    ) -> Result<Option<u32>, DriverError> {
        Ok(self.pid(udid, bundle))
    }
}

pub(super) trait Host: Send + Sync {
    /// Bytes free on the set's volume.
    fn free_bytes(&self) -> Option<u64>;
    fn pressure(&self) -> Option<chasm_run::sample::Pressure>;
    fn room(&self) -> Option<Room>;
    /// The machine's version of macOS, such as `26.7.3`.
    fn host(&self) -> String;
}

pub(super) struct DriverRegistry {
    pub host: Arc<dyn Host>,
    drivers: HashMap<DevicePlatform, Arc<dyn DeviceDriver>>,
}

impl DriverRegistry {
    pub fn new<T: Host + DeviceDriver + 'static>(first: Arc<T>) -> Self {
        let mut registry = Self {
            host: first.clone(),
            drivers: HashMap::new(),
        };
        registry.register(first);
        registry
    }

    pub fn register(&mut self, driver: Arc<dyn DeviceDriver>) {
        self.drivers.insert(driver.platform(), driver);
    }

    pub fn get(&self, platform: DevicePlatform) -> Result<&dyn DeviceDriver, DriverError> {
        self.drivers
            .get(&platform)
            .map(Arc::as_ref)
            .ok_or_else(|| DriverError::MissingToolchain {
                platform,
                detail: "No driver available".into(),
            })
    }

    pub fn iter(&self) -> impl Iterator<Item = (DevicePlatform, &dyn DeviceDriver)> {
        [DevicePlatform::Ios, DevicePlatform::Android]
            .into_iter()
            .filter_map(|p| Some((p, self.drivers.get(&p)?.as_ref())))
    }
}
