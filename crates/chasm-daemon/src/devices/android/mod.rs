//! Chasm's private Android SDK device set. AVD names identify disks. Only a
//! verified launch can identify the process and transports using one.
mod disk;
mod guest;
mod running;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use chasm_device_android::host::Sdk;
use chasm_device_protocol::{AppOutput, run::BackendIntent};
use chasm_protocol::{DevicePlatform, DeviceProblem};
use chasm_run::sample;

use super::core::{lock, problem};
use super::sim::{DeviceDriver, DriverError, Kind, Power, Runtime, Sim, Watch};

type Result<T> = std::result::Result<T, DriverError>;

pub(super) struct AndroidDriver {
    root: PathBuf,
    avds: PathBuf,
    // Serialize disk changes and the choice and publication of launch ports.
    changes: Mutex<()>,
}

fn failed(e: impl ToString) -> DriverError {
    DriverError::Failed(e.to_string())
}

fn missing(detail: &str) -> DriverError {
    DriverError::MissingToolchain {
        platform: DevicePlatform::Android,
        detail: detail.into(),
    }
}

fn sdk() -> Result<Sdk> {
    Sdk::discover(None).ok_or_else(|| {
        missing(
            "Install Android Emulator, Platform-Tools and Command-line Tools in SDK Manager \
         and set ANDROID_HOME to the SDK directory",
        )
    })
}

impl AndroidDriver {
    pub(super) fn new(data: &Path) -> Self {
        let root = disk::normalized(data).join("android-avds");
        Self {
            avds: root.join("avds"),
            root,
            changes: Mutex::new(()),
        }
    }
}

impl DeviceDriver for AndroidDriver {
    fn platform(&self) -> DevicePlatform {
        DevicePlatform::Android
    }
    fn set(&self) -> &Path {
        &self.avds
    }
    fn runtimes(&self) -> Result<Vec<Runtime>> {
        disk::images(&sdk()?)
    }
    fn list(&self) -> Result<Vec<Sim>> {
        let _guard = lock(&self.changes);
        let mut sims = Vec::new();
        for id in self.ids()? {
            let power = match self.avd(&id) {
                Err(DriverError::Gone) => Power::Off,
                // Omitting an existing disk would make bring_up replace it.
                Err(_) => Power::Changing,
                Ok(avd) => match avd.record() {
                    Ok(None) => Power::Off,
                    Ok(Some(run)) if run.dead() => Power::Off,
                    Ok(Some(run)) if sdk().and_then(|s| run.discovery(&s, &avd)).is_ok() => {
                        Power::On
                    }
                    _ => Power::Changing,
                },
            };
            sims.push(Sim {
                name: id.replacen("Chasm_", "Chasm ", 1),
                udid: id,
                power,
            });
        }
        Ok(sims)
    }
    fn booted(&self) -> Result<HashMap<String, u64>> {
        self.count(sdk().ok().as_ref())
    }

    fn create(&self, name: &str, model: &str, system: &str) -> Result<String> {
        let _guard = lock(&self.changes);
        let sdk = sdk()?;
        self.make(name, |avd| {
            let mut cmd = avd.command(&sdk, &sdk.avdmanager);
            cmd.args(["create", "avd", "-n", &avd.id, "-k", system, "-d", model]);
            execute(&mut cmd, Duration::from_secs(60))?;
            avd.check()?;
            avd.rewrite(avd)
        })
    }
    fn clone_of(&self, id: &str, name: &str) -> Result<String> {
        let _guard = lock(&self.changes);
        let base = self.avd(id)?;
        base.stopped()?;
        base.check_disk()?;
        self.make(name, |clone| clone.copy_from(&base))
    }
    fn boot(&self, id: &str, limit: Duration, watch: &dyn Watch) -> Result<()> {
        self.start(id, limit, watch)
    }
    fn shutdown(&self, id: &str) -> Result<()> {
        let _guard = lock(&self.changes);
        self.paths(id)?.stop()
    }
    fn delete(&self, id: &str) -> Result<()> {
        let _guard = lock(&self.changes);
        let avd = self.paths(id)?;
        avd.stopped()?;
        avd.remove()
    }
    fn memory(&self, id: &str) -> Result<u64> {
        let (_, run) = self.verified(id)?;
        sample::usage(run.pid as i32)
            .map(|p| p.footprint)
            .ok_or(DriverError::Gone)
    }
    fn backend(&self, id: &str) -> Result<BackendIntent> {
        let (sdk, run) = self.verified(id)?;
        Ok(BackendIntent::AndroidEmulator {
            avd_name: id.into(),
            avd_dir: run.avd_dir,
            avd_home: self.avds.clone(),
            sdk_root: sdk.root,
            adb_serial: run.adb_serial,
            adb_port: Some(run.adb_port),
            adb_server_pid: Some(run.server as u32),
            adb_server_start_us: Some(run.server_start),
            grpc_port: run.grpc_port,
            pid: run.pid,
            start_us: run.start_us,
            launch_home: run.launch_home,
        })
    }

