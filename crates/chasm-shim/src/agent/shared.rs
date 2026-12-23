//! `chasm-shim --agent <session-dir>`: runs an agent CLI on pipes, spools its
//! output, and serves the spool and the child's stdin over a Unix socket.
//!
//! The shim outlives chasmd and the UI. It never stops reading the child's
//! output, attached or not, and it logs every `Write` to `in.log` before
//! the child sees it, so a restarted chasmd can tell what reached the child
//! (see [`crate::session_dir`] for the files).
//!
//! # Threads
//!
//! - main: startup, then waits for the child and shuts down;
//! - stdout and stderr drains: append to `out.bin` and `err.bin`;
//! - flusher: syncs the spool at most once a second;
//! - stdin writer: writes accepted `Write`s to the child in order;
//! - acceptor, plus a reader and a writer per connection.
//!
//! Connection writers read `Data` back from `out.bin` at their own cursor,
//! so a slow client never holds up the drain and replay from an offset runs
//! straight into live output. Only replies to requests are queued, at most
//! [`MAX_EVENTS`] per connection: a client that keeps sending without
//! reading is disconnected (see [`queue`]). `out.bin` is never reclaimed,
//! so `HelloAck::out_start` is always 0. `Ack` is ignored: the exit is
//! finalized once output is drained and synced.
//!
//! Locks are taken in the order `in_log`, `redactor`, `spool`, `state`. Holding
//! `in_log` serializes the write path with controller takeover and with the
//! child's exit: once a new controller has its `HelloAck`, or `exit.json` is
//! being written, no earlier `Write` can still be on its way into `in.log`.

use chasm_core::ipc::IpcStream;
use chasm_core::os::FileExt;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use chasm_shim_protocol::{
    Event, Features, MAX_WRITE, PROTOCOL, Refusal, Request, Role, ShimKind, WriteState, encode_msg,
    write_msg,
};
use memchr::memmem;

use crate::common::{
    self, BUILD_ID, CLIENT_GRACE, DRAIN_GRACE, Hello, MAX_EVENTS, Roles, SOCKET_WRITE_TIMEOUT,
    Service, Startup, close_behind, now_us, refused,
};
#[cfg(unix)]
use crate::common::{signal_group, wait_exited};
use chasm_run::procs;
#[cfg(unix)]
use chasm_run::sample;
use chasm_run::session_dir::{
    self, ChildInfo, ERR, EXIT, ExitInfo, IN_LOG, INTENT, IdxRecord, InRecord, Intent, OUT,
    OUT_IDX, RUN_TOKEN_ENV, SPOOL_BROKEN, SpoolBroken,
};

const CHUNK: usize = 64 * 1024;
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// Bytes of accepted writes that may wait for the child to read them. A
/// write that would go over is refused as `Unavailable`, for the sender to
/// try again later, unless nothing waits.
const STDIN_BUDGET: usize = 8 << 20;

/// Runs the shim for the session in `dir` until its child has exited and
/// `exit.json` is written.
pub fn run(dir: &Path) -> Result<(), String> {
    let startup = Startup::begin(dir, ShimKind::Agent)?;
    let listener = startup
        .socket
        .listener
        .try_clone()
        .map_err(|e| e.to_string())?;
    let files = SpoolFiles::open(dir, &startup.intent.sync_markers)?;
    #[cfg(windows)]
    let job = procs::Job::create(&startup.intent.run_token)
        .map_err(|e| format!("cannot create job: {e}"))?;
    let (mut child, info) = spawn(
        dir,
        &startup.intent,
        startup.boot_uuid.clone(),
        #[cfg(windows)]
        &job,
    )?;
    #[cfg(unix)]
    let child_pid = info.pid;

    let (stdin_tx, stdin_rx) = mpsc::channel();
    let shim = Arc::new(Shim {
        dir: dir.to_owned(),
        redactor: Mutex::new(crate::redact::Redactor::new(&startup.intent.redact)),
        intent: startup.intent,
        info,
        out_file: files.out_read,
        idx_file: files.idx_sync,
        err_file: files.err_sync,
        spool: Mutex::new(files.spool),
        in_log: Mutex::new(files.in_log),
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
        stdin_tx: Mutex::new(Some(stdin_tx)),
        stdin_queued: AtomicUsize::new(0),
        private: AtomicBool::new(false),
        private_claude: AtomicBool::new(false),
        #[cfg(unix)]
        strays: Mutex::new(Vec::new()),
        #[cfg(windows)]
        job,
    });

    let (done_tx, done_rx) = mpsc::channel();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    for task in [
        Box::new({
            let shim = shim.clone();
            move || shim.drain(stdout, Stream::Out)
        }) as Box<dyn FnOnce() + Send>,
        Box::new({
            let shim = shim.clone();
            move || shim.drain(stderr, Stream::Err)
        }),
        Box::new({
            let shim = shim.clone();
            move || shim.write_stdin(stdin, stdin_rx)
        }),
    ] {
        let done_tx = done_tx.clone();
        thread::spawn(move || {
            task();
            let _ = done_tx.send(());
        });
    }
    thread::spawn({
        let shim = shim.clone();
        move || shim.flush_periodically()
    });
    thread::spawn({
        let shim = shim.clone();
        move || common::accept(shim, listener)
    });

    // Wait without reaping, so `Signal` can't reach a reused group: it
    // checks `child_exited`, which is set before the child is reaped.
    #[cfg(windows)]
    let status = child
        .wait()
        .map_err(|e| format!("cannot wait for the child: {e}"))?;
    #[cfg(unix)]
    wait_exited(child_pid).map_err(|e| format!("cannot wait for the child: {e}"))?;
    shim.child_exited();
    #[cfg(unix)]
    let status = child
        .wait()
        .map_err(|e| format!("cannot reap the child: {e}"))?;
    shim.finish(status, done_rx)?;
    drop(startup.socket);
    drop(startup.lock);
    Ok(())
}

fn spawn(
    dir: &Path,
    intent: &Intent,
    boot_uuid: String,
    #[cfg(windows)] job: &procs::Job,
) -> Result<(Child, ChildInfo), String> {
    let (program, args) = intent
        .argv
        .split_first()
        .ok_or_else(|| format!("{INTENT} has an empty argv"))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(&intent.env)
        .env(RUN_TOKEN_ENV, &intent.run_token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &intent.cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(unix)]
    // SAFETY: reset_child_signals is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            common::reset_child_signals();
            Ok(())
        });
    }
    common::spawn_recorded(
        dir,
        command,
        intent,
        boot_uuid,
        #[cfg(windows)]
        job,
    )
}

/// The session's files, opened before the child starts so nothing fallible
/// is left between spawning it and serving it.
struct SpoolFiles {
    spool: Spool,
    in_log: InLog,
    /// Handles for reading `out.bin` and syncing the spool without the
    /// spool lock.
    out_read: File,
    idx_sync: File,
    err_sync: File,
}

