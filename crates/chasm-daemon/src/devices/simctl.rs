//! DeviceDriver through `xcrun simctl`, in a device set of Chasm's own.
//!
//! Every command names the set with `--set`, so none can reach the user's
//! simulators, which are in the default one. `xcodebuild` looks only there,
//! so it can't run tests on Chasm's devices; it builds for them with
//! `-destination 'generic/platform=iOS Simulator'`.
//!
//! # Clones
//!
//! `simctl clone` makes one that uses files of the simulator it was cloned
//! from. [`super::detach`] says how, and what is done about it.
//! [`containment`](DeviceDriver::containment) checks the result after every
//! boot, since a system may keep paths somewhere else one day.

use chasm_device_protocol::run::BackendIntent;
use chasm_protocol::DevicePlatform;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

use chasm_device_protocol::AppOutput;
use chasm_run::sample::Proc;
use serde::Deserialize;
use serde_json::Value;

#[cfg(unix)]
use super::detach;
use super::memory::{self, Room};
use super::reset::{Kept, Steps};
use super::sim::{Containment, DeviceDriver, DriverError, Kind, Power, Runtime, Sim, Watch};
use super::slim::{self, Profile};

/// How long an operation that isn't a boot may take. They take seconds on
/// a quiet Mac and minutes on a busy one.
const LIMIT: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(50);

pub(crate) struct Simctl {
    set: PathBuf,
    host: OnceLock<String>,
}

impl Simctl {
    pub fn new(set: PathBuf) -> Self {
        Self {
            set,
            host: OnceLock::new(),
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("/usr/bin/xcrun");
        cmd.arg("simctl").arg("--set").arg(&self.set);
        cmd
    }

    fn run<const N: usize>(
        &self,
        what: &'static str,
        args: [&str; N],
    ) -> Result<Vec<u8>, DriverError> {
        fs::create_dir_all(&self.set).map_err(failed)?;
        let mut cmd = self.command();
        cmd.args(args);
        finish(cmd, what, LIMIT, None)
    }

    fn device(&self, udid: &str) -> PathBuf {
        self.set.join(udid)
    }

    /// Closes the files of a simulator that is shut down, or opens them.
    fn seal(&self, udid: &str, sealed: bool) -> Result<(), DriverError> {
        #[cfg(unix)]
        detach::seal(&self.device(udid), sealed).map_err(failed)?;
        #[cfg(not(unix))]
        let _ = (udid, sealed);
        Ok(())
    }

    /// The files of other simulators that a booted one uses.
    #[cfg(unix)]
    fn strays(&self, udid: &str) -> Result<Vec<PathBuf>, DriverError> {
        let homes = detach::Homes::new(&self.set, chasm_core::os::home_dir().as_deref());
        let mut found = detach::strays(&self.device(udid), &homes).map_err(failed)?;
        let pids: Vec<_> = processes_of(udid)?.iter().map(i32::to_string).collect();
        let mut lsof = Command::new("/usr/sbin/lsof");
        lsof.args(["-nPw", "-Fn", "-p", &pids.join(",")]);
        let (_, open, why) = output(lsof, "list its open files", LIMIT, None)?;
        // It fails if a process has ended meanwhile, having listed the rest.
        if !open.starts_with(b"p") {
            return Err(failed(format!(
                "cannot list its open files: {}",
                why.trim()
            )));
        }
        found.extend(detach::open_strays(&open, udid, &homes));
        Ok(found)
    }

    #[cfg(not(unix))]
    fn strays(&self, _: &str) -> Result<Vec<PathBuf>, DriverError> {
        Ok(Vec::new())
    }

    /// Whether a `simctl` waits for a copy of a simulator in the set, which
    /// an earlier chasmd may have started.
    fn is_asked_to_copy(&self) -> io::Result<bool> {
        let mut args = chasm_run::sample::ArgsReader::new()?;
        let all = chasm_run::sample::processes()?;
        Ok((all.iter())
            .filter(|p| !p.zombie && p.name == "simctl")
            .filter_map(|p| args.args(p.pid))
            .any(|args| copies_in(&args, &self.set)))
    }

    fn listed_apps(&self, udid: &str) -> Result<BTreeMap<String, App>, DriverError> {
        let listed = self.run("list its apps", ["listapps", udid])?;
        let json = converted(&listed, "json", "read its list of apps")?;
        serde_json::from_slice(&json).map_err(failed)
    }
}

/// An app as `simctl listapps` tells of it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct App {
    #[serde(default)]
    application_type: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    data_container: Option<String>,
    #[serde(default)]
    group_containers: BTreeMap<String, Value>,
}

fn failed(e: impl ToString) -> DriverError {
    DriverError::Failed(e.to_string())
}

/// Runs `cmd` to its end, giving `watch` each line it prints. Its output,
/// or why it failed.
fn finish(
    cmd: Command,
    what: &'static str,
    limit: Duration,
    watch: Option<&dyn Watch>,
) -> Result<Vec<u8>, DriverError> {
    let (success, out, err) = output(cmd, what, limit, watch)?;
    if success {
        Ok(out)
    } else {
        Err(classify(&err, what))
    }
}