    fn configure(&self, id: &str) -> Result<()> {
        // QEMU runs without BluetoothEmulation. An enabled guest radio makes
        // Android repeatedly crash the Bluetooth service waiting for its HAL.
        self.guest(id)?.shell(
            "set -e
svc bluetooth disable || settings put global bluetooth_on 0
settings put global device_provisioned 1
settings put secure user_setup_complete 1
settings put global window_animation_scale 0
settings put global transition_animation_scale 0
settings put global animator_duration_scale 0
locksettings set-disabled true
svc power stayon true
input keyevent 82
sync",
        )?;
        Ok(())
    }
    fn validate_app(&self, path: &Path) -> std::result::Result<(), DeviceProblem> {
        let mut magic = [0; 4];
        if path.is_absolute()
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("apk"))
            && path.is_file()
            && fs::File::open(path)
                .and_then(|mut f| f.read_exact(&mut magic))
                .is_ok()
            && magic == *b"PK\x03\x04"
        {
            Ok(())
        } else {
            Err(problem(
                format!("{} isn't an Android APK", path.display()),
                "Name the .apk file built for Android",
            ))
        }
    }
    fn install(&self, id: &str, app: &Path) -> Result<String> {
        self.validate_app(app).map_err(|e| failed(e.message))?;
        let sdk = sdk()?;
        let package = execute(
            self.avd(id)?
                .command(&sdk, &sdk.apkanalyzer)
                .args(["manifest", "application-id"])
                .arg(app),
            Duration::from_secs(60),
        )?;
        let package = guest::package(&package)?;
        execute(
            self.guest(id)?
                .command()?
                .args(["install", "-r", "-t", "-g"])
                .arg(app),
            Duration::from_secs(180),
        )?;
        Ok(package.into())
    }
    fn launch(
        &self,
        id: &str,
        bundle: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        _: Option<&AppOutput>,
    ) -> Result<u32> {
        if !args.is_empty() || !env.is_empty() {
            return Err(failed(
                "Android activities don't support Unix arguments or environment variables",
            ));
        }
        self.guest(id)?.launch(bundle)
    }
    fn apps(&self, id: &str) -> Vec<String> {
        self.guest(id)
            .and_then(|g| g.shell("pm list packages -3"))
            .unwrap_or_default()
            .lines()
            .filter_map(|s| s.strip_prefix("package:"))
            .map(str::to_owned)
            .collect()
    }
    fn app(&self, id: &str, bundle: &str) -> Option<PathBuf> {
        let package = guest::package(bundle).ok()?;
        let paths = self
            .guest(id)
            .ok()?
            .shell(&format!("pm path {package}"))
            .ok()?;
        paths
            .lines()
            .find_map(|line| line.strip_prefix("package:").map(PathBuf::from))
    }
    fn pid(&self, id: &str, bundle: &str) -> Option<u32> {
        self.guest(id).ok()?.pid(bundle)
    }
    fn name(&self, id: &str) -> Option<String> {
        let props = self.guest(id).ok()?.shell(
            "getprop ro.product.model; getprop ro.build.version.release; getprop ro.build.version.sdk"
        ).ok()?;
        let mut lines = props.lines();
        Some(format!(
            "{} - {} - API {}",
            lines.next()?,
            lines.next()?,
            lines.next()?
        ))
    }
    fn open_url(&self, id: &str, url: &str) -> Result<()> {
        self.guest(id)?.activity(&format!(
            "-a android.intent.action.VIEW -d {}",
            guest::quote(url)
        ))
    }
    fn reset_app(&self, id: &str, bundle: &str) -> Result<()> {
        let result = self
            .guest(id)?
            .shell(&format!("pm clear {}", guest::package(bundle)?))?;
        if result.trim() != "Success" {
            return Err(failed(result));
        }
        Ok(())
    }
    fn stage_android_probe(&self, id: &str, bundle: &str) -> Result<super::sim::AndroidProbeStage> {
        self.guest(id)?.stage_probe(bundle)
    }
    fn launch_android_with_agent(
        &self,
        id: &str,
        bundle: &str,
        attach: &str,
    ) -> Result<Option<u32>> {
        self.guest(id)?.launch_with_agent(bundle, Some(attach))
    }
    fn attach_android_agent(&self, id: &str, bundle: &str, attach: &str) -> Result<()> {
        self.guest(id)?.attach_agent(bundle, attach)
    }
    fn android_probe_hello(
        &self,
        id: &str,
        socket: &str,
        limit: Duration,
    ) -> std::result::Result<(), chasm_device_probe::Unread> {
        let intent = self
            .backend(id)
            .map_err(|_| chasm_device_probe::Unread::Absent)?;
        chasm_device_probe::android::hello_via_adb(&intent, socket, limit)
    }
    fn android_probe_snap(
        &self,
        id: &str,
        socket: &str,
        limit: Duration,
    ) -> std::result::Result<
        chasm_device_probe::android::RawAndroidScreen,
        chasm_device_probe::Unread,
    > {
        let intent = self
            .backend(id)
            .map_err(|_| chasm_device_probe::Unread::Absent)?;
        chasm_device_probe::android::snap_via_adb(&intent, socket, limit)
    }
    fn android_pid(&self, id: &str, bundle: &str, limit: Duration) -> Result<Option<u32>> {
        self.guest(id)?.pid_within(bundle, limit)
    }
}

// File-backed output keeps a stalled child (or an inherited pipe) from
// blocking the device scheduler indefinitely.
fn execute(cmd: &mut Command, limit: Duration) -> Result<String> {
    use std::io::Seek;
    let mut out = tempfile::tempfile().map_err(failed)?;
    let mut err = tempfile::tempfile().map_err(failed)?;
    cmd.stdin(Stdio::null())
        .stdout(out.try_clone().map_err(failed)?)
        .stderr(err.try_clone().map_err(failed)?);
    let mut child = chasm_core::spawn::spawn(cmd).map_err(failed)?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(failed)? {
            let read = |file: &mut fs::File| -> io::Result<String> {
                file.rewind()?;
                let mut text = String::new();
                file.read_to_string(&mut text)?;
                Ok(text.trim().to_owned())
            };
            let text = read(&mut out).map_err(failed)?;
            return if status.success() {
                Ok(text)
            } else {
                Err(failed(format!(
                    "{} {status}: {text} {}",
                    cmd.get_program().to_string_lossy(),
                    read(&mut err).map_err(failed)?
                )))
            };
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DriverError::TimedOut("run Android SDK tool"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}
