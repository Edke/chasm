//! Host-side client for the persistent Android shell DEX helper (`GuestHelper`).
//!
//! Stages `guest.dex` to a run-specific path under `/data/local/tmp/`, talks
//! over a framed stdin/stdout pipe (`adb shell -T`), never logs payloads or
//! stderr, and removes the staged DEX on teardown.

use std::fs;
use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use chasm_device_android::host::{AdbTarget, Sdk};
use chasm_run::session_dir::new_run_token;

use super::ownership::AndroidLaunch;
use super::protocol::{
    GuestFocusReply, GuestTreeReply, OP_FOCUS, OP_PING, OP_SET_TEXT, OP_SHUTDOWN, OP_TREE,
    STATUS_OK, SetTextReply, SetTextRequest, read_hello, read_response, write_request,
};
use crate::backend::BackendError;

/// Compiled Dalvik bytecode for `GuestHelper.java`, embedded so Linux/CI builds
/// need no JDK or Android SDK.
const GUEST_DEX: &[u8] = include_bytes!("guest/guest.dex");

pub struct GuestClient {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    generation: u64,
    next_req_id: AtomicU64,
    remote_dex: String,
    sdk: Sdk,
    launch: AndroidLaunch,
}

impl GuestClient {
    /// Stages `guest.dex` onto the emulator and launches `GuestHelper`.
    pub fn start(sdk: &Sdk, launch: &AndroidLaunch) -> Result<Self, BackendError> {
        let token = new_run_token().map_err(|e| BackendError::Failed(e.to_string()))?;
        let remote_dex = format!("/data/local/tmp/chasm-guest-{token}.dex");

        stage_dex(sdk, launch, &remote_dex)?;

        let shell_cmd = format!("CLASSPATH={remote_dex} app_process / GuestHelper");
        let mut cmd = sdk.adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Serial(&launch.adb_serial),
        );
        cmd.args(["shell", "-T", &shell_cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|e| {
            remove_remote_dex(sdk, launch, &remote_dex);
            BackendError::Failed(format!("cannot start guest helper: {e}"))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            remove_remote_dex(sdk, launch, &remote_dex);
            BackendError::Failed("guest helper stdin missing".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            remove_remote_dex(sdk, launch, &remote_dex);
            BackendError::Failed("guest helper stdout missing".to_owned())
        })?;

        let mut reader = BufReader::new(stdout);
        let generation = match read_hello(&mut reader) {
            Ok(generation) => generation,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                remove_remote_dex(sdk, launch, &remote_dex);
                return Err(BackendError::Failed(format!(
                    "guest helper handshake failed: {e}"
                )));
            }
        };

        Ok(Self {
            child,
            stdin: BufWriter::new(stdin),
            stdout: reader,
            generation,
            next_req_id: AtomicU64::new(1),
            remote_dex,
            sdk: Sdk {
                root: sdk.root.clone(),
                emulator: sdk.emulator.clone(),
                adb: sdk.adb.clone(),
                avdmanager: sdk.avdmanager.clone(),
                apkanalyzer: sdk.apkanalyzer.clone(),
            },
            launch: launch.clone(),
        })
    }

    #[allow(dead_code)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[allow(dead_code)]
    pub fn ping(&mut self) -> Result<(), BackendError> {
        let _ = self.call(OP_PING, &[])?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn focus(&mut self) -> Result<GuestFocusReply, BackendError> {
        let payload = self.call(OP_FOCUS, &[])?;
        serde_json::from_slice(&payload)
            .map_err(|e| BackendError::Failed(format!("invalid guest focus reply: {e}")))
    }

    pub fn tree(&mut self, fresh: bool) -> Result<GuestTreeReply, BackendError> {
        let flag = [u8::from(fresh)];
        let payload = self.call(OP_TREE, &flag)?;
        serde_json::from_slice(&payload)
            .map_err(|e| BackendError::Failed(format!("invalid guest tree reply: {e}")))
    }

    /// Sends text over the private stdin pipe for `ACTION_SET_TEXT`. Never
    /// logs `text`.
    pub fn set_text(
        &mut self,
        text: &str,
        replace: bool,
        key: Option<u64>,
    ) -> Result<(), BackendError> {
        let req = SetTextRequest { text, replace, key };
        let body = serde_json::to_vec(&req)
            .map_err(|e| BackendError::Failed(format!("cannot encode text request: {e}")))?;
        let payload = self.call(OP_SET_TEXT, &body)?;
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

    /// Cleanly disconnects `UiAutomation`, stops the process, and removes the
    /// staged DEX file.
    pub fn shutdown(mut self) {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let _ = write_request(&mut self.stdin, OP_SHUTDOWN, req_id, &[]);
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_remote_dex(&self.sdk, &self.launch, &self.remote_dex);
    }

    fn call(&mut self, op: u16, payload: &[u8]) -> Result<Vec<u8>, BackendError> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        write_request(&mut self.stdin, op, req_id, payload)
            .map_err(|e| BackendError::Failed(format!("guest helper write failed: {e}")))?;
        let frame = read_response(&mut self.stdout)
            .map_err(|e| BackendError::Failed(format!("guest helper read failed: {e}")))?;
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

impl Drop for GuestClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_remote_dex(&self.sdk, &self.launch, &self.remote_dex);
    }
}

fn stage_dex(sdk: &Sdk, launch: &AndroidLaunch, remote_dex: &str) -> Result<(), BackendError> {
    let local_tmp = temp_dex_path(&launch.run_dir)?;
    fs::write(&local_tmp, GUEST_DEX)
        .map_err(|e| BackendError::Failed(format!("cannot write temp guest.dex: {e}")))?;

    let status = sdk
        .adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Serial(&launch.adb_serial),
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

fn remove_remote_dex(sdk: &Sdk, launch: &AndroidLaunch, remote_dex: &str) {
    let _ = sdk
        .adb_command(
            &launch.launch_home,
            &launch.avd_home,
            launch.adb_port,
            AdbTarget::Serial(&launch.adb_serial),
        )
        .args(["shell", "rm", "-f", remote_dex])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Checks if an IO error likely means the pipe closed.
#[allow(dead_code)]
pub fn is_disconnected(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
    )
}
