//! Launching apps so that they can tell where their views come from, and
//! asking them ([`chasm_device_probe`]).
//!
//! An app never pays for this with more than its launch taking a little
//! longer: one that ends at once with the library is launched again without
//! it, and one that crashed in the library is launched without it from then
//! on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chasm_device_probe::android::{
    AndroidResolver, ForwardGuard, RawAndroidScreen, attach_arg, socket_token,
};
use chasm_device_probe::{Resolver, Shown, Unfit, Unread, library, react};
use chasm_device_protocol::AppOutput;
use chasm_device_protocol::run::BackendIntent;
use chasm_protocol::{DeviceInspection, DevicePart};

use super::core::lock;
use super::scrub::Scrub;
use super::sim::{AndroidProbeStage, DeviceDriver, DriverError};

/// An app's environment variables.
type Env = BTreeMap<String, String>;

/// How long an app may take to load the library.
const LOAD: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(20);
/// Apps that what was found out of is kept of.
const APPS: usize = 64;
/// Parts told of a screen, which go in one message.
const PARTS: usize = 8000;

/// How an app was launched last.
#[derive(Clone, Debug)]
struct Launched {
    pid: u32,
    at: SystemTime,
    /// Why it runs without the library, if it does.
    without: Option<String>,
}

/// How an Android app was launched or attached last.
#[derive(Clone, Debug)]
struct AndroidLaunched {
    pid: u32,
    sock: Option<String>,
    #[allow(dead_code)]
    abi: Option<String>,
    built_at: Option<SystemTime>,
    /// Why it runs without the probe, if it does.
    without: Option<String>,
    /// Attached after the app was launched outside Chasm.
    late_attached: bool,
}

enum AndroidWait {
    Ready,
    Exited,
    TimedOut,
}

enum AndroidRead {
    Screen {
        raw: RawAndroidScreen,
        built_at: Option<SystemTime>,
        late_attached: bool,
    },
    Without(String),
    Unavailable {
        outside: bool,
        why: String,
    },
}

pub(super) struct Probes {
    /// Where the library is and apps make their sockets.
    dir: PathBuf,
    /// By simulator and bundle ID.
    launched: Mutex<HashMap<(String, String), Launched>>,
    /// By emulator and package name.
    android_launched: Mutex<HashMap<(String, String), AndroidLaunched>>,
    /// What [`chasm_device_probe::vet`] said of an executable, by its path
    /// and time.
    vetted: Mutex<HashMap<(PathBuf, SystemTime), Result<(), Unfit>>>,
    /// Builds that crashed in the library.
    crashed: Mutex<HashSet<(PathBuf, SystemTime)>>,
    resolver: Mutex<Resolver>,
    android_resolver: Mutex<AndroidResolver>,
}

/// Why an app has no library in a project that wants none.
const TURNED_OFF: &str = "`devices.probe` is off for this project";

/// Why an app is launched without the library.
struct Without {
    /// Goes on from "The app runs without it".
    why: String,
    /// What whoever launches it is told.
    note: Option<String>,
}

impl Without {
    /// For what is as it should be, told only to who inspects the app.
    fn quietly(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            note: None,
        }
    }
}

/// What an app is launched for.
pub(super) struct Launch<'a> {
    pub worktree: &'a Path,
    pub udid: &'a str,
    pub bundle: &'a str,
    pub args: &'a [String],
    pub env: &'a Env,
    /// Where it prints to.
    pub output: Option<&'a AppOutput>,
    /// The project wants its apps launched with the library.
    pub probe: bool,
}

/// A process of the app's, and what to tell of its launch.
pub(super) struct Running {
    pub pid: u32,
    pub note: Option<String>,
}

