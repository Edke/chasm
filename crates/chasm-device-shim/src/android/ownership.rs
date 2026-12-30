//! Ownership verification for Chasm-owned Android emulators.
//!
//! A discovery file (`pid_<pid>.ini`) survives crashes and PIDs/ADB serials
//! can be reused, so the shim verifies process identity (`pid` + non-zero
//! `start_us`), matches the discovery record against the launch intent, and
//! pins the verified ADB `transport_id` before connecting or issuing any
//! ADB/gRPC command. Credentials are never logged.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use chasm_core::os::process_alive;
use chasm_device_android::host::{AdbTarget, Discovery, Sdk};
use chasm_run::sample;

use crate::backend::BackendError;

/// Launch metadata from [`chasm_device_protocol::run::BackendIntent::AndroidEmulator`].
#[derive(Clone, Debug)]
pub struct AndroidLaunch {
    pub avd_name: String,
    pub avd_dir: PathBuf,
    pub avd_home: PathBuf,
    pub sdk_root: PathBuf,
    pub adb_serial: String,
    pub adb_port: Option<u16>,
    pub adb_server_pid: Option<u32>,
    pub adb_server_start_us: Option<u64>,
    pub grpc_port: u16,
    pub pid: u32,
    pub start_us: u64,
    pub launch_home: PathBuf,
    pub run_dir: PathBuf,
}

/// Checks whether the emulator process named in `launch` is still the same
/// running process (not exited and not a reused PID). Rejects `expected_start_us == 0`.
pub fn verify_process(pid: u32, expected_start_us: u64) -> Result<(), BackendError> {
    if pid == 0 || expected_start_us == 0 || !process_alive(pid) {
        return Err(BackendError::NoDevice);
    }
    let actual = i32::try_from(pid).ok().and_then(sample::start_us);
    if actual != Some(expected_start_us) {
        return Err(BackendError::NoDevice);
    }
    Ok(())
}

fn verify_server(launch: &AndroidLaunch) -> Result<(), BackendError> {
    let (port, pid, start) = match (
        launch.adb_port,
        launch.adb_server_pid,
        launch.adb_server_start_us,
    ) {
        (None, None, None) => return Ok(()),
        (Some(port), Some(pid), Some(start)) if port != 5037 => (port, pid, start),
        _ => return Err(BackendError::NoDevice),
    };
    verify_process(pid, start)?;
    let sockets = chasm_run::listen::ListenReader::default().listeners(pid as i32);
    if !sockets.is_some_and(|s| {
        s.iter()
            .any(|l| l.port == port && l.addr == std::net::Ipv4Addr::LOCALHOST)
    }) {
        return Err(BackendError::NoDevice);
    }
    verify_process(pid, start)
}

/// Verifies process ownership and reads + validates `pid_<pid>.ini` from
/// `launch_home`. Never logs the bearer token.
pub fn verify_discovery(launch: &AndroidLaunch) -> Result<Discovery, BackendError> {
    verify_process(launch.pid, launch.start_us)?;
    let record = Discovery::read(&launch.launch_home, launch.pid)
        .map_err(|e| BackendError::Failed(format!("cannot read emulator discovery: {e}")))?;
    validate_discovery_fields(launch, &record)?;
    // Re-check process identity after reading the file to narrow the race window.
    verify_process(launch.pid, launch.start_us)?;
    verify_server(launch)?;
    Ok(record)
}