impl SpoolFiles {
    /// Opens the files of a fresh session, syncing after a stdout line
    /// with one of `markers`.
    fn open(dir: &Path, markers: &[String]) -> Result<Self, String> {
        let open = |name: &str| -> Result<File, String> {
            let file = session_dir::open_append(&dir.join(name))
                .map_err(|e| format!("cannot open {name}: {e}"))?;
            match file.metadata() {
                Ok(m) if m.len() == 0 => Ok(file),
                Ok(_) => Err(format!("{name} is not empty in a session that never ran")),
                Err(e) => Err(format!("cannot stat {name}: {e}")),
            }
        };
        let clone = |file: &File| file.try_clone().map_err(|e| e.to_string());
        let (out, err, idx, in_log) = (open(OUT)?, open(ERR)?, open(OUT_IDX)?, open(IN_LOG)?);
        Ok(Self {
            out_read: clone(&out)?,
            idx_sync: clone(&idx)?,
            err_sync: clone(&err)?,
            spool: Spool {
                out,
                err,
                idx,
                out_end: 0,
                idx_len: 0,
                marked: MarkerScan::new(markers),
                obs_seq: 0,
                dirty: false,
                synced_out: 0,
                broken: None,
                broken_recorded: false,
                closed: false,
            },
            in_log: InLog {
                file: in_log,
                len: 0,
                states: HashMap::new(),
                unlogged: VecDeque::new(),
                torn: None,
            },
        })
    }
}

struct Shim {
    dir: PathBuf,
    intent: Intent,
    info: ChildInfo,
    out_file: File,
    idx_file: File,
    err_file: File,
    spool: Mutex<Spool>,
    in_log: Mutex<InLog>,
    state: Mutex<State>,
    /// Signaled on every change to `state` a connection writer or `finish`
    /// may wait on.
    changed: Condvar,
    /// `None` once the child has exited.
    stdin_tx: Mutex<Option<Sender<StdinWrite>>>,
    /// What the writes sent to the stdin writer and not yet written count
    /// ([`stdin_cost`]), within [`STDIN_BUDGET`]. Raised under the `in.log`
    /// lock.
    stdin_queued: AtomicUsize,
    /// Once a private request goes out, late replies must remain private
    /// for the rest of the run, even across a controller replacement.
    private: AtomicBool,
    private_claude: AtomicBool,
    /// Hold from a change in pending requests through the corresponding
    /// spool append. A reply or interrupt cannot overtake the opening marker.
    redactor: Mutex<crate::redact::Redactor>,
    /// The child's descendants outside its process group when it was last
    /// signaled, such as the tool commands agy starts in sessions of
    /// their own: they outlive the child and lose their ancestry with it,
    /// so `finish` ends them by this list.
    #[cfg(unix)]
    strays: Mutex<Vec<sample::Proc>>,
    #[cfg(windows)]
    job: procs::Job,
}

/// What a queued write counts against [`STDIN_BUDGET`]: its bytes, and
/// one for the write, so empty ones count too.
fn stdin_cost(payload: &[u8]) -> usize {
    payload.len() + 1
}

/// An accepted write for the stdin writer: its `req_id` and payload.
type StdinWrite = (Option<u128>, Vec<u8>, Option<Settlement>);
struct Settlement {
    controller: u64,
    expires_us: u64,
    rpc: String,
    handle: String,
    outcome: String,
}

/// The output files. `out_end` here leads `State::out_end`: bytes are
/// written here first, then published.
struct Spool {
    out: File,
    err: File,
    idx: File,
    out_end: u64,
    idx_len: u64,
    /// Whether the stdout line in progress has a sync marker.
    marked: MarkerScan,
    /// Last observation number handed out, shared by `out.idx` and `in.log`.
    /// A number is taken and its record appended under the spool lock, and
    /// given back if the append fails, so the records hold every number up
    /// to this one, and a reader that sees one has every earlier one.
    obs_seq: u64,
    dirty: bool,
    /// How much of `out.bin` and its index is known to be on disk.
    synced_out: u64,
    /// `out.bin` or `out.idx` failed to take a write or a sync. Later stdout is read
    /// and dropped, so the child never blocks on a full pipe, and writes
    /// are refused: the sender couldn't see their effect.
    broken: Option<SpoolBroken>,
    /// `broken` is in [`SPOOL_BROKEN`].
    broken_recorded: bool,
    /// Set at shutdown; output read after it is dropped.
    closed: bool,
}

impl Spool {
    fn next_obs(&mut self) -> u64 {
        self.obs_seq += 1;
        self.obs_seq
    }

    /// Appends stdout bytes and an index record per completed line. Returns
    /// whether a line with a sync marker completed, which calls for a sync. On a
    /// failed write, cuts both files back to their last complete state.
    fn append_out(&mut self, bytes: &[u8]) -> bool {
        if self.broken.is_some() {
            return false;
        }
        let (wall_ms, mono_ns) = (now_us() / 1000, mono_ns());
        let mut idx = Vec::new();
        let mut result = false;
        let mut scan = self.marked.clone();
        let mut obs_seq = self.obs_seq;
        let mut line_start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                result |= scan.finish_line(&bytes[line_start..i]);
                line_start = i + 1;
                obs_seq += 1;
                let record = IdxRecord {
                    out_offset: self.out_end + i as u64 + 1,
                    wall_ms,
                    mono_ns,
                    obs_seq,
                };
                idx.extend(encode_msg(&record).expect("index records encode"));
            }
        }
        scan.feed(&bytes[line_start..]);
        let written = self
            .out
            .write_all(bytes)
            .and_then(|()| self.idx.write_all(&idx));
        if let Err(e) = written {
            log!("cannot append stdout, dropping further output: {e}");
            let _ = self.out.set_len(self.out_end);
            let _ = self.idx.set_len(self.idx_len);
            self.broken = Some(SpoolBroken {
                out_offset: self.out_end,
                error: e.to_string(),
            });
            return false;
        }
        self.marked = scan;
        self.obs_seq = obs_seq;
        self.out_end += bytes.len() as u64;
        self.idx_len += idx.len() as u64;
        self.dirty = true;
        result
    }

    fn append_err(&mut self, bytes: &[u8]) {
        if let Err(e) = self.err.write_all(bytes) {
            log!("cannot append to {ERR}: {e}");
        }
        self.dirty = true;
    }
}