/// As [`finish`], but tells whether it succeeded, with all it printed.
fn output(
    mut cmd: Command,
    what: &'static str,
    limit: Duration,
    watch: Option<&dyn Watch>,
) -> Result<(bool, Vec<u8>, String), DriverError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child =
        chasm_core::spawn::spawn(&mut cmd).map_err(|e| DriverError::MissingToolchain {
            platform: DevicePlatform::Ios,
            detail: format!("cannot run xcrun: {e}"),
        })?;
    let (line, lines) = mpsc::channel();
    let stdout = child.stdout.take().expect("piped");
    let out = std::thread::spawn(move || {
        let mut all = Vec::new();
        let mut reader = BufReader::new(stdout);
        loop {
            let from = all.len();
            match reader.read_until(b'\n', &mut all) {
                Ok(0) | Err(_) => return all,
                Ok(_) => {
                    let _ = line.send(String::from_utf8_lossy(&all[from..]).trim().to_owned());
                }
            }
        }
    });
    let mut stderr = child.stderr.take().expect("piped");
    let err = std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = stderr.read_to_end(&mut all);
        String::from_utf8_lossy(&all).into_owned()
    });
    let end = Instant::now() + limit;
    let status = loop {
        if let Some(watch) = watch {
            for text in lines.try_iter() {
                watch.says(&text);
            }
        }
        if let Some(status) = child.try_wait().map_err(failed)? {
            break status;
        }
        if watch.is_some_and(|w| w.stopped()) {
            end_child(&mut child);
            return Err(DriverError::Stopped);
        }
        if Instant::now() >= end {
            end_child(&mut child);
            return Err(DriverError::TimedOut(what));
        }
        std::thread::sleep(POLL);
    };
    let out = out.join().unwrap_or_default();
    Ok((status.success(), out, err.join().unwrap_or_default()))
}

fn end_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// What `simctl` means by the text it failed with.
fn classify(stderr: &str, what: &str) -> DriverError {
    let has = |text: &str| stderr.contains(text);
    if has("No space left on device") || has("NSPOSIXErrorDomain, code=28") {
        DriverError::DiskFull
    } else if has("Invalid device: ") || has("Invalid device or device pair") {
        DriverError::Gone
    } else if has("unable to find utility") || has("xcode-select") || has("license") {
        DriverError::MissingToolchain {
            platform: DevicePlatform::Ios,
            detail: stderr.trim().to_owned(),
        }
    } else {
        // The first line says only that something failed; the rest why.
        let why: Vec<_> = stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("An error was encountered"))
            .collect();
        DriverError::Failed(format!("the simulator couldn't {what}: {}", why.join(" ")))
    }
}

/// Leaves only apps and folders on a home screen: SpringBoard's own word
/// for a widget, or a stack of them, is a custom icon.
fn drop_widgets(icons: &mut serde_json::Value) {
    use serde_json::Value;
    match icons {
        Value::Array(all) => {
            all.retain(|icon| icon["iconType"] != "custom" && icon["elementType"] != "widget");
            all.iter_mut().for_each(drop_widgets);
        }
        Value::Object(map) => map.values_mut().for_each(drop_widgets),
        _ => {}
    }
}

/// A home screen's property list without its widgets.
fn without_widgets(plist: &[u8]) -> Result<Vec<u8>, DriverError> {
    const READ: &str = "read its home screen";
    const WRITE: &str = "write its home screen";
    let xml = converted(plist, "xml1", READ)?;
    let texts = dates_as_texts(&String::from_utf8_lossy(&xml));
    let json = converted(texts.as_bytes(), "json", READ)?;
    let mut icons = serde_json::from_slice(&json).map_err(failed)?;
    drop_widgets(&mut icons);
    let json = serde_json::to_vec(&icons).map_err(failed)?;
    let xml = converted(&json, "xml1", WRITE)?;
    let dates = texts_as_dates(&String::from_utf8_lossy(&xml));
    converted(dates.as_bytes(), "binary1", WRITE)
}

/// `plist`, in any form, in `format`.
fn converted(plist: &[u8], format: &str, what: &'static str) -> Result<Vec<u8>, DriverError> {
    let mut file = tempfile::NamedTempFile::new().map_err(failed)?;
    io::Write::write_all(&mut file, plist).map_err(failed)?;
    let mut cmd = Command::new("/usr/bin/plutil");
    cmd.args(["-convert", format, "-o", "-"]).arg(file.path());
    finish(cmd, what, LIMIT, None)
}

/// A property list has dates and JSON has none, so there one is a text
/// that begins with this.
const DATE: &str = "chasm-date:";

/// The dates in a property list's XML as texts. What its texts say is
/// escaped, so a tag is one.
fn dates_as_texts(xml: &str) -> String {
    xml.replace("<date>", &format!("<string>{DATE}"))
        .replace("</date>", "</string>")
}

/// Back from [`dates_as_texts`].
fn texts_as_dates(xml: &str) -> String {
    let date = format!("<string>{DATE}");
    let mut parts = xml.split(&date);
    let mut whole = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        whole.push_str("<date>");
        whole.push_str(&part.replacen("</string>", "</date>", 1));
    }
    whole
}

/// The path a `file:` URL or a plain path names, with symlinks resolved.
fn real(path: &str) -> PathBuf {
    let path = url::Url::parse(path)
        .ok()
        .and_then(|u| u.to_file_path().ok())
        .unwrap_or_else(|| path.into());
    fs::canonicalize(&path).unwrap_or(path)
}