/// Verifies discovery and pins the ADB `transport_id` belonging to this AVD so
/// subsequent ADB commands cannot drift to a reused serial.
pub fn verify_and_pin_adb_transport(
    sdk: &Sdk,
    launch: &AndroidLaunch,
) -> Result<u64, BackendError> {
    let _record = verify_discovery(launch)?;

    let output = sdk
        .adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Serial(&launch.adb_serial),
        )
        .args(["devices", "-l"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| BackendError::Failed(format!("cannot run adb devices: {e}")))?;
    if !output.status.success() {
        return Err(BackendError::Failed("adb devices failed".to_owned()));
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let transport_id = parse_transport_id(&listing, &launch.adb_serial).ok_or_else(|| {
        BackendError::Failed(format!(
            "ADB transport for {} not found or offline",
            launch.adb_serial
        ))
    })?;

    verify_server(launch)?;
    // Verify the AVD identity directly on the pinned transport ID.
    let prop_out = sdk
        .adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Transport(transport_id),
        )
        .args(["emu", "avd", "name"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| BackendError::Failed(format!("cannot verify AVD on ADB transport: {e}")))?;
    let observed = String::from_utf8_lossy(&prop_out.stdout);
    let first_line = observed.lines().next().unwrap_or("").trim();
    if !prop_out.status.success() || first_line != launch.avd_name {
        return Err(BackendError::Failed(format!(
            "ADB transport {transport_id} AVD mismatch"
        )));
    }

    verify_process(launch.pid, launch.start_us)?;
    verify_server(launch)?;
    Ok(transport_id)
}

/// Parses `transport_id:<id>` for an online `serial` from `adb devices -l`.
pub fn parse_transport_id(listing: &str, serial: &str) -> Option<u64> {
    for line in listing.lines() {
        let mut parts = line.split_whitespace();
        let Some(dev) = parts.next() else { continue };
        let Some(state) = parts.next() else { continue };
        if dev != serial || state != "device" {
            continue;
        }
        for tok in parts {
            if let Some(id) = tok.strip_prefix("transport_id:") {
                return id.parse().ok();
            }
        }
    }
    None
}

/// Compares discovery record fields against the launch intent.
pub fn validate_discovery_fields(
    launch: &AndroidLaunch,
    record: &Discovery,
) -> Result<(), BackendError> {
    if record.avd_name != launch.avd_name {
        return Err(BackendError::Failed(format!(
            "emulator AVD name mismatch: expected {}, found {}",
            launch.avd_name, record.avd_name
        )));
    }
    if !same_path(&record.avd_dir, &launch.avd_dir) {
        return Err(BackendError::Failed(
            "emulator AVD directory mismatch".to_owned(),
        ));
    }
    if launch.grpc_port == 0 || record.grpc_port != launch.grpc_port {
        return Err(BackendError::Failed(format!(
            "emulator gRPC port mismatch: expected {}, found {}",
            launch.grpc_port, record.grpc_port
        )));
    }
    let serial_port = launch
        .adb_serial
        .strip_prefix("emulator-")
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            BackendError::Failed(format!(
                "invalid emulator ADB serial: {}",
                launch.adb_serial
            ))
        })?;
    if record.console_port != serial_port {
        return Err(BackendError::Failed(format!(
            "emulator console port mismatch: expected {}, found {}",
            serial_port, record.console_port
        )));
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_launch(
        avd_dir: PathBuf,
        launch_home: PathBuf,
        pid: u32,
        start_us: u64,
    ) -> AndroidLaunch {
        AndroidLaunch {
            avd_name: "pixel_test".to_owned(),
            avd_dir,
            avd_home: launch_home.join("avds"),
            sdk_root: PathBuf::from("/sdk"),
            adb_serial: "emulator-5580".to_owned(),
            adb_port: None,
            adb_server_pid: None,
            adb_server_start_us: None,
            grpc_port: 18655,
            pid,
            start_us,
            launch_home,
            run_dir: PathBuf::from("/tmp/run"),
        }
    }

    #[test]
    fn validates_matching_and_rejects_mismatched_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let avd_dir = dir.path().join("pixel_test.avd");
        fs::create_dir_all(&avd_dir).unwrap();
        let ini_dir = dir.path().join("Library/Caches/TemporaryItems/avd/running");
        fs::create_dir_all(&ini_dir).unwrap();
        let pid = std::process::id();
        let start_us = sample::start_us(pid as i32).expect("current process start_us");
        let ini = format!(
            "avd.name=pixel_test\navd.id=pixel_test\navd.dir={}\nport.serial=5580\nport.adb=5581\ngrpc.port=18655\ngrpc.token=c2VjcmV0==\n",
            avd_dir.display()
        );
        fs::write(ini_dir.join(format!("pid_{pid}.ini")), ini).unwrap();

        let launch = test_launch(avd_dir.clone(), dir.path().to_path_buf(), pid, start_us);
        assert!(verify_discovery(&launch).is_ok());

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut private = launch.clone();
        private.adb_port = Some(listener.local_addr().unwrap().port());
        assert!(verify_server(&private).is_err());
        private.adb_server_pid = Some(pid);
        private.adb_server_start_us = Some(start_us);
        assert!(verify_server(&private).is_ok());
        private.adb_server_start_us = Some(start_us + 1);
        assert!(verify_server(&private).is_err());
        private.adb_server_start_us = Some(start_us);
        private.adb_port = Some(0);
        assert!(verify_server(&private).is_err());

        // Zero birth time is rejected.
        let mut zero_start = launch.clone();
        zero_start.start_us = 0;
        assert_eq!(
            verify_discovery(&zero_start).err(),
            Some(BackendError::NoDevice)
        );

        // Non-emulator serial is rejected.
        let mut bad_serial = launch.clone();
        bad_serial.adb_serial = "127.0.0.1:5555".to_owned();
        assert!(verify_discovery(&bad_serial).is_err());

        // Wrong AVD name is rejected.
        let mut wrong_name = launch.clone();
        wrong_name.avd_name = "other_avd".to_owned();
        assert!(verify_discovery(&wrong_name).is_err());

        // Wrong gRPC port is rejected.
        let mut wrong_port = launch.clone();
        wrong_port.grpc_port = 19999;
        assert!(verify_discovery(&wrong_port).is_err());

        // Wrong console port / serial is rejected.
        let mut wrong_serial = launch.clone();
        wrong_serial.adb_serial = "emulator-5554".to_owned();
        assert!(verify_discovery(&wrong_serial).is_err());

        // Wrong start_us is rejected as NoDevice.
        let mut wrong_start = launch;
        wrong_start.start_us = start_us.wrapping_add(1);
        assert_eq!(
            verify_discovery(&wrong_start).err(),
            Some(BackendError::NoDevice)
        );
    }

    #[test]
    fn parses_adb_transport_id_only_for_online_serial() {
        let listing = "\
List of devices attached
emulator-5554          offline transport_id:1
emulator-5580          device product:sdk_gphone64_arm64 model:sdk transport_id:7
";
        assert_eq!(parse_transport_id(listing, "emulator-5554"), None);
        assert_eq!(parse_transport_id(listing, "emulator-5580"), Some(7));
        assert_eq!(parse_transport_id(listing, "emulator-5582"), None);
    }
}
