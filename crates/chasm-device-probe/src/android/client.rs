//! Host-side helpers for staging and talking to the on-device Android probe
//! agent over an `adb forward`ed Linux abstract Unix domain socket.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chasm_device_android::host::{AdbTarget, Sdk};
use chasm_device_protocol::run::BackendIntent;

use super::wire::RawAndroidScreen;
use crate::Unread;

/// Maximum snapshot payload read from the probe agent (64 MiB).
const MAX_PAYLOAD: usize = 64 << 20;
/// Timeout for `adb forward` control commands.
const ADB_TIMEOUT: Duration = Duration::from_secs(5);

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Generates a random per-launch abstract socket name (`chasm-probe-<32 hex>`).
pub fn socket_token() -> String {
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let hi = RandomState::new().hash_one((seq, nanos, 1u8));
    let lo = RandomState::new().hash_one((seq, nanos, 2u8));
    format!("chasm-probe-{hi:016x}{lo:016x}")
}

/// Formats the `--attach-agent` / `cmd activity attach-agent` argument.
pub fn attach_arg(code_cache_path: &str, socket_name: &str) -> String {
    format!("{code_cache_path}={socket_name}")
}

/// Staging path under `/data/local/tmp/` for an ABI's prebuilt `.so`.
pub fn tmp_stage_path(abi: &str) -> String {
    format!("/data/local/tmp/chasm-probe-{}.so", abi.trim())
}

/// Sends `HELLO\n` to a forwarded Android probe socket on `127.0.0.1:<port>`.
pub fn hello_tcp(port: u16, limit: Duration) -> Result<(), Unread> {
    let reply = ask_tcp(port, b"HELLO\n", limit)?;
    let text = String::from_utf8_lossy(&reply);
    if text.starts_with("OK") {
        Ok(())
    } else if text.is_empty() {
        Err(Unread::Busy)
    } else {
        Err(Unread::Failed(1))
    }
}

/// Sends `SNAP\n` to a forwarded Android probe socket on `127.0.0.1:<port>`
/// and parses the returned [`RawAndroidScreen`] JSON.
pub fn snap_tcp(port: u16, limit: Duration) -> Result<RawAndroidScreen, Unread> {
    let reply = ask_tcp(port, b"SNAP\n", limit)?;
    if reply.is_empty() {
        return Err(Unread::Busy);
    }
    serde_json::from_slice(&reply).map_err(|_| Unread::Failed(1))
}

