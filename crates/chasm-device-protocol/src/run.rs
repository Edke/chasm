//! The directory of a device run, and how runs end and are deleted.
//!
//! A *run* is one stretch of use of a device: everything from its start to
//! its end is in the directory `<data>/devices/<device>/runs/<run>/`.
//!
//! | File | Written by | Content |
//! | --- | --- | --- |
//! | `shim.lock` | shim | Empty; locked by the shim for its whole life |
//! | `intent.json` | chasmd | [`Intent`]: what to serve |
//! | `shim.json` | shim | [`ShimInfo`]: which process serves it |
//! | `exit.json` | shim, or [`end_dead`] | [`Ended`], once the run is over |
//! | `shim.log` | shim | The shim's own diagnostics |
//! | `journal/` | shim | The [`crate::journal`] |
//! | `media/` | shim | Videos and screenshots the journal names |
//!
//! Unlike an agent's run, a device's survives its shim: the device keeps
//! running without it, so another shim may take the run up while `exit.json`
//! is missing and the machine hasn't restarted. The lock says whether one is
//! serving it now.
//!
//! Everything in the directory is readable only by the user. Deleting it
//! deletes all there is of the run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chasm_core::channel::{ChannelError, ChannelPaths};
use chasm_run::session_dir::{self, SessionLock};
use serde::{Deserialize, Serialize};

pub use chasm_run::session_dir::{INTENT, LOCK, SHIM_LOG};

pub const DEVICES_DIR: &str = "devices";
pub const RUNS_DIR: &str = "runs";
pub const JOURNAL_DIR: &str = "journal";
pub const MEDIA_DIR: &str = "media";
pub const SHIM: &str = "shim.json";
pub const EXIT: &str = "exit.json";
/// Starts the name of a run directory that is being deleted.
const DELETED: &str = ".deleted-";

/// What a shim serves. chasmd writes it before starting the shim.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    /// Names the device among Chasm's.
    pub device_id: String,
    /// Unique per run of the device.
    pub run_id: String,
    pub channel: String,
    pub backend: BackendIntent,
    #[serde(default)]
    pub limits: Limits,
    /// How long the user keeps control while no viewer shows the device.
    #[serde(default = "user_away_ms")]
    pub user_away_ms: u64,
    /// The device was off until just before the run, so nothing that was
    /// entered earlier is on its screen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh: bool,
    /// Every shim of the run starts with the device locked, until chasmd says
    /// otherwise. See [`crate::Request::Lock`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// Whose device it is, for finding the run once the device is gone.
    #[serde(default)]
    pub about: About,
}

/// What a run is of.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct About {
    /// The path of the worktree that had the device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Such as `iPhone 17`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Such as `iOS 27.3`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub system: String,
    /// When the run began, in milliseconds since the Unix epoch.
    #[serde(skip_serializing_if = "crate::is_default")]
    pub since_ms: u64,
}

/// Long enough to look at another chat or to restart the app.
pub fn user_away_ms() -> u64 {
    30_000
}

/// What kind of device it is, and what its backend needs to find it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BackendIntent {
    /// A device that follows the script in this file, for tests and demos.
    Fake { script: PathBuf },
    IosSimulator {
        udid: String,
        /// The device set it is in, if not the default one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_set: Option<PathBuf>,
    },
    /// Revalidate the process birth time, AVD and listeners before use.
    /// Read credentials only from the private discovery file in launch_home.
    AndroidEmulator {
        avd_name: String,
        avd_dir: PathBuf,
        avd_home: PathBuf,
        sdk_root: PathBuf,
        adb_serial: String,
        /// Private ADB server port, distinct from the emulator's port.adb.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adb_port: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adb_server_pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adb_server_start_us: Option<u64>,
        grpc_port: u16,
        pid: u32,
        /// Process start time in microseconds since the Unix epoch.
        start_us: u64,
        launch_home: PathBuf,
    },
}

/// How much of a run is kept. The oldest goes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// The journal's records.
    pub journal_bytes: u64,
    /// Videos and screenshots, which have a cap of their own so that long
    /// scrolling doesn't cost the record of what happened.
    pub media_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            journal_bytes: 64 << 20,
            media_bytes: 1 << 30,
        }
    }
}