/// `apps` as they lie with regard to `home`, the simulator's directory,
/// whose disk holds the bundles in `on_disk`.
fn contained(apps: &BTreeMap<String, App>, home: &Path, on_disk: &[PathBuf]) -> Containment {
    let mut found = Containment::default();
    let mut listed = HashSet::new();
    for (bundle, app) in apps {
        // Apps of the system run from the runtime, which no device writes.
        let own = (app.application_type != "System")
            .then_some(app.path.as_deref())
            .flatten();
        let places = own
            .into_iter()
            .chain(app.data_container.as_deref())
            .chain(app.group_containers.values().filter_map(Value::as_str));
        for place in places {
            let place = real(place);
            if !place.starts_with(home) {
                found
                    .outside
                    .push((bundle.clone(), place.display().to_string()));
            }
        }
        listed.extend(own.map(real));
    }
    found.unlisted = on_disk.iter().filter(|b| !listed.contains(*b)).count();
    found
}

/// Whether `simctl` failed to open a URL because no app takes its scheme.
fn is_unclaimed(why: &str) -> bool {
    why.contains("LSApplicationWorkspaceErrorDomain") && why.contains("code=115")
}

/// The bundles of the apps installed on the simulator at `home`.
fn bundles(home: &Path) -> Vec<PathBuf> {
    let entries = |dir: &Path| {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|e| e.path()).collect::<Vec<_>>()
    };
    entries(&home.join("data/Containers/Bundle/Application"))
        .iter()
        .flat_map(|dir| entries(dir))
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .collect()
}

/// Whether `text` is a simulator's ID, and so safe to delete a directory by.
pub(super) fn is_id(text: &str) -> bool {
    text.len() == 36
        && (text.bytes().enumerate()).all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// The user's folder of macOS's crash reports, where it writes them whatever
/// `HOME` says.
pub(super) fn own_reports() -> Option<PathBuf> {
    #[cfg(unix)]
    return chasm_core::os::account_home()
        .map(|home| home.join(chasm_core::crash::MACOS_REPORTS_DIR));
    #[cfg(not(unix))]
    None
}

/// Where the simulator `udid` writes its logs.
fn logs(udid: &str) -> Option<PathBuf> {
    let home = chasm_core::os::home_dir()?;
    Some(home.join("Library/Logs/CoreSimulator").join(udid))
}

/// The simulator whose `launchd_sim` was started with `args`.
fn booted_by(args: &[String]) -> Option<String> {
    if !Path::new(args.first()?).ends_with("launchd_sim") {
        return None;
    }
    let plist = Path::new(args.get(1)?);
    let data = plist.ancestors().find(|p| p.ends_with("data"))?;
    Some(data.parent()?.file_name()?.to_str()?.to_owned())
}

/// Whether a `simctl` started with `args` copies a simulator in `set`.
fn copies_in(args: &[String], set: &Path) -> bool {
    let after = args.iter().skip_while(|a| *a != "--set").skip(1);
    let mut after = after.map(String::as_str);
    after.next().is_some_and(|s| Path::new(s) == set) && after.next() == Some("clone")
}

/// The booted simulators by their ID, with their `launchd_sim`.
fn launchds(all: &[Proc]) -> Result<Vec<(String, Proc)>, DriverError> {
    let mut args = chasm_run::sample::ArgsReader::new().map_err(failed)?;
    Ok((all.iter())
        .filter(|p| !p.zombie && p.name == "launchd_sim")
        .filter_map(|p| Some((booted_by(&args.args(p.pid)?)?, p.clone())))
        .collect())
}

/// The processes of a booted simulator, its `launchd_sim` first.
#[cfg_attr(not(unix), allow(dead_code))]
fn processes_of(udid: &str) -> Result<Vec<i32>, DriverError> {
    let all = chasm_run::sample::processes().map_err(failed)?;
    let launchd = launchds(&all)?.into_iter().find(|(id, _)| id == udid);
    let (_, launchd) = launchd.ok_or_else(|| failed("the simulator isn't booted"))?;
    let below = chasm_run::procs::descendants(launchd.pid).map_err(failed)?;
    Ok(std::iter::once(launchd.pid)
        .chain(below.iter().map(|p| p.pid))
        .collect())
}

/// Whether the report `name` is of a crash of the simulators' service.
fn is_service_crash(name: &str) -> bool {
    (name.starts_with("SimLaunchHost") || name.starts_with("com.apple.CoreSimulator"))
        && name.ends_with(".ips")
}

/// Where Chasm's device set is, given the channel's `data` directory.
///
/// Next to it in `~/Library/Developer` if the path has a space, as the one
/// in `Application Support` does: a process of iOS percent-encodes the path
/// of its device, and would leave files in a directory
/// `Application%20Support` that nobody deletes.
pub(crate) fn device_set(data: &Path) -> PathBuf {
    let library = data.ancestors().nth(3);
    match (library, data.file_name()) {
        (Some(library), Some(channel)) if data.to_string_lossy().contains(' ') => library
            .join("Developer/Chasm")
            .join(channel)
            .join("Devices"),
        _ => data.join("device-set"),
    }
}

fn bundle_id(app: &Path) -> Result<String, DriverError> {
    let mut cmd = Command::new("/usr/bin/plutil");
    cmd.args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(app.join("Info.plist"));
    let id = finish(cmd, "read the app's Info.plist", LIMIT, None)
        .map_err(|_| DriverError::Failed(format!("{} isn't an app bundle", app.display())))?;
    Ok(String::from_utf8_lossy(&id).trim().to_owned())
}

#[derive(Deserialize)]
struct Devices {
    devices: BTreeMap<String, Vec<Device>>,
}

#[derive(Deserialize)]
struct Device {
    udid: String,
    name: String,
    state: String,
}

#[derive(Deserialize)]
struct Runtimes {
    runtimes: Vec<ListedRuntime>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedRuntime {
    name: String,
    identifier: String,
    version: String,
    #[serde(default)]
    platform: String,
    is_available: bool,
    #[serde(default)]
    supported_device_types: Vec<ListedModel>,
}

#[derive(Deserialize)]
struct ListedModel {
    name: String,
    identifier: String,
}

fn runtimes_in(json: &[u8]) -> Result<Vec<Runtime>, DriverError> {
    let mut listed: Runtimes = serde_json::from_slice(json).map_err(failed)?;
    listed
        .runtimes
        .retain(|r| r.is_available && r.platform == "iOS");
    let version = |r: &ListedRuntime| -> Vec<u32> {
        r.version
            .split('.')
            .map(|n| n.parse().unwrap_or(0))
            .collect()
    };
    listed.runtimes.sort_by_key(version);
    let kind = |name, id| Kind { name, id };
    Ok((listed.runtimes.into_iter())
        .map(|r| Runtime {
            system: kind(r.name, r.identifier),
            models: (r.supported_device_types.into_iter())
                .map(|m| kind(m.name, m.identifier))
                .collect(),
        })
        .collect())
}

struct Resetting<'a> {
    sims: &'a Simctl,
    udid: &'a str,
}

impl Steps for Resetting<'_> {
    fn copy(&self, app: &Path, to: &Path) -> Result<(), DriverError> {
        let mut cp = Command::new("/bin/cp");
        cp.arg("-Rc").arg(app).arg(to);
        finish(cp, "copy the app", LIMIT, None).map(drop)
    }

    fn uninstall(&self, bundle: &str) -> Result<(), DriverError> {
        (self.sims)
            .run("uninstall the app", ["uninstall", self.udid, bundle])
            .map(drop)
    }

    fn install(&self, app: &Path) -> Result<(), DriverError> {
        self.sims.install(self.udid, app).map(drop)
    }
}