/// Finds any of the intent's sync markers (see
/// [`Intent::sync_markers`]) in a line fed in pieces.
#[derive(Clone)]
struct MarkerScan {
    markers: Arc<[memmem::Finder<'static>]>,
    /// The longest marker's length less one: the most of a line's end that
    /// can start a match.
    keep: usize,
    /// The line's last bytes, too few to hold a marker, which may start one.
    tail: Vec<u8>,
    found: bool,
}

impl MarkerScan {
    fn new(markers: &[String]) -> Self {
        let markers: Arc<[memmem::Finder<'static>]> = markers
            .iter()
            .filter(|m| !m.is_empty())
            .map(|m| memmem::Finder::new(m.as_bytes()).into_owned())
            .collect();
        let keep = markers
            .iter()
            .map(|m| m.needle().len() - 1)
            .max()
            .unwrap_or(0);
        Self {
            markers,
            keep,
            tail: Vec::new(),
            found: false,
        }
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        self.markers.iter().any(|m| m.find(bytes).is_some())
    }

    fn feed(&mut self, bytes: &[u8]) {
        if self.found || bytes.is_empty() || self.markers.is_empty() {
            return;
        }
        if self.tail.is_empty() {
            if self.matches(bytes) {
                self.found = true;
                return;
            }
            if self.keep > 0 {
                let keep = bytes.len().min(self.keep);
                self.tail.extend_from_slice(&bytes[bytes.len() - keep..]);
            }
            return;
        }
        // Any match straddling `tail` and `bytes` ends within `keep` bytes of
        // `bytes`, so only that prefix is joined onto `tail`.
        let bridge = bytes.len().min(self.keep);
        self.tail.extend_from_slice(&bytes[..bridge]);
        if self.matches(&self.tail) || (bytes.len() > bridge && self.matches(bytes)) {
            self.found = true;
            self.tail.clear();
            return;
        }
        if bytes.len() >= self.keep {
            self.tail.clear();
            self.tail
                .extend_from_slice(&bytes[bytes.len() - self.keep..]);
        } else if self.tail.len() > self.keep {
            let drop = self.tail.len() - self.keep;
            self.tail.copy_within(drop.., 0);
            self.tail.truncate(self.keep);
        }
    }

    /// Feeds the rest of a line and returns whether the line had a marker;
    /// starts the next line.
    fn finish_line(&mut self, bytes: &[u8]) -> bool {
        if !self.found && !bytes.is_empty() && !self.markers.is_empty() {
            if self.tail.is_empty() {
                self.found = self.matches(bytes);
            } else {
                self.feed(bytes);
            }
        }
        self.end_line()
    }

    /// Whether the line just ended had a marker; starts the next line.
    fn end_line(&mut self) -> bool {
        self.tail.clear();
        std::mem::take(&mut self.found)
    }
}

struct InLog {
    file: File,
    len: u64,
    /// The state of every `req_id` as logged: a write stays `Accepted`
    /// until its outcome's record is in.
    states: HashMap<u128, WriteState>,
    /// Outcomes of writes to the child whose record couldn't be appended
    /// yet, in order. Only the append is tried again, never the write.
    unlogged: VecDeque<(u128, WriteState)>,
    /// Why the file couldn't be cut back after a failed append: it may end
    /// in part of a record, so nothing more goes in.
    torn: Option<String>,
}

impl InLog {
    /// Appends and syncs one record. On failure, cuts the file back so a
    /// partial record can't be followed by later ones.
    fn append(&mut self, record: &InRecord) -> io::Result<()> {
        if let Some(torn) = &self.torn {
            return Err(io::Error::other(format!("{IN_LOG} is torn: {torn}")));
        }
        let frame = encode_msg(record).map_err(io::Error::other)?;
        let result = self
            .file
            .write_all(&frame)
            .and_then(|()| self.file.sync_data());
        match result {
            Ok(()) => {
                self.len += frame.len() as u64;
                Ok(())
            }
            Err(e) => {
                if let Err(cut) = self.file.set_len(self.len) {
                    self.torn = Some(format!("{e}, then cannot cut it back: {cut}"));
                }
                Err(e)
            }
        }
    }
}

#[derive(Default)]
struct State {
    /// Published length of `out.bin`.
    out_end: u64,
    child_exited: bool,
    exit: Option<ExitInfo>,
    roles: Roles,
    conns: HashMap<u64, Conn>,
}

struct Conn {
    features: Features,
    private_id: Option<String>,
    /// Events for the connection's writer, sent before any `Data`.
    events: VecDeque<Event>,
    /// Next `out.bin` offset to send, once the client has attached.
    cursor: Option<u64>,
    /// Bumped by every `Attach`, so a chunk read for an earlier one doesn't
    /// move the new cursor.
    attach_gen: u64,
    /// Send what is queued, then close. Nothing more is queued.
    closing: bool,
    exit_sent: bool,
    /// The connection's socket, to cut off a client that falls behind
    /// while its writer is blocked sending to it.
    socket: Option<IpcStream>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Out,
    Err,
}

impl Shim {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Syncs `out.bin` before `out.idx`, outside the spool lock. Output
    /// that fails to sync may be lost, so the spool breaks where the last
    /// sync left off.
    fn sync_spool(&self) {
        let end = self.spool.lock().unwrap().out_end;
        let mut failed = None;
        for (name, file) in [
            (OUT, &self.out_file),
            (OUT_IDX, &self.idx_file),
            (ERR, &self.err_file),
        ] {
            if let Err(e) = file.sync_data() {
                log!("cannot sync {name}: {e}");
                if name != ERR && failed.is_none() {
                    failed = Some(format!("cannot sync {name}: {e}"));
                }
            }
        }
        let mut spool = self.spool.lock().unwrap();
        match failed {
            None => spool.synced_out = spool.synced_out.max(end),
            Some(error) if spool.broken.is_none() => {
                spool.broken = Some(SpoolBroken {
                    out_offset: spool.synced_out,
                    error,
                });
            }
            Some(_) => {}
        }
    }

    fn unexpired(expires_us: u64) -> bool {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|now| now.as_micros() < u128::from(expires_us))
    }

    fn private_failure(id: &str) -> Event {
        let reply = serde_json::json!({"id":id,"error":true});
        Event::Private(chasm_shim_protocol::PrivateLine(
            reply.to_string().into_bytes(),
        ))
    }

    fn publish_end(&self, end: u64) {
        let mut st = self.state();
        st.out_end = st.out_end.max(end);
        self.changed.notify_all();
    }

    fn private_result(&self, id: u64, rpc: &str, result: serde_json::Value) {
        let frame = serde_json::json!({"id":rpc,"result":result});
        self.reply(
            id,
            Event::Private(chasm_shim_protocol::PrivateLine(
                frame.to_string().into_bytes(),
            )),
        );
    }

    fn interaction(&self, id: u64, rpc: &str, handle: &str, frame: &serde_json::Value) {
        let st = self.state();
        if st.roles.controller != Some(id)
            || st.child_exited
            || !st
                .conns
                .get(&id)
                .is_some_and(|c| c.features.contains(Features::INTERACTIONS))
        {
            drop(st);
            return self.reply(id, Self::private_failure(rpc));
        }
        drop(st);
        let mut redactor = self.redactor.lock().unwrap();
        let pending = &mut redactor.interactions;
        if frame["revoke"] == true {
            if pending.delivering.get(handle).is_some_and(|id| id == rpc) {
                pending.delivering.remove(handle);
            }
            return;
        }
        let Some(request) = pending.pending.get(handle) else {
            return self.reply(id, Self::private_failure(rpc));
        };
        let Some(outcome) = frame["outcome"].as_str() else {
            return self.private_result(id, rpc, request.clone());
        };
        let expires_us = frame["expires_us"].as_u64().unwrap_or_default();
        if !frame["reply"].is_object() || !Self::unexpired(expires_us) {
            return self.reply(id, Self::private_failure(rpc));
        }
        let mut bytes = frame["reply"].to_string().into_bytes();
        bytes.push(b'\n');
        let cost = stdin_cost(&bytes);
        if pending.delivering.contains_key(handle)
            || !matches!(outcome, "accept" | "decline" | "cancel")
            || bytes.len() > MAX_WRITE
            || self.stdin_queued.load(Ordering::Relaxed) + cost > STDIN_BUDGET
        {
            return self.reply(id, Self::private_failure(rpc));
        }
        self.stdin_queued.fetch_add(cost, Ordering::Relaxed);
        pending.delivering.insert(handle.to_owned(), rpc.to_owned());
        let settlement = Settlement {
            controller: id,
            expires_us,
            rpc: rpc.to_owned(),
            handle: handle.to_owned(),
            outcome: outcome.to_owned(),
        };
        self.stdin_tx
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send((None, bytes, Some(settlement)))
            .expect("stdin open under in.log lock");
    }