/// The process that serves a run, for telling it from a later one with the
/// same pid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShimInfo {
    pub pid: i32,
    /// Its start time in microseconds since the Unix epoch, as the kernel
    /// reports it.
    pub start_us: u64,
    pub boot_uuid: String,
    pub build_id: String,
    /// How many shims have served the run, this one included.
    pub instance: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ended {
    pub cause: EndCause,
    /// Milliseconds since the Unix epoch.
    pub wall_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndCause {
    /// The shim ended the run and said so in the journal.
    Finished,
    /// The run was given up after its shim died.
    Abandoned,
}

/// `<data>/devices/<device>/runs/`. IDs become names of directories, so
/// one that isn't a plain name is refused.
pub fn runs_dir(paths: &ChannelPaths, device_id: &str) -> io::Result<PathBuf> {
    let devices = paths.data_dir.join(DEVICES_DIR);
    Ok(devices.join(plain(device_id)?).join(RUNS_DIR))
}

pub fn run_dir(paths: &ChannelPaths, device_id: &str, run_id: &str) -> io::Result<PathBuf> {
    Ok(runs_dir(paths, device_id)?.join(plain(run_id)?))
}

fn plain(id: &str) -> io::Result<&str> {
    let plain = !id.is_empty()
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    plain.then_some(id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{id:?} can't name a directory"),
        )
    })
}

/// The socket of the shim serving a run. Only the holder of the run's lock
/// binds it.
pub fn socket_path(
    paths: &ChannelPaths,
    device_id: &str,
    run_id: &str,
) -> Result<PathBuf, ChannelError> {
    // The prefix keeps it apart from the sockets of agents' shims, whose
    // names come from a session's and a run's ID.
    paths.shim_socket_path(&format!("device/{device_id}"), run_id)
}

/// Makes a run's directory with its intent, for a shim to be started on.
pub fn create(paths: &ChannelPaths, intent: &Intent) -> io::Result<PathBuf> {
    let dir = run_dir(paths, &intent.device_id, &intent.run_id)?;
    let parent = dir.parent().expect("a run directory has a parent");
    chasm_core::os::private_dir()
        .recursive(true)
        .create(parent)?;
    chasm_core::os::private_dir().create(&dir)?;
    session_dir::write_json_atomic(&dir, INTENT, intent)?;
    Ok(dir)
}

/// Whether a run is over, still served, or neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// A shim is serving it. `None` while that shim is still starting.
    Served(Option<ShimInfo>),
    /// No shim is serving it. One may take it up, or [`end_dead`] end it.
    Unserved,
    Ended(Ended),
}

pub fn status(dir: &Path) -> io::Result<Status> {
    if let Some(ended) = session_dir::read_json(dir, EXIT)? {
        return Ok(Status::Ended(ended));
    }
    if SessionLock::try_acquire(dir)?.is_none() {
        return Ok(Status::Served(session_dir::read_json(dir, SHIM)?));
    }
    // The shim may have ended the run between the two looks.
    Ok(session_dir::read_json(dir, EXIT)?.map_or(Status::Unserved, Status::Ended))
}

/// Ends a run no shim is serving, so that none takes it up again. Whether
/// the run is over: `false` if a shim is serving it.
pub fn end_dead(dir: &Path) -> io::Result<bool> {
    let Some(_lock) = SessionLock::try_acquire(dir)? else {
        return Ok(false);
    };
    if session_dir::read_json::<Ended>(dir, EXIT)?.is_none() {
        let ended = Ended {
            cause: EndCause::Abandoned,
            wall_ms: chasm_core::clock::system_ms().max(0) as u64,
        };
        session_dir::write_json_atomic(dir, EXIT, &ended)?;
    }
    Ok(true)
}

/// Which ended runs of a device to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention {
    /// How many, the latest ended first.
    pub runs: usize,
    /// For how long after their end.
    pub age: Duration,
}