impl Probes {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            launched: Mutex::default(),
            android_launched: Mutex::default(),
            vetted: Mutex::default(),
            crashed: Mutex::default(),
            resolver: Mutex::default(),
            android_resolver: Mutex::default(),
        }
    }

    fn sockets(&self) -> PathBuf {
        self.dir.join("s")
    }

    pub fn launch(
        &self,
        sims: &dyn DeviceDriver,
        app: &Launch<'_>,
    ) -> Result<Running, DriverError> {
        if sims.platform() == chasm_protocol::DevicePlatform::Android {
            return self.launch_android(sims, app);
        }
        let ready = match app.probe {
            true => self.ready(sims, app),
            false => Err(Without::quietly(TURNED_OFF)),
        };
        let start = |env: &_| sims.launch(app.udid, app.bundle, app.args, env, app.output);
        self.start(ready, app, &start)
    }

    fn note_android(&self, udid: &str, bundle: &str, entry: AndroidLaunched) {
        let mut map = lock(&self.android_launched);
        if map.len() >= APPS {
            map.clear();
        }
        map.insert((udid.to_owned(), bundle.to_owned()), entry);
    }

    fn launch_android(
        &self,
        sims: &dyn DeviceDriver,
        app: &Launch<'_>,
    ) -> Result<Running, DriverError> {
        if !app.args.is_empty() || !app.env.is_empty() {
            return Ok(Running {
                pid: sims.launch(app.udid, app.bundle, app.args, app.env, app.output)?,
                note: None,
            });
        }
        let launch_plain =
            |without: String, note: Option<String>| -> Result<Running, DriverError> {
                let pid = sims.launch(app.udid, app.bundle, app.args, app.env, app.output)?;
                self.note_android(
                    app.udid,
                    app.bundle,
                    AndroidLaunched {
                        pid,
                        sock: None,
                        abi: None,
                        built_at: Some(SystemTime::now()),
                        without: Some(without),
                        late_attached: false,
                    },
                );
                Ok(Running { pid, note })
            };

        if !app.probe {
            return launch_plain(TURNED_OFF.to_owned(), None);
        }

        let (path, abi) = match sims.stage_android_probe(app.udid, app.bundle) {
            Ok(AndroidProbeStage::Staged { path, abi }) => (path, abi),
            Ok(AndroidProbeStage::Unavailable(why)) => return launch_plain(why, None),
            Err(e) => return launch_plain(format!("the probe couldn't be staged ({e:?})"), None),
        };

        let sock = socket_token();
        let attach = attach_arg(&path, &sock);
        let fallback_note = "It ended when launched with Chasm's inspection library, so it was \
                             launched without it. If it ends again, that isn't the library's fault.";
        let pid = match sims.launch_android_with_agent(app.udid, app.bundle, &attach)? {
            Some(pid) => pid,
            None => {
                return launch_plain(
                    "the app ended when it was launched with it".to_owned(),
                    Some(fallback_note.to_owned()),
                );
            }
        };

        match wait_android_hello(sims, app.udid, app.bundle, pid, &sock, LOAD) {
            AndroidWait::Ready => {
                self.note_android(
                    app.udid,
                    app.bundle,
                    AndroidLaunched {
                        pid,
                        sock: Some(sock),
                        abi: Some(abi),
                        built_at: Some(SystemTime::now()),
                        without: None,
                        late_attached: false,
                    },
                );
                Ok(Running { pid, note: None })
            }
            AndroidWait::Exited => launch_plain(
                "the app ended when it was launched with it".to_owned(),
                Some(fallback_note.to_owned()),
            ),
            AndroidWait::TimedOut => {
                self.note_android(
                    app.udid,
                    app.bundle,
                    AndroidLaunched {
                        pid,
                        sock: None,
                        abi: Some(abi),
                        built_at: Some(SystemTime::now()),
                        without: Some("the library didn't load into the app".to_owned()),
                        late_attached: false,
                    },
                );
                Ok(Running { pid, note: None })
            }
        }
    }

    /// Launches the app with the library if it is `ready`, and without it if
    /// it isn't or if the app ends at once with it.
    fn start(
        &self,
        ready: Result<PathBuf, Without>,
        app: &Launch<'_>,
        start: &dyn Fn(&Env) -> Result<u32, DriverError>,
    ) -> Result<Running, DriverError> {
        let noted = |pid, without| {
            let mut launched = lock(&self.launched);
            if launched.len() >= APPS {
                launched.clear();
            }
            let at = SystemTime::now();
            let key = (app.udid.to_owned(), app.bundle.to_owned());
            launched.insert(key, Launched { pid, at, without });
        };
        let library = match ready {
            Ok(library) => library,
            Err(Without { why, note }) => {
                let pid = start(app.env)?;
                noted(pid, Some(why));
                return Ok(Running { pid, note });
            }
        };
        let pid = start(&chasm_device_probe::launch_env(
            app.env,
            &library,
            &self.sockets(),
        ))?;
        let end = Instant::now() + LOAD;
        while chasm_device_probe::hello(&self.sockets(), pid).is_err() {
            if !is_alive(pid) {
                let pid = start(app.env)?;
                let why = "the app ended when it was launched with it";
                noted(pid, Some(why.to_owned()));
                let note = "It ended when launched with Chasm's inspection library, so it was \
                            launched without it. If it ends again, that isn't the library's fault.";
                let note = Some(note.to_owned());
                return Ok(Running { pid, note });
            }
            if Instant::now() >= end {
                // It runs, so it is left alone.
                noted(pid, Some("the library didn't load into the app".into()));
                return Ok(Running { pid, note: None });
            }
            thread::sleep(POLL);
        }
        noted(pid, None);
        Ok(Running { pid, note: None })
    }

    /// The library, if the app may and can be launched with it, or why not.
    fn ready(&self, sims: &dyn DeviceDriver, app: &Launch<'_>) -> Result<PathBuf, Without> {
        let bundle = (sims.app(app.udid, app.bundle))
            .ok_or_else(|| Without::quietly("it isn't an app of this device's own"))?;
        self.vet(&bundle, app.worktree).map_err(|unfit| {
            Without::quietly(match unfit {
                Unfit::NotOurs => "none of this worktree's code is in it".to_owned(),
                Unfit::Optimised => "it isn't a debug build".to_owned(),
                Unfit::NoDebugInfo => {
                    "its build's debug info is gone from this Mac; build it again".to_owned()
                }
                Unfit::Unreadable(why) => format!("it can't be read: {why}"),
            })
        })?;
        let before = lock(&self.launched)
            .get(&(app.udid.to_owned(), app.bundle.to_owned()))
            .cloned();
        let build = stamp(&bundle);
        if let Some(before) = before
            && before.without.is_none()
            && crashed_in_library(before.pid, before.at)
        {
            lock(&self.crashed).insert(build.clone());
        }
        if lock(&self.crashed).contains(&build) {
            return Err(Without {
                why: "it crashed in the library before".into(),
                note: Some(
                    "It crashed in Chasm's inspection library before, so it is launched without \
                     it until it is built again."
                        .into(),
                ),
            });
        }
        let sockets = self.sockets();
        (chasm_core::os::private_dir()
            .recursive(true)
            .create(&sockets))
        .map_err(|e| Without::quietly(format!("{}: {e}", sockets.display())))?;
        self.tidy(&sockets);
        library(&self.dir).map_err(Without::quietly)
    }

    fn vet(&self, bundle: &Path, worktree: &Path) -> Result<(), Unfit> {
        let key = stamp(bundle);
        if let Some(known) = lock(&self.vetted).get(&key) {
            return known.clone();
        }
        let found = chasm_device_probe::vet(bundle, worktree);
        let mut vetted = lock(&self.vetted);
        if vetted.len() >= APPS {
            vetted.clear();
        }
        vetted.insert(key, found.clone());
        found
    }

    /// Deletes the sockets of processes that are gone.
    fn tidy(&self, sockets: &Path) {
        for entry in std::fs::read_dir(sockets).into_iter().flatten().flatten() {
            let pid = entry.file_name().to_string_lossy().parse().ok();
            if pid.is_none_or(|pid: u32| !is_alive(pid)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// What is on the screen of the app `bundle`, with its sources. `shown`
    /// is what the device tells of it. What the app tells is told without
    /// the secrets of `scrub`.
    #[allow(clippy::too_many_arguments)]
    pub fn inspect(
        &self,
        sims: &dyn DeviceDriver,
        worktree: &Path,
        udid: &str,
        bundle: Option<&str>,
        shown: &[Shown],
        scrub: &Scrub,
        probe: bool,
    ) -> DeviceInspection {
        let none = |note: String| DeviceInspection {
            app: bundle.map(str::to_owned),
            parts: stand_ins(shown),
            notes: vec![note],
            ..DeviceInspection::default()
        };
        let android = sims.platform() == chasm_protocol::DevicePlatform::Android;
        let Some(bundle) = bundle else {
            return none("What is on the screen isn't an app of this project's.".into());
        };
        let pid = if android {
            None
        } else {
            let Some(pid) = sims.pid(udid, bundle) else {
                return none("What is on the screen isn't an app of this project's.".into());
            };
            Some(pid)
        };
        let name = sims.name(udid);
        let ask_react = || {
            let name = name.as_deref()?;
            let target = match pid {
                Some(pid) => react::find(pid, bundle, name),
                None => react::find_android(&reverse(sims, udid)?, bundle, name),
            };
            match target {
                Ok(target) => Some(react::read(&target, worktree, |t| scrub.text(t))),
                Err(react::Unasked::NoMetro) => None,
                Err(why) => Some(Err(why)),
            }
        };
        // On iOS, React Native is asked while the views are read. On Android,
        // Metro runs first so an active React Native session never triggers
        // native late-attach or mixes native views with Metro elements.
        let (native_ios, react) = if android {
            (None, ask_react())
        } else {
            thread::scope(|scope| {
                let react = scope.spawn(ask_react);
                let native_ios =
                    pid.map(|pid| (pid, chasm_device_probe::read(&self.sockets(), pid)));
                (native_ios, react.join().unwrap_or_default())
            })
        };
        let mut notes = Vec::new();
        let (react, is_react) = match react {
            None => (Vec::new(), false),
            Some(Ok((parts, mut told))) => {
                notes.append(&mut told);
                (parts, true)
            }
            Some(Err(why)) => {
                notes.push(match why {
                    react::Unasked::OneDebugger => {
                        "This app's React Native takes one debugger at a time, and asking it \
                         would close yours, so its elements have no source."
                            .to_owned()
                    }
                    react::Unasked::OldArchitecture => {
                        "React Native's elements have a source only with its new architecture."
                            .to_owned()
                    }
                    react::Unasked::Failed(why) => {
                        format!("React Native's elements couldn't be read: {why}.")
                    }
                    react::Unasked::NoMetro => String::new(),
                });
                (Vec::new(), false)
            }
        };
        let mut outside = false;
        let native = if android {
            if is_react && !react.is_empty() {
                Vec::new()
            } else {
                match self.read_android(sims, udid, bundle, probe) {
                    AndroidRead::Screen {
                        raw,
                        built_at,
                        late_attached,
                    } => {
                        if late_attached && has_empty_compose(&raw) {
                            outside = true;
                        }
                        let mut resolver = lock(&self.android_resolver);
                        let (parts, mut told) =
                            resolver.resolve(worktree, &raw, shown, built_at, |t| scrub.text(t));
                        notes.append(&mut told);
                        parts
                    }
                    AndroidRead::Without(why) => {
                        let msg = if why == TURNED_OFF {
                            "Links to code are off for this project (devices.probe in .chasm.yaml)."
                                .to_owned()
                        } else {
                            format!(
                                "The app runs without Chasm's inspection library, so where its views \
                                 come from isn't known: {why}."
                            )
                        };
                        notes.insert(0, msg);
                        stand_ins(shown)
                    }
                    AndroidRead::Unavailable {
                        outside: was_outside,
                        why,
                    } => {
                        outside = was_outside;
                        if notes.is_empty() || !why.is_empty() {
                            notes.insert(0, why);
                        }
                        stand_ins(shown)
                    }
                }
            }
        } else {
            match native_ios {
                Some((_, Ok(mut raw))) => {
                    for text in raw.views.iter_mut().filter_map(|v| v.text.as_mut()) {
                        *text = scrub.text(text);
                    }
                    let mut resolver = lock(&self.resolver);
                    let (parts, mut told) = resolver.resolve(worktree, &raw, shown);
                    notes.append(&mut told);
                    parts
                }
                _ if is_react && !react.is_empty() => Vec::new(),
                None => stand_ins(shown),
                Some((pid, Err(why))) => {
                    outside =
                        matches!(why, Unread::Absent) && !self.has_launched(udid, bundle, pid);
                    notes.insert(0, self.why_not(udid, bundle, pid, &why));
                    stand_ins(shown)
                }
            }
        };
        notes.retain(|n| !n.is_empty());
        let mut parts = react::within(native, react);
        if parts.len() > PARTS {
            // Each is after the one it is in.
            parts.truncate(PARTS);
            notes.push("The screen has more views than are told here.".into());
        }
        DeviceInspection {
            app: Some(bundle.to_owned()),
            outside,
            parts,
            notes,
            ..DeviceInspection::default()
        }
    }

    /// Reads a native Android snapshot from an attached probe, or attempts a
    /// safe late attach for an app launched outside Chasm.
    fn read_android(
        &self,
        sims: &dyn DeviceDriver,
        udid: &str,
        bundle: &str,
        probe: bool,
    ) -> AndroidRead {
        const SNAP_TIMEOUT: Duration = Duration::from_secs(5);
        const LATE_ATTACH_WAIT: Duration = Duration::from_millis(1500);

        if !probe {
            return AndroidRead::Without(TURNED_OFF.to_owned());
        }

        let Some(pid) = sims.pid(udid, bundle) else {
            return AndroidRead::Unavailable {
                outside: false,
                why: "What is on the screen isn't an app of this project's.".into(),
            };
        };

        let launched = lock(&self.android_launched)
            .get(&(udid.to_owned(), bundle.to_owned()))
            .cloned()
            .filter(|l| l.pid == pid);

        if let Some(launched) = launched {
            if let Some(sock) = launched.sock.as_deref() {
                return match sims.android_probe_snap(udid, sock, SNAP_TIMEOUT) {
                    Ok(raw) => AndroidRead::Screen {
                        raw,
                        built_at: launched.built_at,
                        late_attached: launched.late_attached,
                    },
                    Err(Unread::Busy) => AndroidRead::Unavailable {
                        outside: false,
                        why: "The app doesn't answer, so where its views come from isn't known. \
                              It may be stopped in a debugger or hang."
                            .into(),
                    },
                    Err(Unread::Failed(status)) => AndroidRead::Unavailable {
                        outside: false,
                        why: format!(
                            "The app's views couldn't be read ({status}). The app wasn't affected."
                        ),
                    },
                    Err(Unread::Absent) => AndroidRead::Unavailable {
                        outside: launched.late_attached,
                        why: "Chasm lost its connection to the app's inspection library. \
                              Launch it again to restore source links."
                            .into(),
                    },
                };
            }
            if let Some(why) = launched.without {
                return AndroidRead::Without(why);
            }
        }

        // Launched outside Chasm: try safe late attach (gives XML layouts
        // immediately; Compose needs launch-time attach for slot tables).
        let (path, abi) = match sims.stage_android_probe(udid, bundle) {
            Ok(AndroidProbeStage::Staged { path, abi }) => (path, abi),
            Ok(AndroidProbeStage::Unavailable(why)) => return AndroidRead::Without(why),
            Err(_) => {
                return AndroidRead::Unavailable {
                    outside: true,
                    why: "Chasm can only link views to code in debuggable apps it launched.".into(),
                };
            }
        };

        let sock = socket_token();
        let attach = attach_arg(&path, &sock);
        if sims.attach_android_agent(udid, bundle, &attach).is_err() {
            return AndroidRead::Unavailable {
                outside: true,
                why: "Chasm couldn't attach its inspection library to the running app. \
                      Launch it again to link views to code."
                    .into(),
            };
        }

        if !matches!(
            wait_android_hello(sims, udid, bundle, pid, &sock, LATE_ATTACH_WAIT),
            AndroidWait::Ready
        ) {
            return AndroidRead::Unavailable {
                outside: true,
                why: "Chasm couldn't attach its inspection library to the running app. \
                      Launch it again to link views to code."
                    .into(),
            };
        }

        self.note_android(
            udid,
            bundle,
            AndroidLaunched {
                pid,
                sock: Some(sock.clone()),
                abi: Some(abi),
                built_at: None,
                without: None,
                late_attached: true,
            },
        );

        match sims.android_probe_snap(udid, &sock, SNAP_TIMEOUT) {
            Ok(raw) => AndroidRead::Screen {
                raw,
                built_at: None,
                late_attached: true,
            },
            Err(_) => AndroidRead::Unavailable {
                outside: true,
                why: "The app's views couldn't be read. Launch it again to link views to code."
                    .into(),
            },
        }
    }

    /// Whether Chasm launched the app's process `pid`.
    fn has_launched(&self, udid: &str, bundle: &str, pid: u32) -> bool {
        (lock(&self.launched).get(&(udid.to_owned(), bundle.to_owned())))
            .is_some_and(|l| l.pid == pid)
    }

    /// Why an app doesn't tell where its views come from.
    fn why_not(&self, udid: &str, bundle: &str, pid: u32, why: &Unread) -> String {
        match why {
            Unread::Busy => {
                "The app doesn't answer, so where its views come from isn't known. It may be \
                 stopped in a debugger or hang."
                    .into()
            }
            Unread::Failed(status) => {
                format!("The app's views couldn't be read ({status}). The app wasn't affected.")
            }
            Unread::Absent => {
                let launched = lock(&self.launched)
                    .get(&(udid.to_owned(), bundle.to_owned()))
                    .cloned();
                match launched.filter(|l| l.pid == pid).map(|l| l.without) {
                    Some(Some(why)) if why == TURNED_OFF => {
                        "Links to code are off for this project (devices.probe in .chasm.yaml)."
                            .into()
                    }
                    Some(Some(why)) => format!(
                        "The app runs without Chasm's inspection library, so where its views \
                         come from isn't known: {why}."
                    ),
                    _ => "Chasm can only link views to code in apps it launched.".into(),
                }
            }
        }
    }
}

fn wait_android_hello(
    sims: &dyn DeviceDriver,
    udid: &str,
    bundle: &str,
    pid: u32,
    sock: &str,
    limit: Duration,
) -> AndroidWait {
    let end = Instant::now() + limit;
    let check_exited = || {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        // Only treat the app as exited when adb confirms the PID is gone;
        // transport errors or timeouts must not trigger a force-stop relaunch.
        matches!(sims.android_pid(udid, bundle, left), Ok(cur) if cur != Some(pid))
    };
    let backend = sims
        .backend(udid)
        .ok()
        .filter(|b| matches!(b, BackendIntent::AndroidEmulator { .. }));
    let guard = if let Some(intent) = backend {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return AndroidWait::TimedOut;
        }
        match ForwardGuard::open_with_timeout(&intent, sock, left) {
            Ok(g) => Some(g),
            Err(_) => {
                if check_exited() {
                    return AndroidWait::Exited;
                }
                return AndroidWait::TimedOut;
            }
        }
    } else {
        None
    };
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return AndroidWait::TimedOut;
        }
        let step = left.min(Duration::from_millis(500));
        let res = match &guard {
            Some(g) => g.hello(step),
            None => sims.android_probe_hello(udid, sock, step),
        };
        if res.is_ok() {
            return AndroidWait::Ready;
        }
        if check_exited() {
            return AndroidWait::Exited;
        }
        if Instant::now() >= end {
            return AndroidWait::TimedOut;
        }
        thread::sleep(POLL.min(end.saturating_duration_since(Instant::now())));
    }
}