    fn drain(&self, mut pipe: impl Read, stream: Stream) {
        let mut buf = vec![0; CHUNK];
        let claude = self
            .intent
            .redact
            .iter()
            .any(|r| r.when == "/response/pending_elicitation_requests");
        let mut stderr = crate::redact::ClaudeInputError::default();
        let mut redacting = stream == Stream::Out && self.redactor.lock().unwrap().active();
        let mut partial = false;
        loop {
            let (n, ended) = match pipe.read(&mut buf) {
                Ok(0) => (0, true),
                Ok(n) => (n, false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    log!("cannot read the child's output: {e}");
                    (0, true)
                }
            };
            let mut data = std::borrow::Cow::Borrowed(&buf[..n]);
            if stream == Stream::Err && (claude || self.private_claude.load(Ordering::Acquire)) {
                data = std::borrow::Cow::Owned(stderr.feed(&data, ended));
            }
            if stream == Stream::Out && !redacting && self.private.load(Ordering::Acquire) {
                // A line already being spooled predates the request. Finish
                // it unmodified before switching to whole-line inspection.
                let split = if partial {
                    buf[..n].iter().position(|&b| b == b'\n').map(|i| i + 1)
                } else {
                    Some(0)
                };
                if let Some(start) = split {
                    redacting = true;
                    data = std::borrow::Cow::Borrowed(&buf[start..n]);
                }
            }
            let mut guard = redacting.then(|| self.redactor.lock().unwrap());
            if let Some(redactor) = guard.as_mut() {
                // Lines are spooled once whole, cut down by their rule.
                let mut out = buf[..n - data.len()].to_vec();
                out.extend(redactor.feed(&data));
                if ended {
                    out.extend(redactor.finish());
                    let closed = redactor.interactions.disconnect();
                    if !closed.is_empty() && !out.is_empty() && !out.ends_with(b"\n") {
                        out.push(b'\n');
                    }
                    out.extend(closed);
                }
                let refusals = std::mem::take(&mut redactor.interactions.refusals);
                if !refusals.is_empty() {
                    let cost = stdin_cost(&refusals);
                    let tx = self.stdin_tx.lock().unwrap();
                    if let Some(tx) = tx.as_ref() {
                        // Allow one bounded batch of refusals beyond the normal
                        // write budget. Report a gap if the provider keeps flooding.
                        if self.stdin_queued.load(Ordering::Relaxed) + cost
                            <= STDIN_BUDGET + MAX_WRITE
                        {
                            self.stdin_queued.fetch_add(cost, Ordering::Relaxed);
                            tx.send((None, refusals, None)).expect("stdin open");
                        } else {
                            let mut spool = self.spool.lock().unwrap();
                            let out_offset = spool.out_end;
                            spool.broken.get_or_insert(SpoolBroken {
                                out_offset,
                                error: "provider request overflow".into(),
                            });
                            drop(spool);
                            self.record_broken();
                        }
                    }
                }
                for (reply, line) in redactor.private.drain(..) {
                    let mut st = self.state();
                    if let Some(id) = st.roles.controller
                        && let Some(conn) = st.conns.get_mut(&id)
                        && conn.features.contains(Features::PRIVATE_RPC)
                    {
                        if let Some(req) = reply {
                            if conn.private_id.as_ref() != Some(&req) {
                                continue;
                            }
                            conn.private_id = None;
                        }
                        queue(&mut st, id, Event::Private(line));
                        self.changed.notify_all();
                    }
                }
                data = std::borrow::Cow::Owned(out);
            } else {
                partial = !data.ends_with(b"\n");
            }
            if data.is_empty() {
                if ended {
                    return;
                }
                continue;
            }
            let mut spool = self.spool.lock().unwrap();
            if spool.closed {
                return;
            }
            match stream {
                Stream::Err => spool.append_err(&data),
                Stream::Out => {
                    let result = spool.append_out(&data);
                    drop(guard);
                    let end = spool.out_end;
                    if result {
                        spool.dirty = false;
                    }
                    drop(spool);
                    if result {
                        self.sync_spool();
                    }
                    self.record_broken();
                    self.publish_end(end);
                }
            }
            if ended {
                return;
            }
        }
    }

    fn flush_periodically(&self) {
        loop {
            thread::sleep(FLUSH_INTERVAL);
            self.log_outcomes(&mut self.in_log.lock().unwrap());
            let mut spool = self.spool.lock().unwrap();
            if spool.closed {
                return;
            }
            let dirty = std::mem::take(&mut spool.dirty);
            drop(spool);
            if dirty {
                self.sync_spool();
            }
            self.record_broken();
        }
    }

    /// Breaks the spool if `in.log` is torn, so the run reports it: no
    /// write can be logged any more. Returns whether it broke it now, for
    /// the caller to record once it lets go of the spool.
    fn break_if_torn(&self, log: &InLog, spool: &mut Spool) -> bool {
        let Some(torn) = &log.torn else {
            return false;
        };
        if spool.broken.is_some() {
            return false;
        }
        spool.broken = Some(SpoolBroken {
            out_offset: spool.out_end,
            error: format!("{IN_LOG}: {torn}"),
        });
        true
    }

    /// Writes [`SPOOL_BROKEN`] if the spool broke and it isn't written yet.
    /// Retried by the flusher until it succeeds.
    fn record_broken(&self) {
        let broken = {
            let spool = self.spool.lock().unwrap();
            match &spool.broken {
                Some(broken) if !spool.broken_recorded => broken.clone(),
                _ => return,
            }
        };
        match session_dir::write_json_atomic(&self.dir, SPOOL_BROKEN, &broken) {
            Ok(()) => self.spool.lock().unwrap().broken_recorded = true,
            Err(e) => log!("cannot write {SPOOL_BROKEN}: {e}"),
        }
    }

    fn publish_resolution(&self, marker: &[u8]) {
        let mut spool = self.spool.lock().unwrap();
        if !spool.closed {
            spool.append_out(marker);
            let end = spool.out_end;
            drop(spool);
            self.record_broken();
            self.publish_end(end);
        }
    }

