//! Streams `adb exec-out logcat -B -T 1 -b main -b system -b crash`, parses
//! binary `logger_entry` records, resolves UIDs to package names, and emits
//! scrubbed logs and crashes to `Host`.

use std::collections::HashMap;
use std::io::Read;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chasm_device_android::host::AdbTarget;

use super::crash::CrashAssembler;
use super::device::Inner;
use super::logcat::LogcatParser;
use super::supervise;
use crate::clock::lock;

const RETRY: Duration = Duration::from_secs(2);

/// Follows Android logcat whenever the emulator is running.
pub fn run(device: &Arc<Inner>) {
    while !device.halt.is_set() {
        if lock(&device.status).is_on() {
            let why = match follow(device) {
                Ok(()) => "the log ended".to_owned(),
                Err(e) => format!("the log can't be read: {e}"),
            };
            set_no_logs(device, Some(why));
        }
        device.halt.wait(RETRY);
    }
}

fn set_no_logs(device: &Inner, missing: Option<String>) {
    lock(&device.status).no_logs = missing;
    supervise::publish(device);
}

fn follow(device: &Arc<Inner>) -> std::io::Result<()> {
    let mut uid_map = load_uid_packages(device);
    let mut cmd = device.sdk.adb_command(
        &device.launch.launch_home,
        &device.launch.avd_home,
        device.launch.adb_port,
        AdbTarget::Serial(&device.launch.adb_serial),
    );
    cmd.args([
        "exec-out", "logcat", "-B", "-T", "1", "-b", "main", "-b", "system", "-b", "crash",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut child = cmd.spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("logcat stdout missing"))?;

    // Register child PID so `stop()` can terminate it cleanly.
    let child_pid = child.id();
    *lock(&device.logcat_pid) = Some(child_pid);
    let _cleanup = Cleanup(device, child);

    if device.halt.is_set() {
        return Ok(());
    }
    set_no_logs(device, None);

    let host = device.host.get().expect("set before this");
    let mut parser = LogcatParser::new();
    let mut assembler = CrashAssembler::new();
    let mut buf = [0u8; 8192];

    while !device.halt.is_set() {
        let n = stdout.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for entry in parser.push(&buf[..n]) {
            if entry.uid >= 10000 && !uid_map.contains_key(&entry.uid) {
                uid_map = load_uid_packages(device);
            }
            let pkg = uid_map.get(&entry.uid).cloned().unwrap_or_default();
            let proc_name = if !pkg.is_empty() {
                pkg.clone()
            } else if entry.uid == 1000 {
                "system_server".to_owned()
            } else {
                format!("pid:{}", entry.pid)
            };
            let ingested = assembler.ingest(&entry, proc_name, pkg, host.secrets());
            if let Some(crash) = ingested.crash {
                host.crash(crash);
            }
            if let Some(line) = ingested.log {
                host.log(line);
            }
        }
    }

    for crash in assembler.flush(host.secrets()) {
        host.crash(crash);
    }
    Ok(())
}

fn load_uid_packages(device: &Inner) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let output = device
        .sdk
        .adb_command(
            &device.launch.launch_home,
            &device.launch.avd_home,
            device.launch.adb_port,
            AdbTarget::Serial(&device.launch.adb_serial),
        )
        .args(["shell", "pm", "list", "packages", "-U"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(output) = output else {
        return map;
    };
    if !output.status.success() {
        return map;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    // Format: `package:com.example.app uid:10150`
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("package:") else {
            continue;
        };
        let Some((pkg, uid_part)) = rest.split_once(" uid:") else {
            continue;
        };
        if let Ok(uid) = uid_part.trim().parse::<u32>() {
            map.entry(uid).or_insert_with(|| pkg.trim().to_owned());
        }
    }
    map
}

struct Cleanup<'a>(&'a Inner, std::process::Child);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        *lock(&self.0.logcat_pid) = None;
        let _ = self.1.kill();
        let _ = self.1.wait();
    }
}
