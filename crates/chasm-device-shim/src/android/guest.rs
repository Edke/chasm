//! Host-side client for the persistent Android shell DEX helper (`GuestHelper`).
//!
//! Stages `guest.dex` to a run-specific path under `/data/local/tmp/`, talks
//! over a framed stdin/stdout pipe (`adb -t <transport_id> shell -T`), bounds
//! all pipe I/O with deadlines so a stalled helper cannot block takeover,
//! never logs payloads or stderr, and removes the staged DEX on teardown while
//! the verified emulator is still alive.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chasm_device_android::host::{AdbTarget, Sdk};
use chasm_run::session_dir::new_run_token;

use super::ownership::{AndroidLaunch, verify_process};
use super::protocol::{
    GuestFocusReply, GuestTreeReply, OP_FOCUS, OP_PING, OP_SET_TEXT, OP_SHUTDOWN, OP_TREE,
    STATUS_OK, SetTextReply, SetTextRequest, read_hello, read_response, write_request,
};
use crate::backend::BackendError;
use crate::clock::Halt;

/// Compiled Dalvik bytecode for `GuestHelper.java`, embedded so Linux/CI builds
/// need no JDK or Android SDK.
const GUEST_DEX: &[u8] = include_bytes!("guest/guest.dex");

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);
/// Conservative guest-side execution budget for `ACTION_SET_TEXT` (well below
/// `CALL_TIMEOUT`) so a delayed write cannot execute after host timeout/takeover.
const SET_TEXT_GUEST_BUDGET_MS: u64 = 1000;

/// Wraps a `ChildStdout` so every `read` polls with a hard deadline.
struct TimedStdout {
    inner: ChildStdout,
    deadline: Instant,
}

impl Read for TimedStdout {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let now = Instant::now();
            if now >= self.deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "guest helper read timed out",
                ));
            }
            let remaining_ms = self
                .deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: self.inner.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: Valid pollfd pointing to open stdout fd.
            let rc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "guest helper read timed out",
                ));
            }
            return self.inner.read(buf);
        }
    }
}

pub struct GuestClient {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    generation: u64,
    next_req_id: AtomicU64,
    /// Last observed `(guest_mono_ns, host_instant)` used to anchor guest-side
    /// `ACTION_SET_TEXT` deadlines before transport. Initialized from the
    /// `HELLO` generation timestamp (`System.nanoTime()`) on connect.
    guest_clock: (i64, Instant),
    remote_dex: String,
    transport_id: u64,
    sdk: Sdk,
    launch: AndroidLaunch,
    cleaned_up: bool,
}

impl GuestClient {
    /// Stages `guest.dex` onto the verified ADB transport and launches `GuestHelper`.
    pub fn start(
        sdk: &Sdk,
        launch: &AndroidLaunch,
        transport_id: u64,
    ) -> Result<Self, BackendError> {
        verify_process(launch.pid, launch.start_us)?;
        let token = new_run_token().map_err(|e| BackendError::Failed(e.to_string()))?;
        let remote_dex = format!("/data/local/tmp/chasm-guest-{token}.dex");

        stage_dex(sdk, launch, transport_id, &remote_dex)?;

        let shell_cmd = format!("CLASSPATH={remote_dex} app_process / GuestHelper");
        let mut cmd = sdk.adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Transport(transport_id),
        );
        cmd.args(["shell", "-T", &shell_cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| {
            remove_remote_dex(sdk, launch, transport_id, &remote_dex);
            BackendError::Failed(format!("cannot start guest helper: {e}"))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            remove_remote_dex(sdk, launch, transport_id, &remote_dex);
            BackendError::Failed("guest helper stdin missing".to_owned())
        })?;
        set_nonblocking(stdin.as_raw_fd()).map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            remove_remote_dex(sdk, launch, transport_id, &remote_dex);
            BackendError::Failed(format!("cannot configure guest helper stdin: {e}"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            remove_remote_dex(sdk, launch, transport_id, &remote_dex);
            BackendError::Failed("guest helper stdout missing".to_owned())
        })?;

        let mut timed = TimedStdout {
            inner: stdout,
            deadline: Instant::now() + HANDSHAKE_TIMEOUT,
        };
        let generation = match read_hello(&mut timed) {
            Ok(generation) => generation,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                remove_remote_dex(sdk, launch, transport_id, &remote_dex);
                return Err(BackendError::Failed(format!(
                    "guest helper handshake failed: {e}"
                )));
            }
        };