    /// Keep the request revocable even while a full pipe stalls a large
    /// form answer. No lock is held while waiting for capacity. A torn JSON
    /// frame must never be completed by the next write.
    fn settle(&self, stdin: &mut Option<ChildStdin>, bytes: &[u8], s: &Settlement) -> bool {
        #[cfg(unix)]
        use std::os::fd::AsRawFd;
        let Some(pipe) = stdin.as_mut() else {
            return false;
        };
        #[cfg(unix)]
        let fd = pipe.as_raw_fd();
        #[cfg(unix)]
        // SAFETY: this thread is the sole owner of the live pipe descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        #[cfg(unix)]
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return false;
        }
        #[cfg(unix)]
        let atomic = libc::PIPE_BUF;
        #[cfg(windows)]
        let atomic = 4096;
        #[cfg(windows)]
        if !pipe_mode(pipe, windows_sys::Win32::System::Pipes::PIPE_NOWAIT) {
            return false;
        }
        let mut sent = 0;
        let mut resolved = false;
        loop {
            let mut redactor = self.redactor.lock().unwrap();
            let requests = &mut redactor.interactions;
            let spool = self.spool.lock().unwrap();
            let st = self.state();
            if st.roles.controller != Some(s.controller)
                || st.child_exited
                || spool.closed
                || spool.broken.is_some()
                || !Self::unexpired(s.expires_us)
                || requests.delivering.get(&s.handle) != Some(&s.rpc)
                || !requests.pending.contains_key(&s.handle)
            {
                break;
            }
            // Keep the closing brace and newline together in one atomic pipe write.
            let end = if bytes.len() - sent <= atomic {
                bytes.len()
            } else {
                bytes.len() - 2
            };
            match pipe.write(&bytes[sent..end]) {
                Ok(0) if cfg!(windows) => {
                    drop(st);
                    drop(spool);
                    drop(redactor);
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(0) => break,
                Ok(n) => {
                    sent += n;
                    if sent == bytes.len() {
                        requests.pending.remove(&s.handle);
                        drop(st);
                        drop(spool);
                        self.publish_resolution(&crate::redact::marker(&s.handle, &s.outcome));
                        resolved = true;
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    drop(st);
                    drop(spool);
                    drop(redactor);
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        // SAFETY: the pipe stays open through restoration of its original flags.
        #[cfg(unix)]
        let failed = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) } < 0;
        #[cfg(windows)]
        let failed = !pipe_mode(pipe, windows_sys::Win32::System::Pipes::PIPE_WAIT);
        if failed || (sent > 0 && !resolved) {
            stdin.take();
        }
        resolved
    }

    /// Writes accepted payloads to the child in order and logs the outcome.
    fn write_stdin(&self, stdin: ChildStdin, rx: mpsc::Receiver<StdinWrite>) {
        let mut stdin = Some(stdin);
        for (req_id, bytes, settlement) in rx {
            // Recheck at the head of the queue. A cancellation or a controller
            // replacement can overtake a write while the child's pipe is full.
            let written = if let Some(s) = settlement {
                let ok = self.settle(&mut stdin, &bytes, &s);
                let mut redactor = self.redactor.lock().unwrap();
                let delivering = &mut redactor.interactions.delivering;
                if delivering.get(&s.handle) == Some(&s.rpc) {
                    delivering.remove(&s.handle);
                }
                drop(redactor);
                self.private_result(
                    s.controller,
                    &s.rpc,
                    if ok {
                        serde_json::json!({})
                    } else {
                        serde_json::Value::Null
                    },
                );
                ok
            } else {
                stdin
                    .as_mut()
                    .is_some_and(|pipe| pipe.write_all(&bytes).is_ok())
            };
            self.stdin_queued
                .fetch_sub(stdin_cost(&bytes), Ordering::Relaxed);
            let Some(req_id) = req_id else { continue };
            let state = if written {
                WriteState::Written
            } else {
                WriteState::Failed
            };
            let mut log = self.in_log.lock().unwrap();
            log.unlogged.push_back((req_id, state));
            self.log_outcomes(&mut log);
        }
    }

    /// Appends the outcomes not yet in `in.log`, in order, and acks each to
    /// the controller once its record is in. Until then the write stays
    /// `Accepted`, so chasmd doesn't settle what a restart would read as
    /// undecided. One that fails is tried again by the flusher; if
    /// `in.log` can't be cut back after a failure, the spool is broken.
    fn log_outcomes(&self, log: &mut InLog) {
        if log.torn.is_some() {
            return;
        }
        while let Some(&(req_id, state)) = log.unlogged.front() {
            let mut spool = self.spool.lock().unwrap();
            // The run's end is out: an outcome now would come after it.
            if spool.closed {
                return;
            }
            let obs_seq = spool.next_obs();
            let record = match state {
                WriteState::Written => InRecord::Written { req_id, obs_seq },
                _ => InRecord::Failed { req_id, obs_seq },
            };
            if let Err(e) = log.append(&record) {
                spool.obs_seq -= 1;
                log!("cannot log write {req_id:#x} as {state:?}: {e}");
                let torn = self.break_if_torn(log, &mut spool);
                drop(spool);
                if torn {
                    self.record_broken();
                }
                return;
            }
            drop(spool);
            log.unlogged.pop_front();
            log.states.insert(req_id, state);
            let mut st = self.state();
            if let Some(id) = st.roles.controller {
                queue(&mut st, id, Event::WriteAck { req_id, state });
                self.changed.notify_all();
            }
        }
    }

    fn reply(&self, id: u64, event: Event) {
        queue(&mut self.state(), id, event);
        self.changed.notify_all();
    }

    fn handle(&self, id: u64, role: Role, request: Request) {
        match request {
            Request::Hello { .. } => unreachable!("common::serve handles a repeated Hello"),
            Request::Attach { from_offset } => {
                let mut st = self.state();
                let out_end = st.out_end;
                if from_offset > out_end {
                    let detail = format!("offset {from_offset} is past the end, {out_end}");
                    queue(&mut st, id, refused(Refusal::BadRequest, None, detail));
                } else if let Some(conn) = st.conns.get_mut(&id)
                    && !conn.closing
                {
                    conn.cursor = Some(from_offset);
                    conn.attach_gen += 1;
                }
                drop(st);
                self.changed.notify_all();
            }
            Request::Private(line) => {
                let Ok(frame) = serde_json::from_slice::<serde_json::Value>(&line.0) else {
                    return;
                };
                let Some(private_id) = frame["id"]
                    .as_str()
                    .or_else(|| frame["request_id"].as_str())
                    .filter(|s| s.starts_with(chasm_shim_protocol::PRIVATE_PREFIX))
                else {
                    return;
                };
                let _log = self.in_log.lock().unwrap();
                if let Some(handle) = frame["chasm_interaction"].as_str() {
                    self.interaction(id, private_id, handle, &frame);
                    return;
                }
                if frame.get("chasm_dialog").is_some() {
                    let allowed = {
                        let st = self.state();
                        st.roles.controller == Some(id)
                            && !st.child_exited
                            && st.conns.get(&id).is_some_and(|c| {
                                c.features.contains(Features::PI_MCP)
                            })
                    };
                    let bytes = if allowed {
                        self.redactor
                            .lock()
                            .unwrap()
                            .pi_mcp
                            .callback_line(
                                private_id,
                                frame["chasm_dialog"].as_str().unwrap_or_default(),
                                frame["value"].as_str(),
                            )
                    } else {
                        None
                    };
                    if let Some(bytes) = bytes {
                        let cost = stdin_cost(&bytes);
                        if bytes.len() <= MAX_WRITE
                            && self.stdin_queued.load(Ordering::Relaxed) + cost <= STDIN_BUDGET
                        {
                            self.state()
                                .conns
                                .get_mut(&id)
                                .unwrap()
                                .private_id = Some(private_id.to_owned());
                            self.private.store(true, Ordering::Release);
                            self.stdin_queued.fetch_add(cost, Ordering::Relaxed);
                            self.stdin_tx
                                .lock()
                                .unwrap()
                                .as_ref()
                                .unwrap()
                                .send((None, bytes, None))
                                .expect("stdin writer runs until child exits");
                            return;
                        }
                    }
                    let failure = Self::private_failure(private_id);
                    queue(&mut self.state(), id, failure);
                    self.changed.notify_all();
                    return;
                }
                if frame["chasm"]["mcp"].is_string() {
                    let allowed = {
                        let st = self.state();
                        st.roles.controller == Some(id)
                            && !st.child_exited
                            && st.conns.get(&id).is_some_and(|c| {
                                c.features.contains(Features::PI_MCP)
                            })
                    };
                    if !allowed
                        || !self
                            .redactor
                            .lock()
                            .unwrap()
                            .pi_mcp
                            .start(private_id, &frame)
                    {
                        let failure = Self::private_failure(private_id);
                        queue(&mut self.state(), id, failure);
                        self.changed.notify_all();
                        return;
                    }
                }
                let mut st = self.state();
                let cost = stdin_cost(&line.0);
                if st.roles.controller == Some(id)
                    && !st.child_exited
                    && st.conns[&id].features.contains(Features::PRIVATE_RPC)
                    && line.0.len() <= MAX_WRITE
                    && self.stdin_queued.load(Ordering::Relaxed) + cost <= STDIN_BUDGET
                {
                    st.conns.get_mut(&id).unwrap().private_id = Some(private_id.to_owned());
                    drop(st);
                    if frame["type"] == "control_request" && self.intent.redact.is_empty() {
                        self.private_claude.store(true, Ordering::Release);
                    }
                    self.private.store(true, Ordering::Release);
                    self.stdin_queued.fetch_add(cost, Ordering::Relaxed);
                    self.stdin_tx
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .send((None, line.0, None))
                        .expect("stdin writer runs until child exits");
                } else {
                    queue(&mut st, id, Self::private_failure(private_id));
                    self.changed.notify_all();
                }
            }
            Request::Write { req_id, bytes } => {
                if role != Role::Controller {
                    let event =
                        refused(Refusal::NotController, Some(req_id), "viewers can't write");
                    self.reply(id, event);
                } else {
                    self.write(id, req_id, bytes);
                }
            }
            Request::SendSignal { .. } => unreachable!("normalized by serve"),
            Request::Signal { sig } => {
                let st = self.state();
                #[cfg(windows)]
                let refusal = if st.roles.controller != Some(id) {
                    Some(refused(Refusal::NotController, None, "not the controller"))
                } else if st.child_exited {
                    Some(refused(Refusal::ChildExited, None, "child exited"))
                } else {
                    if sig == 0 {
                        return;
                    }
                    self.job.terminate().err().map(|e| {
                        refused(
                            Refusal::Unavailable,
                            None,
                            format!("cannot send signal {sig}: {e}"),
                        )
                    })
                };
                #[cfg(unix)]
                let refusal = signal_group(
                    st.roles.controller == Some(id),
                    st.child_exited,
                    self.info.pgid,
                    sig,
                    || self.signal_strays(sig),
                );
                drop(st);
                if let Some(event) = refusal {
                    self.reply(id, event);
                }
            }
            Request::Ack { .. } => {}
            Request::Input(_)
            | Request::Resize { .. }
            | Request::GetRows { .. }
            | Request::Frames { .. }
            | Request::Find(_)
            | Request::Clear
            | Request::SignalForeground { .. } => {
                let event = refused(Refusal::Unsupported, None, "agent shims have no terminal");
                self.reply(id, event);
            }
        }
    }

    /// The `Write` path: deduplicate by `req_id`, log `Accepted` durably,
    /// then hand the bytes to the stdin writer. Acknowledgements are queued
    /// under the `in.log` lock so `Accepted` precedes `Written`.
    fn write(&self, id: u64, req_id: u128, bytes: Vec<u8>) {
        let mut log = self.in_log.lock().unwrap();
        let mut st = self.state();
        let queued = self.stdin_queued.load(Ordering::Relaxed);
        let refusal = if st.roles.controller != Some(id) {
            refused(
                Refusal::NotController,
                Some(req_id),
                "fenced by a newer controller",
            )
        } else if let Some(&state) = log.states.get(&req_id) {
            Event::WriteAck { req_id, state }
        } else if st.child_exited {
            refused(Refusal::ChildExited, Some(req_id), "")
        } else if bytes.len() > MAX_WRITE {
            refused(
                Refusal::BadRequest,
                Some(req_id),
                format!("{} bytes is over the {MAX_WRITE}-byte limit", bytes.len()),
            )
        } else if queued > 0 && queued + stdin_cost(&bytes) > STDIN_BUDGET {
            refused(
                Refusal::Unavailable,
                Some(req_id),
                format!("the agent hasn't read the {queued} bytes already written to it"),
            )
        } else {
            let epoch = st.roles.epoch;
            drop(st);
            let event = self.accept_write(&mut log, epoch, req_id, bytes);
            self.reply(id, event);
            return;
        };
        queue(&mut st, id, refusal);
        drop(st);
        self.changed.notify_all();
    }

    /// Logs a write as accepted and queues it for the child. The caller
    /// holds the `in.log` lock and has checked that the child is running,
    /// which `child_exited` can't change without that lock.
    fn accept_write(&self, log: &mut InLog, epoch: u64, req_id: u128, bytes: Vec<u8>) -> Event {
        let mut redactor = self.redactor.lock().unwrap();
        let mut spool = self.spool.lock().unwrap();
        if let Some(broken) = &spool.broken {
            let detail = format!("the output spool is broken: {}", broken.error);
            drop(spool);
            // A controller reads the marker to settle the write.
            self.record_broken();
            return refused(Refusal::Unavailable, Some(req_id), detail);
        }
        let record = InRecord::Accepted {
            req_id,
            epoch,
            out_offset: spool.out_end,
            obs_seq: spool.next_obs(),
            wall_ms: now_us() / 1000,
            payload: bytes,
        };
        // The output the sender could have seen must outlive the record.
        if let Err(e) = self.out_file.sync_data().and_then(|()| log.append(&record)) {
            spool.obs_seq -= 1;
            let torn = self.break_if_torn(log, &mut spool);
            drop(spool);
            if torn {
                self.record_broken();
            }
            let detail = format!("cannot log the write: {e}");
            return refused(Refusal::Unavailable, Some(req_id), detail);
        }
        drop(spool);
        log.states.insert(req_id, WriteState::Accepted);
        let InRecord::Accepted { payload, .. } = record else {
            unreachable!()
        };
        let (mut replies, markers) = redactor.interactions.interrupt(&payload);
        let payload = if markers.is_empty() {
            payload
        } else {
            self.publish_resolution(&markers);
            replies.extend(payload);
            replies
        };
        let tx = self.stdin_tx.lock().unwrap();
        let tx = tx.as_ref().expect("stdin is open while the child runs");
        self.stdin_queued
            .fetch_add(stdin_cost(&payload), Ordering::Relaxed);
        tx.send((Some(req_id), payload, None))
            .expect("the stdin writer runs until stdin_tx is dropped");
        Event::WriteAck {
            req_id,
            state: WriteState::Accepted,
        }
    }

    /// Sends a connection's queued events, then `out.bin` from its cursor,
    /// then `Exited`, until it closes. `Exited` goes only to a connection
    /// that has attached and been sent every byte up to the final offset,
    /// so `Data` always precedes it. A connection that never attaches is
    /// held by `finish` for [`CLIENT_GRACE`] at most.
    fn stream_events(&self, id: u64, mut stream: IpcStream) {
        enum Next {
            Event(Event),
            Exited(Event),
            Data {
                offset: u64,
                len: usize,
                generation: u64,
            },
            Close,
        }
        let _ = stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT));
        if let Some(conn) = self.state().conns.get_mut(&id) {
            conn.socket = stream.try_clone().ok();
        }
        let mut buf = vec![0; CHUNK];
        loop {
            let next = {
                let mut st = self.state();
                loop {
                    let (out_end, exit) = (st.out_end, st.exit.clone());
                    let Some(conn) = st.conns.get_mut(&id) else {
                        break Next::Close;
                    };
                    if let Some(event) = conn.events.pop_front() {
                        break Next::Event(event);
                    }
                    if conn.closing {
                        break Next::Close;
                    }
                    if let Some(offset) = conn.cursor
                        && offset < out_end
                    {
                        break Next::Data {
                            offset,
                            len: (out_end - offset).min(CHUNK as u64) as usize,
                            generation: conn.attach_gen,
                        };
                    }
                    if let Some(exit) = exit
                        && !conn.exit_sent
                        && conn.cursor.is_some_and(|c| c >= exit.final_offset)
                    {
                        break Next::Exited(Event::Exited {
                            status: exit.status,
                            signal: exit.signal,
                            final_offset: exit.final_offset,
                        });
                    }
                    st = self.changed.wait(st).unwrap();
                }
            };
            let sent = match next {
                Next::Close => break,
                Next::Event(event) => write_msg(&mut stream, &event).is_ok(),
                Next::Exited(event) => {
                    let sent = write_msg(&mut stream, &event).is_ok();
                    if sent && let Some(conn) = self.state().conns.get_mut(&id) {
                        conn.exit_sent = true;
                    }
                    self.changed.notify_all();
                    sent
                }
                Next::Data {
                    offset,
                    len,
                    generation,
                } => {
                    let bytes = &mut buf[..len];
                    let sent = self.out_file.read_exact_at(bytes, offset).is_ok()
                        && write_msg(
                            &mut stream,
                            &Event::Data {
                                offset,
                                bytes: bytes.to_vec(),
                            },
                        )
                        .is_ok();
                    if sent
                        && let Some(conn) = self.state().conns.get_mut(&id)
                        && conn.attach_gen == generation
                    {
                        conn.cursor = Some(offset + len as u64);
                    }
                    sent
                }
            };
            if !sent {
                break;
            }
        }
        let mut st = self.state();
        st.conns.remove(&id);
        st.roles.release(id);
        drop(st);
        self.changed.notify_all();
        let _ = stream.shutdown(Shutdown::Both);
    }

