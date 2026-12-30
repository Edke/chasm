//! Taking up a run, and ending it.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use chasm_core::channel::{Channel, ChannelPaths};
use chasm_device_protocol::journal::Entry;
use chasm_device_protocol::run::{
    self, BackendIntent, EXIT, EndCause, Ended, INTENT, Intent, JOURNAL_DIR, MEDIA_DIR, SHIM,
    ShimInfo,
};
use chasm_run::session_dir::{self, SessionLock};
use chasm_run::{host, procs, sample};

use crate::android::{AndroidDevice, AndroidLaunch};
use crate::backend::{Backend, BackendError, Host, Media};
use crate::fake::FakeDevice;
use crate::journal::{Journal, Origin, RecoverError, Recovered, recover};
use crate::media::MediaStore;
use crate::server::{self, Server};
use crate::shim::Shim;
#[cfg(target_os = "macos")]
use crate::simulator::SimulatorDevice;

const UPKEEP: Duration = Duration::from_secs(1);
/// How long clients get to receive the last of a run.
const CLIENT_GRACE: Duration = Duration::from_secs(2);
/// How long a backend gets to finish its recording.
const STOP_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum StartError {
    Io(&'static str, io::Error),
    /// Another shim serves the run.
    Locked,
    /// The run is over.
    Ended,
    Intent(String),
    Journal(RecoverError),
    Backend(BackendError),
    /// The process or its socket couldn't be set up.
    Host(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Io(what, e) => write!(f, "cannot {what}: {e}"),
            StartError::Locked => f.write_str("another shim serves the run"),
            StartError::Ended => f.write_str("the run has ended"),
            StartError::Intent(e) => write!(f, "{INTENT}: {e}"),
            StartError::Journal(e) => e.fmt(f),
            StartError::Backend(e) => write!(f, "cannot start the device's driver: {e}"),
            StartError::Host(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for StartError {}

fn doing(what: &'static str) -> impl FnOnce(io::Error) -> StartError {
    move |e| StartError::Io(what, e)
}

/// Serves the run in `dir` as this process, until the run ends.
pub fn main(dir: &Path) -> Result<(), StartError> {
    host::detach().map_err(StartError::Host)?;
    run(dir, || host::redirect_stdio(dir).map_err(StartError::Host))
}

/// Serves the run in `dir` until it ends. `locked` is called once this is
/// the run's shim, before anything is written to the directory.
pub fn run(dir: &Path, locked: impl FnOnce() -> Result<(), StartError>) -> Result<(), StartError> {
    let lock = SessionLock::try_acquire(dir)
        .map_err(doing("lock the run"))?
        .ok_or(StartError::Locked)?;
    locked()?;
    let ended = session_dir::read_json::<Ended>(dir, EXIT).map_err(doing("read exit.json"))?;
    if ended.is_some() {
        return Err(StartError::Ended);
    }
    let intent: Intent = session_dir::read_json(dir, INTENT)
        .map_err(|e| StartError::Intent(e.to_string()))?
        .ok_or_else(|| StartError::Intent("missing".to_owned()))?;
    let channel = Channel::parse(&intent.channel).map_err(|e| StartError::Intent(e.to_string()))?;
    let paths = ChannelPaths::for_channel(channel).map_err(|e| StartError::Host(e.to_string()))?;
    let socket_path = run::socket_path(&paths, &intent.device_id, &intent.run_id)
        .map_err(|e| StartError::Host(e.to_string()))?;

    // An earlier shim made it before it reached the device.
    let first = !dir.join(JOURNAL_DIR).exists();
    let backend = backend(dir, &intent, first)?;
    let boot_uuid = procs::boot_session_uuid().map_err(doing("read the boot's ID"))?;
    let journal_dir = dir.join(JOURNAL_DIR);
    chasm_core::os::private_dir()
        .recursive(true)
        .create(&journal_dir)
        .map_err(doing("create the journal"))?;
    let mut recovered = recover(&journal_dir, &boot_uuid, &lock).map_err(StartError::Journal)?;
    let instance = recovered.instances + 1;
    write_shim_info(dir, &boot_uuid, instance)?;
    let shim = Arc::new(open(
        dir,
        &intent,
        boot_uuid,
        instance,
        backend.clone(),
        &mut recovered,
    )?);

    thread::spawn({
        let shim = shim.clone();
        move || shim.reports.clone().serve(|report| shim.handle(report))
    });
    let host = Host {
        reports: shim.reports.clone(),
        media: Media {
            dir: dir.join(MEDIA_DIR),
            // Few enough files that deleting one doesn't cost much history,
            // and that the one in progress is a small part of the cap.
            max_file_bytes: intent.limits.media_bytes / 16,
        },
        secrets: shim.secrets.clone(),
    };
    backend.set_paused(shim.journal.is_paused());
    backend.start(host).map_err(StartError::Backend)?;
    shim.reports.settle();
    thread::spawn({
        let shim = shim.clone();
        move || upkeep(&shim)
    });
    thread::spawn({
        let shim = shim.clone();
        let away = Duration::from_millis(intent.user_away_ms);
        move || shim.end_absences(away)
    });

    let socket = host::bind(&paths, &socket_path).map_err(StartError::Host)?;
    let listener = socket
        .listener
        .try_clone()
        .map_err(doing("share the socket"))?;
    let server = Arc::new(Server {
        shim: shim.clone(),
        intent,
        instance,
        dir: dir.to_owned(),
    });
    thread::spawn(move || server::accept(server, &listener));

    let reason = shim.clients.wait_ended();
    stop(backend);
    shim.record_end(reason);
    let ended = Ended {
        cause: EndCause::Finished,
        wall_ms: chasm_core::clock::system_ms().max(0) as u64,
    };
    session_dir::write_json_atomic(dir, EXIT, &ended).map_err(doing("write exit.json"))?;
    shim.clients.finish(reason, CLIENT_GRACE);
    // The socket goes before the lock, whose next holder binds its own.
    drop(socket);
    drop(lock);
    Ok(())
}

/// `first`: no other shim has served the run.
fn backend(dir: &Path, intent: &Intent, first: bool) -> Result<Arc<dyn Backend>, StartError> {
    match &intent.backend {
        BackendIntent::AndroidEmulator {
            avd_name,
            avd_dir,
            avd_home,
            sdk_root,
            adb_serial,
            adb_port,
            adb_server_pid,
            adb_server_start_us,
            grpc_port,
            pid,
            start_us,
            launch_home,
        } => {
            let launch = AndroidLaunch {
                avd_name: avd_name.clone(),
                avd_dir: avd_dir.clone(),
                avd_home: avd_home.clone(),
                sdk_root: sdk_root.clone(),
                adb_serial: adb_serial.clone(),
                adb_port: *adb_port,
                adb_server_pid: *adb_server_pid,
                adb_server_start_us: *adb_server_start_us,
                grpc_port: *grpc_port,
                pid: *pid,
                start_us: *start_us,
                launch_home: launch_home.clone(),
                run_dir: dir.to_path_buf(),
            };
            let device = AndroidDevice::open(launch, intent.fresh && first, &intent.about)
                .map_err(StartError::Backend)?;
            Ok(Arc::new(device))
        }
        BackendIntent::Fake { script } => {
            let script = std::fs::read(script).map_err(doing("read the script"))?;
            let script =
                serde_json::from_slice(&script).map_err(|e| StartError::Intent(e.to_string()))?;
            Ok(Arc::new(FakeDevice::new(script)))
        }
        #[cfg(target_os = "macos")]
        BackendIntent::IosSimulator { udid, device_set } => {
            let device = SimulatorDevice::open(udid, device_set.clone(), intent.fresh && first);
            Ok(Arc::new(device.map_err(StartError::Backend)?))
        }
        #[cfg(not(target_os = "macos"))]
        BackendIntent::IosSimulator { .. } => Err(StartError::Backend(BackendError::Unavailable(
            "simulators need a Mac".to_owned(),
        ))),
    }
}

fn write_shim_info(dir: &Path, boot_uuid: &str, instance: u32) -> Result<(), StartError> {
    let pid = std::process::id() as i32;
    let info = ShimInfo {
        pid,
        start_us: sample::start_us(pid).unwrap_or(0),
        boot_uuid: boot_uuid.to_owned(),
        build_id: chasm_build::BUILD_ID.to_owned(),
        instance,
    };
    // It names a process of this boot, so it is no use after a restart.
    session_dir::write_json_ephemeral(dir, SHIM, &info).map_err(doing("write shim.json"))
}

/// The shim, going on from what the journal says.
fn open(
    dir: &Path,
    intent: &Intent,
    boot_uuid: String,
    instance: u32,
    backend: Arc<dyn Backend>,
    recovered: &mut Recovered,
) -> Result<Shim, StartError> {
    let origin = Origin {
        device_id: intent.device_id.clone(),
        run_id: intent.run_id.clone(),
        instance,
        build_id: chasm_build::BUILD_ID.to_owned(),
        boot_uuid,
    };
    let journal = Journal::resume(
        dir.join(JOURNAL_DIR),
        origin,
        backend.clock(),
        intent.limits.journal_bytes,
        recovered.at.clone(),
        std::mem::take(&mut recovered.segments),
    )
    .map_err(doing("write the journal"))?;
    for id in std::mem::take(&mut recovered.interrupted) {
        if let Some((_, result)) = recovered.actions.iter().find(|(known, _)| *known == id) {
            let result = Box::new(result.clone());
            journal
                .append(Entry::ActionFinished { id, result })
                .map_err(|e| StartError::Io("write the journal", io::Error::other(e)))?;
        }
    }
    let media = MediaStore::new(dir.join(MEDIA_DIR), intent.limits.media_bytes, instance)
        .map_err(doing("create the media directory"))?;
    Ok(Shim::new(
        backend,
        journal,
        std::mem::take(recovered),
        media,
        intent.locked,
    ))
}

fn upkeep(shim: &Shim) -> ! {
    loop {
        thread::sleep(UPKEEP);
        shim.catch_up();
        if let Err(e) = shim.journal.sync() {
            log!("cannot sync the journal: {e}");
        }
        if let Err(e) = shim.media.make_room() {
            log!("cannot trim the media: {e}");
        }
    }
}

/// Stops the backend, without letting one that hangs keep the run alive.
fn stop(backend: Arc<dyn Backend>) {
    let (done, stopped) = mpsc::channel();
    thread::spawn(move || {
        backend.stop();
        let _ = done.send(());
    });
    if stopped.recv_timeout(STOP_GRACE).is_err() {
        log!("the device's driver didn't stop");
    }
}
