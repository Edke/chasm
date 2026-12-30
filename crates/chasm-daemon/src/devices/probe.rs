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

use chasm_device_probe::{Resolver, Shown, Unfit, Unread, library, react};
use chasm_device_protocol::AppOutput;
use chasm_protocol::{DeviceInspection, DevicePart};

use super::core::lock;
use super::scrub::Scrub;
use super::sim::{DeviceDriver, DriverError};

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

pub(super) struct Probes {
    /// Where the library is and apps make their sockets.
    dir: PathBuf,
    /// By simulator and bundle ID.
    launched: Mutex<HashMap<(String, String), Launched>>,
    /// What [`chasm_device_probe::vet`] said of an executable, by its path
    /// and time.
    vetted: Mutex<HashMap<(PathBuf, SystemTime), Result<(), Unfit>>>,
    /// Builds that crashed in the library.
    crashed: Mutex<HashSet<(PathBuf, SystemTime)>>,
    resolver: Mutex<Resolver>,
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
            vetted: Mutex::default(),
            crashed: Mutex::default(),
            resolver: Mutex::default(),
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
            return Ok(Running {
                pid: sims.launch(app.udid, app.bundle, app.args, app.env, app.output)?,
                note: None,
            });
        }
        let ready = match app.probe {
            true => self.ready(sims, app),
            false => Err(Without::quietly(TURNED_OFF)),
        };
        let start = |env: &_| sims.launch(app.udid, app.bundle, app.args, env, app.output);
        self.start(ready, app, &start)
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
    pub fn inspect(
        &self,
        sims: &dyn DeviceDriver,
        worktree: &Path,
        udid: &str,
        bundle: Option<&str>,
        shown: &[Shown],
        scrub: &Scrub,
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
        // React Native is asked while the views are read.
        let (native, react) = thread::scope(|scope| {
            let react = scope.spawn(|| {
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
            });
            let native = pid.map(|pid| (pid, chasm_device_probe::read(&self.sockets(), pid)));
            (native, react.join().unwrap_or_default())
        });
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
        let native = match native {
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
            None => {
                if notes.is_empty() {
                    notes.push("Native Android views have no source links. For React Native, run a development build connected to Metro.".into());
                }
                stand_ins(shown)
            }
            Some((pid, Err(why))) => {
                outside = matches!(why, Unread::Absent) && !self.has_launched(udid, bundle, pid);
                notes.insert(0, self.why_not(udid, bundle, pid, &why));
                stand_ins(shown)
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
}