    /// Signals the child's descendants outside its process group with
    /// `sig`, remembering them for `finish`. Called only with the state
    /// held and the child not yet exited: the child is unreaped until
    /// `child_exited` is set, which takes the state, so its pid can't name
    /// another process during the walk.
    #[cfg(unix)]
    fn signal_strays(&self, sig: i32) {
        let found = match procs::descendants(self.info.pid) {
            Ok(found) => found,
            Err(e) => return log!("cannot list the child's descendants: {e}"),
        };
        let mut strays = self.strays.lock().unwrap();
        let mut signaled = Vec::new();
        for p in found.into_iter().filter(|p| p.pgid != self.info.pgid) {
            if procs::signal_stray(&p, sig) {
                signaled.push(p.pid);
                strays.retain(|s| s.pid != p.pid);
                strays.push(p);
            }
        }
        if !signaled.is_empty() {
            log!("sent signal {sig} to leftovers outside the child's group {signaled:?}");
        }
    }

    /// Stops new writes and signals once the child has exited. Taking the
    /// `in.log` lock waits out a write in progress, so every accepted write
    /// is queued before the stdin writer is told to finish.
    fn child_exited(&self) {
        let _log = self.in_log.lock().unwrap();
        self.state().child_exited = true;
        self.stdin_tx.lock().unwrap().take();
    }

