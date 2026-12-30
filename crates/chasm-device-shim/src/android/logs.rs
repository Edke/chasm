//! Streams `adb -t <transport_id> exec-out logcat -B -T 1 -b main -b system -b crash`,
//! parses binary `logger_entry` records, resolves UIDs to package names, and
//! emits scrubbed logs and crashes (including idle-flushed native `F/DEBUG`
//! dumps) to `Host`.

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsRawFd;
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
const NATIVE_CRASH_IDLE: Duration = Duration::from_millis(500);

/// Follows Android logcat whenever the emulator is running with a pinned ADB
/// transport ID.
pub fn run(device: &Arc<Inner>) {
    while !device.halt.is_set() {
        if lock(&device.status).is_on() {
            // Re-verify ADB transport ownership before starting each logcat session.
            if let Ok(tid) = device.verify_fresh_adb_transport() {
                let why = match follow(device, tid) {
                    Ok(()) => "the log ended".to_owned(),
                    Err(e) => format!("the log can't be read: {e}"),
                };
                device.invalidate_adb_transport();
                set_no_logs(device, Some(why));
            }
        }
        device.halt.wait(RETRY);
    }
}

fn set_no_logs(device: &Inner, missing: Option<String>) {
    lock(&device.status).no_logs = missing;
    supervise::publish(device);
}

fn follow(device: &Arc<Inner>, transport_id: u64) -> std::io::Result<()> {
    let mut uid_map = load_uid_packages(device, transport_id);
    let mut cmd = device.sdk.adb_command(
        &device.launch.launch_home,
        &device.launch.avd_home,
        device.launch.adb_port,
        AdbTarget::Transport(transport_id),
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
    let mut read_err = None;

    while !device.halt.is_set() {
        let mut pfd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Poll so native F/DEBUG dumps flush promptly even when logcat is quiet.
        // SAFETY: Valid pollfd pointing to open stdout fd.
        let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            read_err = Some(err);
            break;
        }
        if rc == 0 {
            for crash in assembler.flush_idle(NATIVE_CRASH_IDLE, host.secrets()) {
                host.crash(crash);
            }
            continue;
        }

        let n = match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        };
        for entry in parser.push(&buf[..n]) {
            if entry.uid >= 10000 && !uid_map.contains_key(&entry.uid) {
                uid_map = load_uid_packages(device, transport_id);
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
        for crash in assembler.flush_idle(NATIVE_CRASH_IDLE, host.secrets()) {
            host.crash(crash);
        }
    }

    for crash in assembler.flush(host.secrets()) {
        host.crash(crash);
    }
    match read_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn load_uid_packages(device: &Inner, transport_id: u64) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let output = device
        .sdk
        .adb_command(
            &device.launch.launch_home,
            &device.launch.avd_home,
            device.launch.adb_port,
            AdbTarget::Transport(transport_id),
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
