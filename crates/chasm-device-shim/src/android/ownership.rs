//! Ownership verification for Chasm-owned Android emulators.
//!
//! A discovery file (`pid_<pid>.ini`) survives crashes and PIDs can be reused,
//! so the shim verifies process identity (`pid` + `start_us`) and matches the
//! discovery record against the launch intent before connecting or issuing any
//! ADB/gRPC command. Credentials are never logged.

use std::fs;
use std::path::{Path, PathBuf};

use chasm_core::os::process_alive;
use chasm_device_android::host::Discovery;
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
    pub grpc_port: u16,
    pub pid: u32,
    pub start_us: u64,
    pub launch_home: PathBuf,
    pub run_dir: PathBuf,
}

/// Checks whether the emulator process named in `launch` is still the same
/// running process (not exited and not a reused PID).
pub fn verify_process(pid: u32, expected_start_us: u64) -> Result<(), BackendError> {
    if pid == 0 || !process_alive(pid) {
        return Err(BackendError::NoDevice);
    }
    if expected_start_us != 0 {
        let actual = i32::try_from(pid).ok().and_then(sample::start_us);
        if actual != Some(expected_start_us) {
            return Err(BackendError::NoDevice);
        }
    }
    Ok(())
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
    Ok(record)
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
    if launch.grpc_port != 0 && record.grpc_port != launch.grpc_port {
        return Err(BackendError::Failed(format!(
            "emulator gRPC port mismatch: expected {}, found {}",
            launch.grpc_port, record.grpc_port
        )));
    }
    if let Some(serial_port) = launch
        .adb_serial
        .strip_prefix("emulator-")
        .and_then(|s| s.parse::<u16>().ok())
        && record.console_port != serial_port
    {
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
            adb_port: Some(15047),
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
        let start_us = sample::start_us(pid as i32).unwrap_or(0);
        let ini = format!(
            "avd.name=pixel_test\navd.id=pixel_test\navd.dir={}\nport.serial=5580\nport.adb=5581\ngrpc.port=18655\ngrpc.token=c2VjcmV0==\n",
            avd_dir.display()
        );
        fs::write(ini_dir.join(format!("pid_{pid}.ini")), ini).unwrap();

        let launch = test_launch(avd_dir.clone(), dir.path().to_path_buf(), pid, start_us);
        assert!(verify_discovery(&launch).is_ok());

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
        if start_us != 0 {
            let mut wrong_start = launch;
            wrong_start.start_us = start_us.wrapping_add(1);
            assert_eq!(
                verify_discovery(&wrong_start).err(),
                Some(BackendError::NoDevice)
            );
        }
    }
}