fn has_empty_compose(raw: &RawAndroidScreen) -> bool {
    raw.windows.iter().any(|w| {
        w.views.iter().any(|v| {
            v.class
                .rsplit('.')
                .next()
                .is_some_and(|c| c == "AndroidComposeView")
                && v.compose.is_empty()
        })
    })
}

/// Use the running emulator's private server, even when another adb is on PATH.
fn reverse(sims: &dyn DeviceDriver, udid: &str) -> Option<String> {
    let mut adb = react::reverse_command(&sims.backend(udid).ok()?)?;
    let out = chasm_catalog::proc::output_by(&mut adb, Instant::now() + LOAD)
        .ok()
        .flatten();
    Some(
        out.filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default(),
    )
}

/// What the device tells, for an app that tells nothing itself. Which of them
/// only hold others isn't told, and one may be as large as the screen.
fn stand_ins(shown: &[Shown]) -> Vec<DevicePart> {
    (shown.iter())
        .map(|s| DevicePart {
            name: s.kind.clone(),
            text: s.text.clone(),
            identifier: s.identifier.clone(),
            frame: s.frame,
            ..DevicePart::default()
        })
        .collect()
}

/// Names a build of an app: its bundle and when that was put there.
fn stamp(bundle: &Path) -> (PathBuf, SystemTime) {
    let info = std::fs::metadata(bundle.join("Info.plist")).and_then(|m| m.modified());
    (bundle.to_owned(), info.unwrap_or(SystemTime::UNIX_EPOCH))
}