/// Deletes the ended runs in `runs` that `retention` doesn't keep, and what
/// an interrupted deletion left. Runs that haven't ended stay, whether or
/// not a shim is serving them. Returns the IDs of the runs deleted.
pub fn prune(runs: &Path, retention: Retention, now_ms: u64) -> io::Result<Vec<String>> {
    let mut ended = Vec::new();
    let entries = match fs::read_dir(runs) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with(DELETED) {
            fs::remove_dir_all(entry.path())?;
        } else if let Ok(Some(end)) = session_dir::read_json::<Ended>(&entry.path(), EXIT) {
            ended.push((end.wall_ms, name));
        }
    }
    ended.sort_unstable_by(|a, b| b.cmp(a));
    let age = retention.age.as_millis() as u64;
    let mut deleted = Vec::new();
    for (i, (wall_ms, name)) in ended.into_iter().enumerate() {
        if (i >= retention.runs || now_ms.saturating_sub(wall_ms) > age)
            && delete(&runs.join(&name))?
        {
            deleted.push(name);
        }
    }
    Ok(deleted)
}

/// A run that is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub device_id: String,
    pub run_id: String,
    pub dir: PathBuf,
    pub about: About,
    /// `None` while a shim may still serve it.
    pub ended: Option<Ended>,
    /// The room it takes.
    pub bytes: u64,
}

/// Every run there is of any device, the latest begun first. One that is
/// being deleted, or can't be read, is left out.
pub fn kept(paths: &ChannelPaths) -> Vec<Kept> {
    let names = |dir: &Path| -> Vec<String> {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        let names = entries.filter_map(|e| e.file_name().into_string().ok());
        names.filter(|n| !n.starts_with('.')).collect()
    };
    let mut kept = Vec::new();
    for device_id in names(&paths.data_dir.join(DEVICES_DIR)) {
        let Ok(runs) = runs_dir(paths, &device_id) else {
            continue;
        };
        for run_id in names(&runs) {
            let dir = runs.join(&run_id);
            let Ok(Some(intent)) = session_dir::read_json::<Intent>(&dir, INTENT) else {
                continue;
            };
            kept.push(Kept {
                device_id: device_id.clone(),
                run_id,
                about: intent.about,
                ended: session_dir::read_json(&dir, EXIT).unwrap_or_default(),
                bytes: size(&dir),
                dir,
            });
        }
    }
    kept.sort_unstable_by(|a, b| (b.about.since_ms, &b.run_id).cmp(&(a.about.since_ms, &a.run_id)));
    kept
}

/// The bytes in the files under `dir`.
fn size(dir: &Path) -> u64 {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|e| match e.metadata() {
            Ok(meta) if meta.is_dir() => size(&e.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Deletes the runs that ended first while all of them take more than
/// `max_bytes`. The latest ended stays, however large.
pub fn make_room(paths: &ChannelPaths, max_bytes: u64) -> io::Result<()> {
    let kept = kept(paths);
    let mut total: u64 = kept.iter().map(|k| k.bytes).sum();
    let mut ended: Vec<_> = kept
        .iter()
        .filter_map(|k| Some((k.ended.as_ref()?.wall_ms, k)))
        .collect();
    ended.sort_unstable_by_key(|(at, k)| (*at, &k.run_id));
    ended.pop();
    for (_, run) in ended {
        if total <= max_bytes {
            break;
        }
        if delete(&run.dir)? {
            total -= run.bytes;
        }
    }
    Ok(())
}

/// Deletes a run with everything in it. Whether it did: `false` if a shim
/// is serving it. The directory loses its name first, so a deletion cut
/// short never leaves part of a run in its place.
pub fn delete(dir: &Path) -> io::Result<bool> {
    // An open file keeps its directory from being renamed on Windows, so
    // the lock is given up first. Once the run has ended no shim takes it.
    if !end_dead(dir)? {
        return Ok(false);
    }
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let doomed = dir.with_file_name(format!("{DELETED}{name}"));
    fs::rename(dir, &doomed)?;
    fs::remove_dir_all(&doomed)?;
    Ok(true)
}