fn ask_tcp(port: u16, cmd: &[u8], limit: Duration) -> Result<Vec<u8>, Unread> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let end = Instant::now() + limit;
    let mut stream = TcpStream::connect_timeout(&addr, limit).map_err(|e| match e.kind() {
        io::ErrorKind::ConnectionRefused | io::ErrorKind::AddrNotAvailable => Unread::Absent,
        _ => Unread::Busy,
    })?;
    let mut talk = || -> io::Result<Vec<u8>> {
        stream.set_write_timeout(Some(limit))?;
        stream.set_read_timeout(Some(limit))?;
        stream.write_all(cmd)?;
        let mut out = Vec::new();
        let mut buf = [0u8; 1 << 15];
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || out.len() > MAX_PAYLOAD {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let _ = stream.set_read_timeout(Some(left));
            match stream.read(&mut buf) {
                Ok(0) => return Ok(out),
                Ok(n) => {
                    if out.len().saturating_add(n) > MAX_PAYLOAD {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    };
    talk().map_err(|e| match e.kind() {
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionAborted => Unread::Absent,
        _ => Unread::Busy,
    })
}

/// Active `adb forward tcp:<port> localabstract:<socket_name>` mapping that
/// removes itself on [`Drop`].
pub struct ForwardGuard {
    sdk: Sdk,
    launch_home: std::path::PathBuf,
    avd_home: std::path::PathBuf,
    adb_port: Option<u16>,
    adb_serial: String,
    remote: String,
    port: u16,
}

impl ForwardGuard {
    /// Opens an `adb forward tcp:0 localabstract:<socket_name>` mapping using
    /// the emulator's verified private adb server and serial.
    pub fn open(intent: &BackendIntent, socket_name: &str) -> Result<Self, Unread> {
        Self::open_with_timeout(intent, socket_name, ADB_TIMEOUT)
    }

    /// Opens an `adb forward tcp:0 localabstract:<socket_name>` mapping with a
    /// caller-specified timeout. If the command times out or prints unusable
    /// output, reconciles any forward rule that adb may have created for
    /// `socket_name`.
    pub fn open_with_timeout(
        intent: &BackendIntent,
        socket_name: &str,
        limit: Duration,
    ) -> Result<Self, Unread> {
        let BackendIntent::AndroidEmulator {
            sdk_root,
            adb_serial,
            adb_port,
            launch_home,
            avd_home,
            ..
        } = intent
        else {
            return Err(Unread::Absent);
        };
        let sdk = Sdk::discover(Some(sdk_root)).ok_or(Unread::Absent)?;
        let remote = format!("localabstract:{socket_name}");
        let mut cmd = sdk.adb_command(
            launch_home,
            avd_home,
            *adb_port,
            AdbTarget::Serial(adb_serial),
        );
        cmd.args(["forward", "tcp:0", &remote]);
        let stdout = match run_with_timeout(&mut cmd, limit) {
            RunResult::Ok(out) => out,
            RunResult::TimedOut => {
                remove_matching(
                    &sdk,
                    launch_home,
                    avd_home,
                    *adb_port,
                    adb_serial,
                    None,
                    &remote,
                );
                return Err(Unread::Busy);
            }
            RunResult::Failed => return Err(Unread::Absent),
        };
        let port: u16 = match stdout.trim().parse::<u16>().ok().filter(|p| *p != 0) {
            Some(port) => port,
            None => {
                remove_matching(
                    &sdk,
                    launch_home,
                    avd_home,
                    *adb_port,
                    adb_serial,
                    None,
                    &remote,
                );
                return Err(Unread::Absent);
            }
        };
        Ok(Self {
            sdk,
            launch_home: launch_home.clone(),
            avd_home: avd_home.clone(),
            adb_port: *adb_port,
            adb_serial: adb_serial.clone(),
            remote,
            port,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn hello(&self, limit: Duration) -> Result<(), Unread> {
        hello_tcp(self.port, limit)
    }

    pub fn snap(&self, limit: Duration) -> Result<RawAndroidScreen, Unread> {
        snap_tcp(self.port, limit)
    }
}

impl Drop for ForwardGuard {
    fn drop(&mut self) {
        let local = format!("tcp:{}", self.port);
        let mut cmd = self.sdk.adb_command(
            &self.launch_home,
            &self.avd_home,
            self.adb_port,
            AdbTarget::Serial(&self.adb_serial),
        );
        cmd.args(["forward", "--remove", &local]);
        if !matches!(
            run_with_timeout(&mut cmd, Duration::from_secs(2)),
            RunResult::Ok(_)
        ) {
            remove_matching(
                &self.sdk,
                &self.launch_home,
                &self.avd_home,
                self.adb_port,
                &self.adb_serial,
                Some(&local),
                &self.remote,
            );
        }
    }
}

fn remove_matching(
    sdk: &Sdk,
    launch_home: &std::path::Path,
    avd_home: &std::path::Path,
    adb_port: Option<u16>,
    adb_serial: &str,
    local_filter: Option<&str>,
    remote: &str,
) {
    let mut list = sdk.adb_command(
        launch_home,
        avd_home,
        adb_port,
        AdbTarget::Serial(adb_serial),
    );
    list.args(["forward", "--list"]);
    let RunResult::Ok(output) = run_with_timeout(&mut list, Duration::from_secs(2)) else {
        return;
    };
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(local), Some(target)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if serial == adb_serial && target == remote && local_filter.is_none_or(|want| local == want)
        {
            let mut rm = sdk.adb_command(
                launch_home,
                avd_home,
                adb_port,
                AdbTarget::Serial(adb_serial),
            );
            rm.args(["forward", "--remove", local]);
            let _ = run_with_timeout(&mut rm, Duration::from_secs(2));
        }
    }
}

/// Convenience helper: opens a temporary `ForwardGuard` and sends `HELLO`.
pub fn hello_via_adb(
    intent: &BackendIntent,
    socket_name: &str,
    limit: Duration,
) -> Result<(), Unread> {
    let end = Instant::now() + limit;
    let guard = ForwardGuard::open_with_timeout(intent, socket_name, limit)?;
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Unread::Busy);
    }
    guard.hello(left)
}

/// Convenience helper: opens a temporary `ForwardGuard` and sends `SNAP`.
pub fn snap_via_adb(
    intent: &BackendIntent,
    socket_name: &str,
    limit: Duration,
) -> Result<RawAndroidScreen, Unread> {
    let end = Instant::now() + limit;
    let guard = ForwardGuard::open_with_timeout(intent, socket_name, limit)?;
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Unread::Busy);
    }
    guard.snap(left)
}

enum RunResult {
    Ok(String),
    Failed,
    TimedOut,
}

fn run_with_timeout(cmd: &mut Command, limit: Duration) -> RunResult {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return RunResult::Failed;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return RunResult::Failed;
                }
                let mut out = String::new();
                if child
                    .stdout
                    .take()
                    .and_then(|mut s| s.read_to_string(&mut out).ok())
                    .is_some()
                {
                    return RunResult::Ok(out);
                }
                return RunResult::Failed;
            }
            Ok(None) => {
                if start.elapsed() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    return RunResult::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return RunResult::Failed,
        }
    }
}