fn is_alive(pid: u32) -> bool {
    let process = i32::try_from(pid).ok().and_then(chasm_run::sample::proc);
    process.is_some_and(|p| !p.zombie)
}

/// Whether macOS reported that process `pid`, launched `since`, crashed in
/// the library.
fn crashed_in_library(pid: u32, since: SystemTime) -> bool {
    if is_alive(pid) {
        return false;
    }
    let Some(dir) = super::simctl::own_reports() else {
        return false;
    };
    let reports = std::fs::read_dir(dir);
    (reports.into_iter().flatten().flatten())
        .filter(|e| e.path().extension().is_some_and(|x| x == "ips"))
        .filter(|e| (e.metadata().and_then(|m| m.modified())).is_ok_and(|at| at >= since))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .any(|report| blames_library(&report, pid))
}

/// Whether a crash report is of `pid` and of something the library did. The
/// app's own code runs below the library's hooks, as when a nib is loaded, and
/// what goes wrong there isn't the library's doing.
fn blames_library(report: &str, pid: u32) -> bool {
    // A line about the report comes before it.
    let body = report.split_once('\n').map_or("", |(_, body)| body);
    let Ok(body) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let faulting = body["faultingThread"].as_u64().unwrap_or(0) as usize;
    let frames = body["threads"][faulting]["frames"].as_array();
    let is_library = |frame: &serde_json::Value| {
        let image = frame["imageIndex"].as_u64().unwrap_or(u64::MAX) as usize;
        let name = body["usedImages"][image]["name"].as_str();
        name.is_some_and(|n| n.starts_with("libChasmProbe"))
    };
    let waits = |frame: &serde_json::Value| {
        (frame["symbol"].as_str()).is_some_and(|s| chasm_device_probe::HOOKS.contains(&s))
    };
    // Innermost first.
    let own = frames.is_some_and(|frames| {
        (frames.iter().position(is_library)).is_some_and(|at| at == 0 || !waits(&frames[at]))
    });
    body["pid"].as_u64() == Some(pid.into()) && own
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_that_ends_with_the_library_runs_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let probes = Probes::new(dir.path().to_owned());
        let app = Launch {
            worktree: dir.path(),
            udid: "u",
            bundle: "b",
            args: &[],
            env: &BTreeMap::new(),
            output: None,
            probe: true,
        };
        let started = Mutex::new(Vec::new());
        let start = |env: &Env| {
            let with = env.contains_key("DYLD_INSERT_LIBRARIES");
            let program = if with { "/usr/bin/true" } else { "/bin/sleep" };
            let child = std::process::Command::new(program).arg("30").spawn();
            let child = child.unwrap();
            let pid = child.id();
            lock(&started).push((with, child));
            Ok(pid)
        };
        let library = PathBuf::from("/none/lib.dylib");
        let ran = probes.start(Ok(library), &app, &start);
        let mut started = started.into_inner().unwrap();
        let alive = is_alive(started[1].1.id());
        for (_, child) in &mut started {
            let _ = child.kill();
            let _ = child.wait();
        }
        let ran = ran.ok().unwrap();
        assert_eq!(
            (started[0].0, started[1].0, started.len()),
            (true, false, 2)
        );
        assert!(alive && ran.pid == started[1].1.id());
        assert!(ran.note.unwrap().contains("launched without it"));
        let why = |pid| probes.why_not("u", "b", pid, &Unread::Absent);
        let told = why(ran.pid);
        assert!(
            told.contains("ended when it was launched with it"),
            "{told}"
        );
        assert!(probes.has_launched("u", "b", ran.pid));
        // One that ran before, or was started from the home screen.
        assert!(!probes.has_launched("u", "b", ran.pid + 1));
        let told = why(ran.pid + 1);
        assert!(
            told.contains("in apps it launched") && !told.contains('`'),
            "{told}"
        );

        // The project wants no links to code.
        let ready = Err(Without::quietly(TURNED_OFF));
        let start = |_: &Env| Ok(ran.pid);
        probes.start(ready, &app, &start).ok().unwrap();
        let told = why(ran.pid);
        assert!(
            told.starts_with("Links to code are off for this project"),
            "{told}"
        );
    }

    #[test]
    fn a_crash_is_the_librarys_only_if_its_thread_was_in_it() {
        let report = |thread: u32| {
            format!(
                "{{\"app_name\":\"A\"}}\n{{\"pid\":7,\"faultingThread\":{thread},\"threads\":[\
                 {{\"frames\":[{{\"imageIndex\":0}}]}},{{\"frames\":[{{\"imageIndex\":1}}]}}],\
                 \"usedImages\":[{{\"name\":\"UIKitCore\"}},{{\"name\":\"libChasmProbe.dylib\"}}]}}"
            )
        };
        assert!(blames_library(&report(1), 7));
        assert!(!blames_library(&report(0), 7));
        assert!(!blames_library(&report(1), 8));
        assert!(!blames_library("not a report", 7));
    }

    /// The stacks are from reports of iOS 26.5 and 27.3 simulators.
    #[test]
    fn a_crash_below_a_hook_is_the_apps() {
        let images = [
            "Demo",
            "UIKitCore",
            "libobjc.A.dylib",
            "libsystem_c.dylib",
            "libChasmProbe.dylib",
        ];
        let blames = |stack: &[(&str, &str)]| {
            let frame = |(image, symbol): &(&str, &str)| {
                let image = images.iter().position(|i| i == image).unwrap();
                serde_json::json!({ "imageIndex": image, "symbol": symbol })
            };
            let frames: Vec<_> = stack.iter().map(frame).collect();
            let used: Vec<_> = (images.iter())
                .map(|name| serde_json::json!({ "name": name }))
                .collect();
            let body = serde_json::json!({
                "pid": 7, "faultingThread": 0,
                "threads": [{ "frames": frames }], "usedImages": used,
            });
            blames_library(&format!("{{}}\n{body}"), 7)
        };
        let hook = ("libChasmProbe.dylib", "instantiate");
        let loading = ("UIKitCore", "-[UINib instantiateWithOwner:options:]");
        let app = ("Demo", "-[Owner viewDidAppear:]");
        // `init(coder:)` of the app's own.
        let coder = ("Demo", "-[NotFromNib initWithCoder:]");
        assert!(!blames(&[coder, loading, hook, app]));
        // An outlet that isn't there.
        let abort = ("libsystem_c.dylib", "abort");
        let throw = ("libobjc.A.dylib", "objc_exception_throw");
        let connect = ("UIKitCore", "-[UIRuntimeOutletConnection connect]");
        assert!(!blames(&[abort, throw, connect, loading, hook, app]));
        // The same, thrown again on its way.
        let rethrow = ("libobjc.A.dylib", "objc_exception_rethrow");
        assert!(!blames(&[abort, rethrow, hook, app]));

        // What the library does itself, also through the system.
        let own = ("libChasmProbe.dylib", "nibOf");
        let send = ("libobjc.A.dylib", "objc_msgSend");
        assert!(blames(&[send, own, hook, app]));
        assert!(blames(&[hook, app]));
    }

    struct MockAndroidDriver {
        stage: Mutex<AndroidProbeStage>,
        pid: Mutex<Option<u32>>,
        pid_err: Mutex<bool>,
        agent_launch_exited: Mutex<bool>,
        agent_launch_err: Mutex<bool>,
        hello_ok: Mutex<bool>,
        snap: Mutex<Option<RawAndroidScreen>>,
        calls: Mutex<Vec<String>>,
    }

    impl MockAndroidDriver {
        fn new(stage: AndroidProbeStage, snap: Option<RawAndroidScreen>) -> Self {
            Self {
                stage: Mutex::new(stage),
                pid: Mutex::new(None),
                pid_err: Mutex::new(false),
                agent_launch_exited: Mutex::new(false),
                agent_launch_err: Mutex::new(false),
                hello_ok: Mutex::new(true),
                snap: Mutex::new(snap),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl DeviceDriver for MockAndroidDriver {
        fn platform(&self) -> chasm_protocol::DevicePlatform {
            chasm_protocol::DevicePlatform::Android
        }
        fn backend(&self, _: &str) -> Result<BackendIntent, DriverError> {
            Err(DriverError::Gone)
        }
        fn set(&self) -> &Path {
            Path::new("/mock")
        }
        fn runtimes(&self) -> Result<Vec<super::super::sim::Runtime>, DriverError> {
            Ok(Vec::new())
        }
        fn list(&self) -> Result<Vec<super::super::sim::Sim>, DriverError> {
            Ok(Vec::new())
        }
        fn booted(&self) -> Result<HashMap<String, u64>, DriverError> {
            Ok(HashMap::new())
        }
        fn create(&self, _: &str, _: &str, _: &str) -> Result<String, DriverError> {
            Err(DriverError::Gone)
        }
        fn clone_of(&self, _: &str, _: &str) -> Result<String, DriverError> {
            Err(DriverError::Gone)
        }
        fn boot(
            &self,
            _: &str,
            _: Duration,
            _: &dyn super::super::sim::Watch,
        ) -> Result<(), DriverError> {
            Ok(())
        }
        fn shutdown(&self, _: &str) -> Result<(), DriverError> {
            Ok(())
        }
        fn delete(&self, _: &str) -> Result<(), DriverError> {
            Ok(())
        }
        fn configure(&self, _: &str) -> Result<(), DriverError> {
            Ok(())
        }
        fn memory(&self, _: &str) -> Result<u64, DriverError> {
            Ok(0)
        }
        fn install(&self, _: &str, _: &Path) -> Result<String, DriverError> {
            Ok("com.example.app".into())
        }
        fn launch(
            &self,
            _: &str,
            _: &str,
            _: &[String],
            _: &BTreeMap<String, String>,
            _: Option<&AppOutput>,
        ) -> Result<u32, DriverError> {
            lock(&self.calls).push("launch_plain".into());
            *lock(&self.pid) = Some(200);
            Ok(200)
        }
        fn apps(&self, _: &str) -> Vec<String> {
            Vec::new()
        }
        fn app(&self, _: &str, _: &str) -> Option<PathBuf> {
            None
        }
        fn pid(&self, _: &str, _: &str) -> Option<u32> {
            *lock(&self.pid)
        }
        fn name(&self, _: &str) -> Option<String> {
            Some("Pixel - 16 - API 36".into())
        }
        fn open_url(&self, _: &str, _: &str) -> Result<(), DriverError> {
            Ok(())
        }
        fn reset_app(&self, _: &str, _: &str) -> Result<(), DriverError> {
            Ok(())
        }
        fn stage_android_probe(&self, _: &str, _: &str) -> Result<AndroidProbeStage, DriverError> {
            lock(&self.calls).push("stage".into());
            Ok(lock(&self.stage).clone())
        }
        fn launch_android_with_agent(
            &self,
            _: &str,
            _: &str,
            attach: &str,
        ) -> Result<Option<u32>, DriverError> {
            lock(&self.calls).push(format!("launch_agent:{attach}"));
            if *lock(&self.agent_launch_err) {
                return Err(DriverError::TimedOut("read initial pid"));
            }
            if *lock(&self.agent_launch_exited) {
                *lock(&self.pid) = None;
                return Ok(None);
            }
            *lock(&self.pid) = Some(100);
            Ok(Some(100))
        }
        fn attach_android_agent(&self, _: &str, _: &str, attach: &str) -> Result<(), DriverError> {
            lock(&self.calls).push(format!("attach:{attach}"));
            Ok(())
        }
        fn android_probe_hello(&self, _: &str, _: &str, _: Duration) -> Result<(), Unread> {
            if *lock(&self.hello_ok) {
                Ok(())
            } else {
                Err(Unread::Absent)
            }
        }
        fn android_probe_snap(
            &self,
            _: &str,
            _: &str,
            _: Duration,
        ) -> Result<RawAndroidScreen, Unread> {
            lock(&self.snap).clone().ok_or(Unread::Absent)
        }
        fn android_pid(&self, _: &str, _: &str, _: Duration) -> Result<Option<u32>, DriverError> {
            if *lock(&self.pid_err) {
                return Err(DriverError::Failed("adb offline".into()));
            }
            Ok(*lock(&self.pid))
        }
    }

    #[test]
    fn android_launch_attaches_probe_and_inspect_resolves_xml() {
        let dir = tempfile::tempdir().unwrap();
        let layout = dir.path().join("app/src/main/res/layout/activity_main.xml");
        std::fs::create_dir_all(layout.parent().unwrap()).unwrap();
        std::fs::write(
            &layout,
            "<LinearLayout xmlns:android=\"http://schemas.android.com/apk/res/android\">\n\
             <Button android:id=\"@+id/go_btn\"/>\n\
             </LinearLayout>\n",
        )
        .unwrap();

        let screen: RawAndroidScreen = serde_json::from_value(serde_json::json!({
            "app": "com.example.app",
            "density": 2.0,
            "width": 1080,
            "height": 2400,
            "compose_enabled": true,
            "windows": [{
                "offset": [0, 0],
                "views": [{
                    "class": "android.widget.Button",
                    "id": "go_btn",
                    "layout": "activity_main",
                    "frame": [20, 40, 200, 80],
                    "draws": true,
                    "text": "Go"
                }]
            }]
        }))
        .unwrap();

        let driver = MockAndroidDriver::new(
            AndroidProbeStage::Staged {
                path: "/data/user/0/com.example.app/code_cache/libchasm_probe.so".into(),
                abi: "arm64-v8a".into(),
            },
            Some(screen),
        );
        let probes = Probes::new(dir.path().to_owned());
        let app = Launch {
            worktree: dir.path(),
            udid: "Chasm_1",
            bundle: "com.example.app",
            args: &[],
            env: &BTreeMap::new(),
            output: None,
            probe: true,
        };

        let ran = probes.launch(&driver, &app).unwrap();
        assert_eq!(ran.pid, 100);
        assert!(ran.note.is_none());

        let inspection = probes.inspect(
            &driver,
            dir.path(),
            "Chasm_1",
            Some("com.example.app"),
            &[],
            &Scrub::new(std::iter::empty()),
            true,
        );
        assert!(!inspection.outside);
        assert_eq!(inspection.parts.len(), 1);
        let src = inspection.parts[0].source.as_ref().unwrap();
        assert_eq!(
            src.at.to_string(),
            "app/src/main/res/layout/activity_main.xml:2"
        );
        assert_eq!(src.certainty, chasm_protocol::SourceCertainty::Line);
    }

    #[test]
    fn android_launch_falls_back_when_agent_launch_fails() {
        let dir = tempfile::tempdir().unwrap();
        let driver = MockAndroidDriver::new(
            AndroidProbeStage::Staged {
                path: "/data/user/0/com.example.app/code_cache/libchasm_probe.so".into(),
                abi: "arm64-v8a".into(),
            },
            None,
        );
        *lock(&driver.agent_launch_exited) = true;
        let probes = Probes::new(dir.path().to_owned());
        let app = Launch {
            worktree: dir.path(),
            udid: "Chasm_1",
            bundle: "com.example.app",
            args: &[],
            env: &BTreeMap::new(),
            output: None,
            probe: true,
        };

        let ran = probes.launch(&driver, &app).unwrap();
        assert_eq!(ran.pid, 200);
        assert!(ran.note.unwrap().contains("launched without it"));
        let calls = lock(&driver.calls).clone();
        assert!(calls.iter().any(|c| c.starts_with("launch_agent:")));
        assert!(calls.iter().any(|c| c == "launch_plain"));
    }

    #[test]
    fn android_launch_does_not_relaunch_when_initial_pid_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let driver = MockAndroidDriver::new(
            AndroidProbeStage::Staged {
                path: "/data/user/0/com.example.app/code_cache/libchasm_probe.so".into(),
                abi: "arm64-v8a".into(),
            },
            None,
        );
        *lock(&driver.agent_launch_err) = true;
        let probes = Probes::new(dir.path().to_owned());
        let app = Launch {
            worktree: dir.path(),
            udid: "Chasm_1",
            bundle: "com.example.app",
            args: &[],
            env: &BTreeMap::new(),
            output: None,
            probe: true,
        };

        assert!(probes.launch(&driver, &app).is_err());
        let calls = lock(&driver.calls).clone();
        assert!(calls.iter().any(|c| c.starts_with("launch_agent:")));
        assert!(!calls.iter().any(|c| c == "launch_plain"));
    }

    #[test]
    fn android_late_attach_marks_outside_when_compose_slot_table_empty() {
        let dir = tempfile::tempdir().unwrap();
        let screen: RawAndroidScreen = serde_json::from_value(serde_json::json!({
            "app": "com.example.app",
            "density": 2.0,
            "width": 1080,
            "height": 2400,
            "compose_enabled": false,
            "windows": [{
                "offset": [0, 0],
                "views": [{
                    "class": "androidx.compose.ui.platform.AndroidComposeView",
                    "frame": [0, 0, 1080, 2400],
                    "draws": false,
                    "compose": []
                }]
            }]
        }))
        .unwrap();

        let driver = MockAndroidDriver::new(
            AndroidProbeStage::Staged {
                path: "/data/user/0/com.example.app/code_cache/libchasm_probe.so".into(),
                abi: "arm64-v8a".into(),
            },
            Some(screen),
        );
        *lock(&driver.pid) = Some(555);
        let probes = Probes::new(dir.path().to_owned());

        let inspection = probes.inspect(
            &driver,
            dir.path(),
            "Chasm_1",
            Some("com.example.app"),
            &[],
            &Scrub::new(std::iter::empty()),
            true,
        );
        assert!(inspection.outside);
        assert!(
            inspection
                .notes
                .iter()
                .any(|n| n.contains("Launch the app with Chasm")),
            "{:?}",
            inspection.notes
        );
        assert!(lock(&driver.calls).iter().any(|c| c.starts_with("attach:")));
    }

    #[test]
    fn android_inspect_respects_probe_disabled_even_without_launch_cache() {
        let dir = tempfile::tempdir().unwrap();
        let driver = MockAndroidDriver::new(
            AndroidProbeStage::Staged {
                path: "/data/user/0/com.example.app/code_cache/libchasm_probe.so".into(),
                abi: "arm64-v8a".into(),
            },
            None,
        );
        *lock(&driver.pid) = Some(777);
        let probes = Probes::new(dir.path().to_owned());

        let inspection = probes.inspect(
            &driver,
            dir.path(),
            "Chasm_1",
            Some("com.example.app"),
            &[],
            &Scrub::new(std::iter::empty()),
            false,
        );
        assert!(!inspection.outside);
        assert!(lock(&driver.calls).is_empty());
        assert!(
            inspection.notes.iter().any(|n| n.contains("devices.probe")),
            "{:?}",
            inspection.notes
        );
    }

    #[test]
    fn android_wait_does_not_relaunch_on_adb_pid_error_but_relaunches_on_confirmed_exit() {
        let driver = MockAndroidDriver::new(
            AndroidProbeStage::Staged {
                path: "/data/user/0/com.example.app/code_cache/libchasm_probe.so".into(),
                abi: "arm64-v8a".into(),
            },
            None,
        );
        *lock(&driver.hello_ok) = false;
        *lock(&driver.pid) = Some(100);
        *lock(&driver.pid_err) = true;
        assert!(matches!(
            wait_android_hello(
                &driver,
                "Chasm_1",
                "com.example.app",
                100,
                "chasm-probe-test",
                Duration::from_millis(60),
            ),
            AndroidWait::TimedOut
        ));

        *lock(&driver.pid_err) = false;
        *lock(&driver.pid) = None;
        assert!(matches!(
            wait_android_hello(
                &driver,
                "Chasm_1",
                "com.example.app",
                100,
                "chasm-probe-test",
                Duration::from_millis(60),
            ),
            AndroidWait::Exited
        ));
    }
}