    /// After the child is reaped: ends leftover descendants, killing those
    /// that outlast SIGTERM, collects the rest of its output, writes
    /// `exit.json` and lets clients see `Exited`.
    fn finish(
        &self,
        status: std::process::ExitStatus,
        done: mpsc::Receiver<()>,
    ) -> Result<(), String> {
        // Leftovers may hold the output pipes open, so end them before
        // waiting for the drains.
        // SAFETY: no preconditions. The shim leads its session.
        #[cfg(windows)]
        if let Err(e) = self.job.terminate() {
            log!("cannot end leftovers: {e}");
        }
        #[cfg(unix)]
        let strays = std::mem::take(&mut *self.strays.lock().unwrap());
        #[cfg(unix)]
        common::end_leftovers(&self.info, unsafe { libc::getsid(0) }, &strays);
        let deadline = Instant::now() + DRAIN_GRACE;
        for _ in 0..3 {
            let left = deadline.saturating_duration_since(Instant::now());
            if done.recv_timeout(left).is_err() {
                log!("output or input still open after the child exited; closing the spool");
                break;
            }
        }
        self.log_outcomes(&mut self.in_log.lock().unwrap());
        let final_offset = {
            let mut spool = self.spool.lock().unwrap();
            spool.closed = true;
            spool.out_end
        };
        self.sync_spool();
        self.record_broken();
        let spool_broken_at = self
            .spool
            .lock()
            .unwrap()
            .broken
            .as_ref()
            .map(|b| b.out_offset);
        let exit = ExitInfo {
            status: status.code(),
            #[cfg(unix)]
            signal: status.signal(),
            #[cfg(windows)]
            signal: None,
            final_offset,
            spool_broken_at,
            ran_ms: None,
            typed: false,
        };
        session_dir::write_json_atomic(&self.dir, EXIT, &exit)
            .map_err(|e| format!("cannot write {EXIT}: {e}"))?;
        let mut st = self.state();
        st.out_end = final_offset;
        st.exit = Some(exit);
        self.changed.notify_all();
        let deadline = Instant::now() + CLIENT_GRACE;
        while st.conns.values().any(|c| !c.exit_sent && !c.closing) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            st = self.changed.wait_timeout(st, left).unwrap().0;
        }
        Ok(())
    }
}

impl Service for Shim {
    fn features(&self, hello: &Hello) -> Features {
        if hello.role != Role::Controller {
            return Features::EMPTY;
        }
        let mut features = Features(Features::SIGNALS.0 | Features::PRIVATE_RPC.0);
        if hello.features.contains(Features::PRIVATE_RPC) {
            features.0 |= Features::PI_MCP.0;
            if !self.intent.redact.is_empty() {
                features.0 |= Features::INTERACTIONS.0;
            }
        }
        features
    }

    fn intent(&self) -> &Intent {
        &self.intent
    }

    /// Registers a connection. A controller first waits out any write the
    /// previous controller has in progress.
    fn admit(&self, hello: Hello) -> Result<u64, Event> {
        let _log = (hello.role == Role::Controller).then(|| self.in_log.lock().unwrap());
        let mut st = self.state();
        let (id, fenced) = st.roles.admit(hello.role, hello.epoch)?;
        // `Fenced` goes out even past the bound: a fenced controller must
        // learn it was fenced, not just see the connection drop.
        if let Some(old) = fenced
            && let Some(conn) = st.conns.get_mut(&old)
            && !conn.closing
        {
            conn.events.push_back(common::fenced(hello.epoch));
            conn.closing = true;
        }
        let ack = Event::HelloAck {
            protocol: PROTOCOL,
            kind: ShimKind::Agent,
            build_id: BUILD_ID.into(),
            child_pid: self.info.pid,
            pgid: self.info.pgid,
            out_start: 0,
            out_end: st.out_end,
            session_id: Some(self.intent.session_id.clone()),
            run_id: Some(self.intent.run_id.clone()),
            features: hello.features,
        };
        st.conns.insert(
            id,
            Conn {
                features: hello.features,
                private_id: None,
                events: VecDeque::from([ack]),
                cursor: None,
                attach_gen: 0,
                closing: false,
                exit_sent: false,
                socket: None,
            },
        );
        self.changed.notify_all();
        Ok(id)
    }