        Ok(Self {
            child,
            stdin,
            stdout: timed.inner,
            generation,
            next_req_id: AtomicU64::new(1),
            guest_clock: (generation as i64, Instant::now()),
            remote_dex,
            transport_id,
            sdk: Sdk {
                root: sdk.root.clone(),
                emulator: sdk.emulator.clone(),
                adb: sdk.adb.clone(),
                avdmanager: sdk.avdmanager.clone(),
                apkanalyzer: sdk.apkanalyzer.clone(),
            },
            launch: launch.clone(),
            cleaned_up: false,
        })
    }

    /// Non-blocking check for whether the helper child process has exited.
    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
    }

    #[allow(dead_code)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[allow(dead_code)]
    pub fn ping(&mut self) -> Result<(), BackendError> {
        let _ = self.call(OP_PING, &[], CALL_TIMEOUT, None)?;
        Ok(())
    }

    pub fn focus(&mut self) -> Result<GuestFocusReply, BackendError> {
        let payload = self.call(OP_FOCUS, &[], CALL_TIMEOUT, None)?;
        let reply: GuestFocusReply = serde_json::from_slice(&payload)
            .map_err(|e| BackendError::Failed(format!("invalid guest focus reply: {e}")))?;
        if reply.guest_mono_ns != 0 {
            self.guest_clock = (reply.guest_mono_ns, Instant::now());
        }
        Ok(reply)
    }

    pub fn tree(&mut self, fresh: bool) -> Result<GuestTreeReply, BackendError> {
        let flag = [u8::from(fresh)];
        let payload = self.call(OP_TREE, &flag, CALL_TIMEOUT, None)?;
        let reply: GuestTreeReply = serde_json::from_slice(&payload)
            .map_err(|e| BackendError::Failed(format!("invalid guest tree reply: {e}")))?;
        if reply.guest_mono_ns != 0 {
            self.guest_clock = (reply.guest_mono_ns, Instant::now());
        }
        Ok(reply)
    }

    /// Sends text over the private stdin pipe for `ACTION_SET_TEXT`, bound to
    /// optional `(expected_gen, key)`, `allow_secret`, and a guest monotonic
    /// deadline anchored before transport. Never logs `text`.
    pub fn set_text_cancellable(
        &mut self,
        text: &str,
        replace: bool,
        target: Option<(u64, u64)>,
        allow_secret: bool,
        halt: Option<&Halt>,
    ) -> Result<(), BackendError> {
        let (expected_gen, key) = match target {
            Some((gen_id, key)) => (Some(gen_id), Some(key)),
            None => (None, None),
        };
        // Anchor the guest-side expiry to the guest's monotonic clock BEFORE
        // writing to the pipe so transit/queue/scheduling delays are included.
        let (g_ns, h_at) = self.guest_clock;
        let elapsed_ns = Instant::now()
            .saturating_duration_since(h_at)
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        let budget_ns = CALL_TIMEOUT.as_nanos().min(i64::MAX as u128) as i64;
        let deadline_guest_mono_ns = Some(g_ns.wrapping_add(elapsed_ns).wrapping_add(budget_ns));
        let req = SetTextRequest {
            text,
            replace,
            key,
            expected_gen,
            allow_secret,
            budget_ms: SET_TEXT_GUEST_BUDGET_MS,
            deadline_guest_mono_ns,
        };
        let body = serde_json::to_vec(&req)
            .map_err(|e| BackendError::Failed(format!("cannot encode text request: {e}")))?;
        let payload = self.call(OP_SET_TEXT, &body, CALL_TIMEOUT, halt)?;
        let reply: SetTextReply = serde_json::from_slice(&payload)
            .map_err(|e| BackendError::Failed(format!("invalid set_text reply: {e}")))?;
        if reply.ok {
            Ok(())
        } else {
            Err(BackendError::Failed(
                reply
                    .error
                    .unwrap_or_else(|| "ACTION_SET_TEXT failed".to_owned()),
            ))
        }
    }

    /// Cleanly disconnects `UiAutomation`, kills the child process if still
    /// running, and removes the staged DEX file once.
    pub fn shutdown(mut self) {
        self.cleanup(true);
    }

    fn cleanup(&mut self, graceful: bool) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        if graceful {
            let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            if write_request_timed(&mut self.stdin, OP_SHUTDOWN, req_id, &[], deadline, None)
                .is_ok()
            {
                // Give GuestHelper a brief chance to acknowledge OP_SHUTDOWN
                // and cleanly disconnect UiAutomation before killing the child.
                let _ = read_response_timed(&mut self.stdout, deadline, None);
            }
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        remove_remote_dex(&self.sdk, &self.launch, self.transport_id, &self.remote_dex);
    }

    fn call(
        &mut self,
        op: u16,
        payload: &[u8],
        timeout: Duration,
        halt: Option<&Halt>,
    ) -> Result<Vec<u8>, BackendError> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + timeout;
        write_request_timed(&mut self.stdin, op, req_id, payload, deadline, halt).map_err(|e| {
            let _ = self.child.kill();
            BackendError::Failed(format!("guest helper write failed: {e}"))
        })?;

        let frame = read_response_timed(&mut self.stdout, deadline, halt).map_err(|e| {
            // Kill hung/cancelled helper immediately so a delayed write cannot execute later.
            let _ = self.child.kill();
            BackendError::Failed(format!("guest helper read failed: {e}"))
        })?;
        if frame.generation != self.generation || frame.req_id != req_id {
            return Err(BackendError::Failed(
                "guest helper reply out of sync".to_owned(),
            ));
        }
        if frame.status != STATUS_OK {
            return Err(BackendError::Failed(format!(
                "guest helper returned status {}",
                frame.status
            )));
        }
        Ok(frame.payload)
    }
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> io::Result<()> {
    // SAFETY: Standard POSIX fcntl on an open pipe fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn write_request_timed(
    stdin: &mut ChildStdin,
    op: u16,
    req_id: u64,
    payload: &[u8],
    deadline: Instant,
    halt: Option<&Halt>,
) -> io::Result<()> {
    struct BorrowedTimedWriter<'a> {
        inner: &'a mut ChildStdin,
        deadline: Instant,
        halt: Option<&'a Halt>,
    }
    impl Write for BorrowedTimedWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            loop {
                if self.halt.is_some_and(Halt::is_set) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "guest helper write cancelled",
                    ));
                }
                match self.inner.write(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let now = Instant::now();
                        if now >= self.deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "guest helper write timed out",
                            ));
                        }
                        let remaining_ms =
                            self.deadline
                                .saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, i32::MAX as u128) as i32;
                        let poll_ms = if self.halt.is_some() {
                            remaining_ms.min(20)
                        } else {
                            remaining_ms
                        };
                        let mut pfd = libc::pollfd {
                            fd: self.inner.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        // SAFETY: Valid pollfd pointing to open non-blocking stdin fd.
                        let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
                        if rc < 0 {
                            let err = io::Error::last_os_error();
                            if err.kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            return Err(err);
                        }
                        if rc == 0 {
                            continue;
                        }
                        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "guest helper stdin closed",
                            ));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut writer = BorrowedTimedWriter {
        inner: stdin,
        deadline,
        halt,
    };
    write_request(&mut writer, op, req_id, payload)
}