impl DeviceDriver for Simctl {
    fn platform(&self) -> DevicePlatform {
        DevicePlatform::Ios
    }
    fn backend(&self, udid: &str) -> Result<BackendIntent, DriverError> {
        Ok(BackendIntent::IosSimulator {
            udid: udid.to_owned(),
            device_set: Some(self.set.clone()),
        })
    }

    fn set(&self) -> &Path {
        &self.set
    }

    fn runtimes(&self) -> Result<Vec<Runtime>, DriverError> {
        runtimes_in(&self.run("list the systems", ["list", "-j", "runtimes"])?)
    }

    fn list(&self) -> Result<Vec<Sim>, DriverError> {
        let listed = self.run("list the simulators", ["list", "-j", "devices"])?;
        let listed: Devices = serde_json::from_slice(&listed).map_err(failed)?;
        Ok((listed.devices.into_values().flatten())
            .map(|d| Sim {
                udid: d.udid,
                name: d.name,
                power: match d.state.as_str() {
                    "Shutdown" => Power::Off,
                    "Booted" => Power::On,
                    _ => Power::Changing,
                },
            })
            .collect())
    }

    /// Each booted simulator has a `launchd_sim`, which names its
    /// directory. `simctl list` would tell of one set only.
    fn booted(&self) -> Result<HashMap<String, u64>, DriverError> {
        let all = chasm_run::sample::processes().map_err(failed)?;
        let launchds = launchds(&all)?;
        Ok((launchds.into_iter())
            .map(|(id, p)| (id, p.start_us))
            .collect())
    }

    fn service_crashed_since(&self, time: SystemTime) -> bool {
        // The service's launcher runs as root, so its reports go to the
        // machine's directory; those of what runs as the user to theirs.
        let own = own_reports();
        let shared = PathBuf::from("/Library/Logs/DiagnosticReports");
        own.into_iter()
            .chain([shared])
            .filter_map(|dir| fs::read_dir(dir).ok())
            .flatten()
            .flatten()
            .any(|e| {
                let name = e.file_name();
                is_service_crash(&name.to_string_lossy())
                    && (e.metadata().and_then(|m| m.modified())).is_ok_and(|at| at >= time)
            })
    }

    fn create(&self, name: &str, model: &str, system: &str) -> Result<String, DriverError> {
        let udid = self.run("be made", ["create", name, model, system])?;
        Ok(String::from_utf8_lossy(&udid).trim().to_owned())
    }

    fn clone_of(&self, udid: &str, name: &str) -> Result<String, DriverError> {
        self.seal(udid, false)?;
        let clone = self.run("be cloned", ["clone", udid, name]);
        self.seal(udid, true)?;
        let udid = clone?;
        Ok(String::from_utf8_lossy(&udid).trim().to_owned())
    }

    /// The system's service copies, and goes on if `simctl` is killed. It
    /// writes the `device.plist` last.
    fn is_copying(&self) -> bool {
        let dirs = fs::read_dir(&self.set).into_iter().flatten().flatten();
        let half = (dirs.map(|d| d.path())).any(|home| {
            let id = home.file_name().and_then(|n| n.to_str()).is_some_and(is_id);
            id && !home.join("device.plist").exists()
        });
        half || self.is_asked_to_copy().unwrap_or(false)
    }