    fn handle(&self, id: u64, role: Role, request: Request) {
        Shim::handle(self, id, role, request);
    }

    fn reply(&self, id: u64, event: Event) {
        Shim::reply(self, id, event);
    }

    fn send_events(self: Arc<Self>, id: u64, stream: IpcStream) {
        self.stream_events(id, stream);
    }

    fn reader_closed(&self, id: u64) {
        let mut st = self.state();
        st.roles.release(id);
        if let Some(conn) = st.conns.get_mut(&id) {
            conn.closing = true;
        }
        self.changed.notify_all();
    }
}

/// Queues `event` for connection `id`, unless it is closing: a fenced
/// connection gets nothing after `Fenced`. A connection with
/// [`MAX_EVENTS`] waiting has stopped reading; it loses its role at once
/// and its socket is shut down, so a writer blocked on it returns. Its
/// client reconnects and resumes by offset, and retries its `req_id`s to
/// learn their state.
fn queue(st: &mut State, id: u64, event: Event) {
    let Some(conn) = st.conns.get_mut(&id) else {
        return;
    };
    if conn.closing {
        return;
    }
    if conn.events.len() < MAX_EVENTS {
        conn.events.push_back(event);
        return;
    }
    close_behind(
        id,
        &mut conn.closing,
        &mut conn.events,
        conn.socket.as_ref(),
    );
    st.roles.release(id);
}

#[cfg(windows)]
fn pipe_mode(pipe: &ChildStdin, mode: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::SetNamedPipeHandleState;
    // SAFETY: the writer owns the pipe and mode lives for the call.
    unsafe {
        SetNamedPipeHandleState(
            pipe.as_raw_handle(),
            &mode,
            std::ptr::null(),
            std::ptr::null(),
        ) != 0
    }
}

#[cfg(windows)]
fn mono_ns() -> u64 {
    chasm_run::sample::monotonic_ms() as u64 * 1_000_000
}

#[cfg(unix)]
fn mono_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_too_far_behind_is_closed_and_loses_its_role() {
        let mut st = State::default();
        let (id, _) = st.roles.admit(Role::Controller, 1).unwrap();
        st.conns.insert(
            id,
            Conn {
                features: Features::EMPTY,
                private_id: None,
                events: VecDeque::new(),
                cursor: None,
                attach_gen: 0,
                closing: false,
                exit_sent: false,
                socket: None,
            },
        );
        let ack = |req_id| Event::WriteAck {
            req_id,
            state: WriteState::Accepted,
        };
        for req_id in 0..MAX_EVENTS as u128 {
            queue(&mut st, id, ack(req_id));
        }
        assert_eq!(st.conns[&id].events.len(), MAX_EVENTS);
        assert!(!st.conns[&id].closing);
        assert_eq!(st.roles.controller, Some(id));

        queue(&mut st, id, ack(u128::MAX));
        let conn = &st.conns[&id];
        assert!(conn.closing && conn.events.is_empty());
        assert_eq!(st.roles.controller, None);
        queue(&mut st, id, ack(0));
        assert!(st.conns[&id].events.is_empty());
    }

    fn lines(chunks: &[&[u8]]) -> Vec<bool> {
        scan_lines(&[r#""type":"result""#], chunks)
    }

    fn scan_lines(markers: &[&str], chunks: &[&[u8]]) -> Vec<bool> {
        let markers: Vec<String> = markers.iter().map(|m| (*m).to_owned()).collect();
        let mut scan = MarkerScan::new(&markers);
        let mut found = Vec::new();
        for chunk in chunks {
            let mut start = 0;
            for (i, &b) in chunk.iter().enumerate() {
                if b == b'\n' {
                    scan.feed(&chunk[start..i]);
                    found.push(scan.end_line());
                    start = i + 1;
                }
            }
            scan.feed(&chunk[start..]);
        }
        found
    }

    #[test]
    fn result_lines_are_found_in_any_key_order_and_split() {
        let result = br#"{"session_id":"s","type":"result","subtype":"success"}"#;
        let mut stream = result.to_vec();
        stream.extend_from_slice(b"\n");
        stream.extend_from_slice(br#"{"type":"assistant","text":"type result"}"#);
        stream.extend_from_slice(b"\n");
        stream.extend_from_slice(br#"{"type":"result"}"#);
        stream.extend_from_slice(b"\n");
        for cut in 0..stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(lines(&[a, b]), [true, false, true], "cut at {cut}");
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert_eq!(lines(&bytes), [true, false, true]);
        // The key doesn't carry over from one line to the next.
        assert_eq!(lines(&[b"\"type\":\"\n", b"result\"\n"]), [false, false]);
    }

    #[test]
    fn any_marker_calls_for_a_sync_and_none_never_does() {
        let markers = [r#""stopReason""#, "x"];
        let stream: &[u8] = b"{\"stopReason\":\"end_turn\"}\nabc\nyx\n";
        for cut in 0..stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(scan_lines(&markers, &[a, b]), [true, false, true]);
        }
        assert_eq!(scan_lines(&[], &[stream]), [false, false, false]);
        assert_eq!(scan_lines(&[""], &[stream]), [false, false, false]);
    }

    #[test]
    fn marker_scan_handles_boundaries_large_chunks_and_finish_line() {
        let markers = ["abcdef".to_owned(), "xy".to_owned()];
        // Keep is 5 (longest marker - 1).
        let mut scan = MarkerScan::new(&markers);
        assert_eq!(scan.keep, 5);

        // Non-empty tail followed by a large chunk (> keep) whose match lies
        // wholly past the first `keep` bytes.
        scan.feed(b"123");
        assert!(scan.tail.len() <= scan.keep);
        scan.feed(b"4567890abcdefZZ");
        assert!(scan.end_line());
        assert!(scan.tail.is_empty());

        // Non-empty tail followed by a large non-matching chunk whose end
        // starts a match completed in the next chunk.
        scan.feed(b"zzz");
        scan.feed(b"0123456789abcd");
        assert_eq!(scan.tail, b"9abcd");
        assert!(scan.finish_line(b"ef_tail"));
        assert!(scan.tail.is_empty());

        // Many small chunks (< keep) rolling the tail window, then matching
        // across the rolled boundary.
        for chunk in [b"12".as_slice(), b"34", b"5a", b"bc", b"de"] {
            scan.feed(chunk);
            assert!(scan.tail.len() <= scan.keep);
        }
        assert_eq!(scan.tail, b"abcde");
        assert!(scan.finish_line(b"f"));

        // Complete lines through finish_line never carry tail between lines.
        assert!(scan.finish_line(b"hello xy world"));
        assert!(!scan.finish_line(b"no match here"));
        assert!(!scan.finish_line(b""));
        assert!(scan.tail.is_empty());

        // Once found on a line, later feeds on the same line stay found and
        // finish_line reports true even with empty bytes.
        scan.feed(b"has xy");
        scan.feed(b"more bytes");
        assert!(scan.finish_line(b""));
        assert!(!scan.finish_line(b"next line"));
    }
}