fn read_response_timed(
    stdout: &mut ChildStdout,
    deadline: Instant,
    halt: Option<&Halt>,
) -> io::Result<super::protocol::ResponseFrame> {
    struct BorrowedTimed<'a> {
        inner: &'a mut ChildStdout,
        deadline: Instant,
        halt: Option<&'a Halt>,
    }
    impl Read for BorrowedTimed<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                if self.halt.is_some_and(Halt::is_set) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "guest helper read cancelled",
                    ));
                }
                let now = Instant::now();
                if now >= self.deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "guest helper read timed out",
                    ));
                }
                let remaining_ms = self
                    .deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, i32::MAX as u128) as i32;
                let poll_ms = if self.halt.is_some() {
                    remaining_ms.min(20)
                } else {
                    remaining_ms
                };
                let mut pfd = libc::pollfd {
                    fd: self.inner.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: Valid pollfd pointing to open stdout fd.
                let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if rc == 0 {
                    continue;
                }
                return self.inner.read(buf);
            }
        }
    }
    let mut reader = BorrowedTimed {
        inner: stdout,
        deadline,
        halt,
    };
    read_response(&mut reader)
}

impl Drop for GuestClient {
    fn drop(&mut self) {
        self.cleanup(false);
    }
}

fn stage_dex(
    sdk: &Sdk,
    launch: &AndroidLaunch,
    transport_id: u64,
    remote_dex: &str,
) -> Result<(), BackendError> {
    let local_tmp = temp_dex_path(&launch.run_dir)?;
    fs::write(&local_tmp, GUEST_DEX)
        .map_err(|e| BackendError::Failed(format!("cannot write temp guest.dex: {e}")))?;

    let status = sdk
        .adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Transport(transport_id),
        )
        .args(["push"])
        .arg(&local_tmp)
        .arg(remote_dex)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let _ = fs::remove_file(&local_tmp);

    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(BackendError::Failed(format!(
            "adb push guest.dex exited with {s}"
        ))),
        Err(e) => Err(BackendError::Failed(format!(
            "cannot run adb push guest.dex: {e}"
        ))),
    }
}

fn temp_dex_path(run_dir: &std::path::Path) -> Result<PathBuf, BackendError> {
    let token = new_run_token().map_err(|e| BackendError::Failed(e.to_string()))?;
    let base = if run_dir.is_dir() {
        run_dir.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    Ok(base.join(format!(".guest-{token}.dex")))
}

fn remove_remote_dex(sdk: &Sdk, launch: &AndroidLaunch, transport_id: u64, remote_dex: &str) {
    // Only clean up on the guest if the verified emulator process is still alive
    // AND the pinned transport still belongs to this AVD.
    if verify_process(launch.pid, launch.start_us).is_err() {
        return;
    }
    let Ok(verified_tid) = super::ownership::verify_and_pin_adb_transport(sdk, launch) else {
        return;
    };
    if verified_tid != transport_id {
        return;
    }
    let _ = sdk
        .adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Transport(transport_id),
        )
        .args(["shell", "rm", "-f", remote_dex])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