    fn boot(&self, udid: &str, limit: Duration, watch: &dyn Watch) -> Result<(), DriverError> {
        let mut cmd = self.command();
        cmd.args(["bootstatus", udid, "-b"]);
        finish(cmd, "boot", limit, Some(watch)).map(drop)
    }

    fn shutdown(&self, udid: &str) -> Result<(), DriverError> {
        match self.run("shut down", ["shutdown", udid]) {
            Err(DriverError::Failed(e)) if e.contains("current state: Shutdown") => Ok(()),
            result => result.map(drop),
        }
    }

    fn delete(&self, udid: &str) -> Result<(), DriverError> {
        self.seal(udid, false)?;
        self.run("be deleted", ["delete", udid])?;
        // What the host keeps for it stays behind.
        let logs = logs(udid).filter(|_| is_id(udid));
        if is_id(udid)
            && let Err(e) = Kept::new(&self.set, udid).forget_all()
        {
            eprintln!("chasmd: cannot delete the apps kept for {udid}: {e}");
        }
        for dir in logs.into_iter().chain([slim::launchd_dir(udid)]) {
            match fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    eprintln!("chasmd: cannot delete {}: {e}", dir.display());
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn detach(&self, udid: &str, from: &str) -> Result<(), DriverError> {
        detach::detach(&self.device(udid), from)
            .map_err(|e| failed(format!("the copy can't be made independent: {e}")))
    }

    #[cfg(not(unix))]
    fn detach(&self, _: &str, _: &str) -> Result<(), DriverError> {
        Err(failed("there are no simulators here"))
    }

    fn configure(&self, udid: &str) -> Result<(), DriverError> {
        let keyboard = "com.apple.keyboard.preferences";
        for (domain, key, value) in [
            (keyboard, "DidShowContinuousPathIntroduction", "true"),
            (keyboard, "DidShowGestureKeyboardIntroduction", "true"),
            // Or iOS asks whether to save the password, over the app and
            // some time after a sign-in.
            ("com.apple.WebUI", "AutoFillPasswords", "false"),
        ] {
            self.run(
                "be set up",
                [
                    "spawn", udid, "defaults", "write", domain, key, "-bool", value,
                ],
            )?;
        }
        Ok(())
    }

    fn remove_widgets(&self, udid: &str) -> Result<(), DriverError> {
        let home = self.device(udid).join("data/Library/SpringBoard");
        // The second is what the first is made from where it has to be.
        for name in ["IconState.plist", "DesiredIconState.plist"] {
            let path = home.join(name);
            let old = match fs::read(&path) {
                Ok(old) => old,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(failed(e)),
            };
            let icons = without_widgets(&old)?;
            let mut new = tempfile::NamedTempFile::new_in(&home).map_err(failed)?;
            io::Write::write_all(&mut new, &icons).map_err(failed)?;
            new.persist(&path).map_err(failed)?;
        }
        Ok(())
    }

    fn containment(&self, udid: &str) -> Result<Containment, DriverError> {
        let home = fs::canonicalize(self.device(udid)).map_err(failed)?;
        // The disk first: what is installed meanwhile is then listed.
        let on_disk = bundles(&home);
        let mut found = contained(&self.listed_apps(udid)?, &home, &on_disk);
        found.strays = self.strays(udid)?;
        Ok(found)
    }

    fn set_services(&self, udid: &str, profile: &Profile) -> Result<(), DriverError> {
        let dir = slim::launchd_dir(udid);
        let old = match fs::read(dir.join(slim::OVERRIDES)) {
            Ok(old) => {
                let json = converted(&old, "json", "read which services it has")?;
                serde_json::from_slice(&json).map_err(failed)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(failed(e)),
        };
        slim::write(&dir, old, profile)
            .map_err(|e| failed(format!("cannot choose its services: {e}")))
    }

    fn memory(&self, udid: &str) -> Result<u64, DriverError> {
        let pids = processes_of(udid)?;
        let mut top = Command::new("/usr/bin/top");
        top.args(["-l", "1", "-stats", "pid,mem,cmprs"]);
        let top = finish(top, "tell its memory", LIMIT, None)?;
        let ratio = chasm_run::sample::compression_ratio().unwrap_or(1.0);
        Ok(memory::taken(&String::from_utf8_lossy(&top), &pids, ratio))
    }

    fn install(&self, udid: &str, app: &Path) -> Result<String, DriverError> {
        let id = bundle_id(app)?;
        let mut cmd = self.command();
        cmd.args(["install", udid]).arg(app);
        finish(cmd, "install the app", LIMIT, None)?;
        // What was kept of it is older.
        let _ = Kept::new(&self.set, udid).forget(&id);
        Ok(id)
    }

    fn launch(
        &self,
        udid: &str,
        bundle: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        output: Option<&AppOutput>,
    ) -> Result<u32, DriverError> {
        let mut cmd = self.command();
        cmd.args(["launch", "--terminate-running-process"]);
        if let Some(AppOutput { stdout, stderr }) = output {
            cmd.arg(format!("--stdout={stdout}"));
            cmd.arg(format!("--stderr={stderr}"));
        }
        cmd.args([udid, bundle]);
        cmd.args(args);
        // simctl passes these on without the prefix.
        cmd.envs(env.iter().map(|(k, v)| (format!("SIMCTL_CHILD_{k}"), v)));
        let out = finish(cmd, "launch the app", LIMIT, None)?;
        let out = String::from_utf8_lossy(&out);
        (out.trim().rsplit(' ').next())
            .and_then(|pid| pid.parse().ok())
            .ok_or_else(|| DriverError::Failed(format!("the app has no pid: {out}")))
    }

    fn apps(&self, udid: &str) -> Vec<String> {
        let mut apps: Vec<_> = (bundles(&self.device(udid)).iter())
            .filter_map(|app| bundle_id(app).ok())
            .collect();
        apps.sort();
        apps
    }

    fn app(&self, udid: &str, bundle: &str) -> Option<PathBuf> {
        let mut apps = bundles(&self.device(udid)).into_iter();
        apps.find(|app| bundle_id(app).is_ok_and(|id| id == bundle))
    }

    fn pid(&self, udid: &str, bundle: &str) -> Option<u32> {
        // Processes tell their path without links.
        let app = fs::canonicalize(self.app(udid, bundle)?).ok()?;
        let mut args = chasm_run::sample::ArgsReader::new().ok()?;
        let all = chasm_run::sample::processes().ok()?;
        let mut is_app = |p: &&Proc| {
            let program = args.args(p.pid).and_then(|a| a.into_iter().next());
            // Its extensions are further inside.
            let program = program.and_then(|p| fs::canonicalize(p).ok());
            !p.zombie && program.is_some_and(|p| p.parent() == Some(&app))
        };
        let found = all
            .iter()
            .filter(|p| is_app(p))
            .max_by_key(|p| p.start_us)?;
        u32::try_from(found.pid).ok()
    }

    fn name(&self, udid: &str) -> Option<String> {
        let mut cmd = Command::new("/usr/bin/plutil");
        cmd.args(["-extract", "name", "raw", "-o", "-"])
            .arg(self.device(udid).join("device.plist"));
        let name = finish(cmd, "read its name", LIMIT, None).ok()?;
        Some(String::from_utf8_lossy(&name).trim().to_owned())
    }

    fn open_url(&self, udid: &str, url: &str) -> Result<(), DriverError> {
        // A URL has a scheme, so it can't be taken for an option.
        if url::Url::parse(url).is_err() {
            return Err(DriverError::Failed(
                "that isn't a URL with a scheme, such as https: or the app's own".to_owned(),
            ));
        }
        let opened = self.run("open the URL", ["openurl", udid, url]);
        opened.map(drop).map_err(|e| match e {
            DriverError::Failed(why) if is_unclaimed(&why) => {
                let scheme = url.split(':').next().unwrap_or_default();
                DriverError::Failed(format!("no app on the device opens `{scheme}:` links"))
            }
            e => e,
        })
    }

    /// Uninstalls and installs it: only the system can take an app's data,
    /// its settings held in memory and its shared data away together.
    fn reset_app(&self, udid: &str, bundle: &str) -> Result<(), DriverError> {
        let apps = self.listed_apps(udid)?;
        let app = (apps.get(bundle)).filter(|a| a.application_type != "System");
        let path = app.and_then(|a| a.path.as_deref()).map(real);
        let steps = Resetting { sims: self, udid };
        Kept::new(&self.set, udid).reset(bundle, path.as_deref(), &steps)
    }

    fn put_back(&self, udid: &str) {
        let kept = Kept::new(&self.set, udid).all();
        if kept.is_empty() {
            return;
        }
        let there = bundles(&self.device(udid));
        let there: Vec<_> = there.iter().filter_map(|a| bundle_id(a).ok()).collect();
        for (bundle, app) in kept {
            if !there.contains(&bundle)
                && let Err(e) = self.install(udid, &app)
            {
                eprintln!("chasmd: cannot put {bundle} back on {udid}: {e:?}");
            }
        }
    }
}
impl super::sim::Host for Simctl {
    #[cfg(unix)]
    fn free_bytes(&self) -> Option<u64> {
        let dir = self.set.ancestors().find(|p| p.exists())?;
        let stat = rustix::fs::statvfs(dir).ok()?;
        Some(stat.f_bavail * stat.f_frsize)
    }

    #[cfg(not(unix))]
    fn free_bytes(&self) -> Option<u64> {
        None
    }

    fn pressure(&self) -> Option<chasm_run::sample::Pressure> {
        chasm_run::sample::memory_pressure()
    }

    fn room(&self) -> Option<Room> {
        Some(Room {
            total: chasm_run::sample::memory_size()?,
            used: chasm_run::sample::memory_used()?,
        })
    }

    fn host(&self) -> String {
        let version = self.host.get_or_init(|| {
            let mut cmd = Command::new("/usr/bin/sw_vers");
            cmd.arg("-productVersion");
            let version = finish(cmd, "tell its version", LIMIT, None).unwrap_or_default();
            String::from_utf8_lossy(&version).trim().to_owned()
        });
        version.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_set_has_no_space_in_its_path() {
        let set = |data: &str| device_set(Path::new(data));
        assert_eq!(
            set("/Users/x/Library/Application Support/chasm/stable"),
            Path::new("/Users/x/Library/Developer/Chasm/stable/Devices")
        );
        assert_eq!(
            set("/home/x/.local/share/chasm/stable"),
            Path::new("/home/x/.local/share/chasm/stable/device-set")
        );
    }

    #[test]
    fn a_home_screen_keeps_its_apps_and_folders_without_widgets() {
        let widget = serde_json::json!({"elementType": "widget", "iconType": "custom"});
        let stack = serde_json::json!({"elements": [widget], "iconType": "custom"});
        let folder = serde_json::json!({"listType": "folder", "iconLists": [["b"]]});
        let mut icons = serde_json::json!({
            "buttonBar": ["a"],
            "iconLists": [[widget, stack, "c"], [folder]],
            "today": {"iconLists": [[widget]]},
        });
        drop_widgets(&mut icons);
        let left = serde_json::json!({
            "buttonBar": ["a"],
            "iconLists": [["c"], [folder]],
            "today": {"iconLists": [[]]},
        });
        assert_eq!(icons, left);
    }

    #[test]
    fn dates_outlive_json() {
        let xml = "<dict><key>made</key><date>2026-12-24T09:41:00Z</date>\
                   <key>name</key><string>&lt;date&gt;</string></dict>";
        let texts = dates_as_texts(xml);
        assert!(texts.contains("<string>chasm-date:2026-12-24T09:41:00Z</string>"));
        assert_eq!(texts_as_dates(&texts), xml);
    }

    #[test]
    fn a_copy_that_goes_on_is_told_by_its_simctl() {
        let args = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let set = Path::new("/x/Devices");
        let is = |line| copies_in(&args(line), set);
        assert!(is("/bin/simctl --set /x/Devices clone A Chasm 01"));
        assert!(!is("/bin/simctl --set /x/Devices boot clone"));
        assert!(!is("/bin/simctl --set /y/Devices clone A B"));
        assert!(!is("/bin/simctl clone A B"));
    }

    #[test]
    fn a_half_made_copy_is_seen_on_the_disk() {
        let set = tempfile::tempdir().unwrap();
        let sims = Simctl::new(set.path().to_owned());
        let home = set.path().join("9A09A748-1872-4FB0-96AE-35368AA32DC4");
        fs::create_dir(set.path().join("other")).unwrap();
        fs::create_dir(&home).unwrap();
        assert!(sims.is_copying());
        fs::write(home.join("device.plist"), "").unwrap();
        assert!(!sims.is_copying());
    }

    #[test]
    fn only_a_crash_of_the_service_is_one() {
        assert!(is_service_crash(
            "SimLaunchHost.arm64-2026-12-23-223828.ips"
        ));
        // A report of high use, not a crash.
        assert!(!is_service_crash(
            "com.apple.CoreSimulator.CoreSimulatorService_2026-12-23-215123_Mac.diag"
        ));
        assert!(!is_service_crash("Simulator-2026-12-23-223828.ips"));
    }

    fn app(kind: &str, path: &str, data: Option<&str>, group: Option<&str>) -> App {
        App {
            application_type: kind.into(),
            path: Some(path.into()),
            data_container: data.map(Into::into),
            group_containers: group
                .map(|g| ("group.a".to_owned(), Value::String(g.into())))
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn an_app_that_reaches_outside_its_simulator_is_found() {
        let home = Path::new("/no such/set/CLONE");
        let own = "/no such/set/CLONE/data/Containers/Bundle/Application/1/A.app";
        let good = app(
            "User",
            own,
            Some("file:///no%20such/set/CLONE/data/Containers/Data/Application/2/"),
            Some("file:///no%20such/set/CLONE/data/Containers/Shared/AppGroup/3/"),
        );
        let system = app("System", "/runtime/Reminders.app", None, None);
        let apps = BTreeMap::from([("a".to_owned(), good), ("s".to_owned(), system)]);
        let on_disk = [PathBuf::from(own)];
        assert_eq!(contained(&apps, home, &on_disk), Containment::default());

        for (bundle, data, group) in [
            ("/no such/set/BASE/A.app", None, None),
            (own, Some("file:///no%20such/set/BASE/data/"), None),
            (own, None, Some("file:///no%20such/set/BASE/data/")),
            // A name that merely starts the same.
            (own, Some("/no such/set/CLONE-2/data"), None),
        ] {
            let apps = BTreeMap::from([("a".to_owned(), app("User", bundle, data, group))]);
            let found = contained(&apps, home, &[]);
            assert_eq!(found.outside.len(), 1, "{bundle} {data:?} {group:?}");
        }
        // A system app's data is the device's own as well.
        let system = app(
            "System",
            "/runtime/R.app",
            Some("/no such/set/BASE/d"),
            None,
        );
        let apps = BTreeMap::from([("s".to_owned(), system)]);
        assert_eq!(contained(&apps, home, &[]).outside.len(), 1);
    }

    #[test]
    fn an_app_the_system_has_yet_to_list_is_counted() {
        let on_disk = [PathBuf::from("/set/CLONE/data/Containers/A.app")];
        let found = contained(&BTreeMap::new(), Path::new("/set/CLONE"), &on_disk);
        assert_eq!(found.unlisted, 1);
    }

    #[test]
    fn a_booted_simulator_is_known_by_its_launchd() {
        let args = |plist: &str| vec!["launchd_sim".to_owned(), plist.to_owned()];
        let booted = "/Users/u/Library/Application Support/chasm/stable/device-set/\
                      AB-1/data/var/run/launchd_bootstrap.plist";
        assert_eq!(booted_by(&args(booted)).as_deref(), Some("AB-1"));
        assert_eq!(booted_by(&args("/tmp/launchd_bootstrap.plist")), None);
        assert_eq!(booted_by(&["zsh".to_owned(), booted.to_owned()]), None);
        assert_eq!(booted_by(&[]), None);
    }

    #[test]
    fn what_simctl_fails_with_is_told_apart() {
        let full = "An error was encountered processing the command (domain=NSPOSIXErrorDomain, \
                    code=28):\nNo space left on device";
        assert_eq!(classify(full, "be cloned"), DriverError::DiskFull);
        assert_eq!(classify("Invalid device: AB-1", "boot"), DriverError::Gone);
        let other = "An error was encountered processing the command (domain=X, code=405):\n\
                     Unable to clone a device in current state: Booted\n";
        assert_eq!(
            classify(other, "be cloned"),
            DriverError::Failed(
                "the simulator couldn't be cloned: \
                 Unable to clone a device in current state: Booted"
                    .into()
            )
        );
    }

    #[test]
    fn only_a_whole_id_is_one() {
        assert!(is_id("86385C2E-957D-477B-A749-391079DFB109"));
        for text in [
            "",
            ".",
            "86385C2E-957D-477B-A749-391079DFB10",
            "../../../../../../../../../../../../x",
        ] {
            assert!(!is_id(text), "{text:?}");
        }
    }

    /// On a real simulator, which it makes and deletes. Run it with the
    /// system's version in `CHASM_LIVE_IOS` and an app bundle that writes
    /// where it can in `CHASM_LIVE_APP`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "boots real simulators"]
    fn live_a_detached_clone_leaves_its_base_alone() {
        struct Quiet;
        impl Watch for Quiet {
            fn stopped(&self) -> bool {
                false
            }
            fn says(&self, _: &str) {}
        }
        struct Made<'a>(&'a Simctl, String);
        impl Drop for Made<'_> {
            fn drop(&mut self) {
                let _ = self.0.shutdown(&self.1);
                let _ = self.0.delete(&self.1);
            }
        }
        fn files(home: &Path) -> BTreeMap<PathBuf, (u64, SystemTime)> {
            let mut found = BTreeMap::new();
            let mut dirs = vec![home.to_owned()];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir).unwrap().flatten() {
                    let about = entry.metadata().unwrap();
                    if about.is_dir() {
                        dirs.push(entry.path());
                    }
                    found.insert(entry.path(), (about.len(), about.modified().unwrap()));
                }
            }
            found
        }
        let ios = std::env::var("CHASM_LIVE_IOS").expect("such as 27.3");
        let app = PathBuf::from(std::env::var("CHASM_LIVE_APP").expect("an app bundle"));
        let limit = Duration::from_secs(900);
        let dir = tempfile::tempdir_in("/private/var/tmp").unwrap();
        let sims = Simctl::new(dir.path().join("set"));
        let system = format!(
            "com.apple.CoreSimulator.SimRuntime.iOS-{}",
            ios.replace('.', "-")
        );
        let model = "com.apple.CoreSimulator.SimDeviceType.iPhone-17";
        let name = |what: &str| format!("Chasm live test {what}");
        let base = Made(&sims, sims.create(&name("base"), model, &system).unwrap());
        sims.boot(&base.1, limit, &Quiet).unwrap();
        sims.configure(&base.1).unwrap();
        let bundle = sims.install(&base.1, &app).unwrap();
        sims.shutdown(&base.1).unwrap();

        // Open, so that detaching alone has to keep the clone away.
        let open = || detach::seal(&sims.device(&base.1), false).unwrap();
        let logs = logs(&base.1).unwrap();
        let all = || (files(&sims.device(&base.1)), files(&logs));

        let plain = Made(&sims, sims.clone_of(&base.1, &name("plain")).unwrap());
        assert!(fs::read_dir(sims.device(&base.1).join("data")).is_err());
        sims.boot(&plain.1, limit, &Quiet).unwrap();
        let found = sims.containment(&plain.1).unwrap();
        eprintln!("a plain clone: {found:#?}");
        assert!(!found.strays.is_empty() && !found.outside.is_empty());
        drop(plain);

        let clone = Made(&sims, sims.clone_of(&base.1, &name("clone")).unwrap());
        open();
        let begun = Instant::now();
        sims.detach(&clone.1, &base.1).unwrap();
        eprintln!("detached in {:?}", begun.elapsed());
        let before = all();
        let begun = Instant::now();
        sims.boot(&clone.1, limit, &Quiet).unwrap();
        eprintln!("booted in {:?}", begun.elapsed());
        let begun = Instant::now();
        let found = sims.containment(&clone.1).unwrap();
        eprintln!("checked in {:?}", begun.elapsed());
        assert_eq!((&found.outside[..], &found.strays[..]), (&[][..], &[][..]));
        sims.launch(&clone.1, &bundle, &[], &BTreeMap::new(), None)
            .unwrap();
        for url in ["https://example.com", "App-prefs:", "photos-redirect://"] {
            let _ = sims.run("open a page", ["openurl", &clone.1, url]);
            std::thread::sleep(Duration::from_secs(3));
        }
        let found = sims.containment(&clone.1).unwrap();
        assert_eq!((&found.outside[..], &found.strays[..]), (&[][..], &[][..]));
        assert!(before == all(), "the base changed");
    }
}
