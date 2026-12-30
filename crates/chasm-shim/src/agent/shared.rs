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
//! # A full disk
//!
//! Output is kept in memory until it is known to be on disk ([`Tail`]): a
//! file system may find out that it is full only as it writes a file back,
//! and forget what it had taken. While the disk is full nothing more is read,
//! so the child waits as for any slow reader, and what is kept is written
//! again until it is on disk. A shim whose child has ended waits too, for as
//! long as it takes: the end can't be recorded on a full disk either. If it is
//! killed meanwhile, [`SAVED`] is gone, which says that output is missing.
//!
//! # Locks
//!
//! Locks are taken in the order `in_log`, `redactor`, `held`, `syncing`,
//! `spool`, `state`. Holding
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

use chasm_shim_protocol::framing::HEADER_LEN;
use chasm_shim_protocol::{
    Event, Features, MAX_WRITE, PROTOCOL, Refusal, Request, Role, ShimKind, WriteState, encode_msg,
    write_msg,
};
use memchr::memmem;

use crate::common::{
    self, BUILD_ID, CLIENT_GRACE, Hello, MAX_EVENTS, SOCKET_WRITE_TIMEOUT, Service, Startup,
    close_behind, drain_grace, now_us, refused,
};
#[cfg(unix)]
use crate::common::{signal_group, wait_exited};
use chasm_run::fence::Fence;
use chasm_run::procs;
#[cfg(unix)]
use chasm_run::sample;
use chasm_run::session_dir::{
    self, ChildInfo, ERR, EXIT, ExitInfo, IN_LOG, INTENT, IdxRecord, InRecord, Intent, KEEPS_SAVED,
    OUT, OUT_IDX, RUN_TOKEN_ENV, SAVED, SPOOL_BROKEN, SpoolBroken,
};

const CHUNK: usize = 64 * 1024;
/// Output not known to be on disk is kept in memory up to about this much;
/// then it is synced before more is read.
const UNSYNCED_MAX: usize = 8 << 20;
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// How long until output a full disk didn't take is tried again.
const FULL_RETRY: Duration = Duration::from_millis(500);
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
        held: Mutex::new(false),
        syncing: Mutex::new(()),
        spool: Mutex::new(files.spool),
        in_log: Mutex::new(files.in_log),
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
        flush_ready: Condvar::new(),
        stdin_tx: Mutex::new(Some(stdin_tx)),
        stdin_queued: AtomicUsize::new(0),
        drain_saves: AtomicBool::new(false),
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
        let open = |name: &str, how: fn(&Path) -> io::Result<File>| -> Result<File, String> {
            let file = how(&dir.join(name)).map_err(|e| format!("cannot open {name}: {e}"))?;
            match file.metadata() {
                Ok(m) if m.len() == 0 => Ok(file),
                Ok(_) => Err(format!("{name} is not empty in a session that never ran")),
                Err(e) => Err(format!("cannot stat {name}: {e}")),
            }
        };
        let clone = |file: &File| file.try_clone().map_err(|e| e.to_string());
        let (append, anywhere) = (session_dir::open_append, session_dir::open_anywhere);
        let (out, idx) = (open(OUT, anywhere)?, open(OUT_IDX, anywhere)?);
        let (err, in_log) = (open(ERR, append)?, open(IN_LOG, anywhere)?);
        // In this order: between the two, nothing is held yet either.
        open(SAVED, anywhere)?;
        open(KEEPS_SAVED, anywhere)?;
        Ok(Self {
            out_read: clone(&out)?,
            idx_sync: clone(&idx)?,
            err_sync: clone(&err)?,
            spool: Spool {
                out: Tail::new(out),
                err,
                idx: Tail::new(idx),
                idx_ends: VecDeque::new(),
                marked: MarkerScan::new(markers),
                obs_seq: 0,
                dirty: false,
                err_end: 0,
                synced_err: 0,
                broken: None,
                broken_recorded: false,
                closed: false,
                unlogged_pending: false,
                flusher_waiting: false,
            },
            in_log: InLog {
                file: in_log,
                len: 0,
                states: HashMap::new(),
                unlogged: VecDeque::new(),
                torn: None,
                uncut: false,
                full: false,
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
    /// Whether [`SAVED`] is deleted.
    held: Mutex<bool>,
    /// Held by each sync of `out.bin`: a failure is told only once, to
    /// whoever syncs first, and another must not take its own success for
    /// the output being on disk.
    syncing: Mutex<()>,
    spool: Mutex<Spool>,
    in_log: Mutex<InLog>,
    state: Mutex<State>,
    /// Signaled on every change to `state` a connection writer or `finish`
    /// may wait on.
    changed: Condvar,
    /// Wakes `flush_periodically` when the spool has dirty/waiting/unlogged
    /// work or closes, so an idle shim sleeps with zero timer wakeups.
    flush_ready: Condvar,
    /// `None` once the child has exited.
    stdin_tx: Mutex<Option<Sender<StdinWrite>>>,
    /// What the writes sent to the stdin writer and not yet written count
    /// ([`stdin_cost`]), within [`STDIN_BUDGET`]. Raised under the `in.log`
    /// lock.
    stdin_queued: AtomicUsize,
    /// Whether the reader of the child's stdout waits for what it read to be
    /// saved, with more perhaps left in the pipe.
    drain_saves: AtomicBool,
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

/// A file that only grows, and the end of it that isn't known to be on disk,
/// which is kept to be written again. What was written is never cut back: a
/// reader may have it, and a full disk may refuse that too.
struct Tail {
    file: File,
    /// How much of it is known to be on disk.
    synced: u64,
    /// How much of it the file has taken.
    written: u64,
    /// All of it from `synced` on, written or not.
    bytes: Vec<u8>,
}

impl Tail {
    fn new(file: File) -> Self {
        Self {
            file,
            synced: 0,
            written: 0,
            bytes: Vec::new(),
        }
    }

    fn end(&self) -> u64 {
        self.synced + self.bytes.len() as u64
    }

    fn is_written(&self) -> bool {
        self.written == self.end()
    }

    /// Writes what the file hasn't taken, or as much as it takes. `name` is
    /// the file's for [`full_for_test`].
    fn write(&mut self, name: &str) -> io::Result<()> {
        while !self.is_written() {
            let left = &self.bytes[(self.written - self.synced) as usize..];
            let left = full_for_test(name).map_or(&left[..left.len() / 2], |()| left);
            if left.is_empty() {
                return Err(io::ErrorKind::StorageFull.into());
            }
            match self.file.write_at(left, self.written) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => self.written += n as u64,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Up to `len` of its bytes from `offset` on, unless they are on disk: the
    /// file may have lost them to a failed sync.
    fn unsynced(&self, offset: u64, len: usize) -> Option<&[u8]> {
        let left = self
            .bytes
            .get(offset.checked_sub(self.synced)? as usize..)?;
        Some(&left[..len.min(left.len())])
    }

    /// The first `len` bytes of the file are on disk.
    fn synced_to(&mut self, len: u64) {
        self.bytes.drain(..(len - self.synced) as usize);
        self.synced = len;
    }
}

/// The output files. `out.written` here leads `State::out_end`: bytes are
/// written here first, then published.
struct Spool {
    out: Tail,
    err: File,
    idx: Tail,
    /// Where each record of `out.idx` that isn't written ends.
    idx_ends: VecDeque<u64>,
    /// Whether the stdout line in progress has a sync marker.
    marked: MarkerScan,
    /// Last observation number handed out, shared by `out.idx` and `in.log`.
    /// A number is taken and its record appended under the spool lock, and
    /// given back if the append fails; while index records wait for room on
    /// the disk, `in.log` gets none. So the records hold every number up
    /// to this one, and a reader that sees one has every earlier one.
    obs_seq: u64,
    dirty: bool,
    /// Bytes of stderr given to `err.bin`, and how many of them are known
    /// to be on disk.
    err_end: u64,
    synced_err: u64,
    /// `out.bin` or `out.idx` failed to take a write or a sync, other than
    /// for a full disk. Later stdout is read
    /// and dropped, so the child never blocks on a full pipe, and writes
    /// are refused: the sender couldn't see their effect.
    broken: Option<SpoolBroken>,
    /// `broken` is in [`SPOOL_BROKEN`].
    broken_recorded: bool,
    /// Set at shutdown; output read after it is dropped.
    closed: bool,
    /// Write outcomes wait in `in_log.unlogged` to be logged on retry.
    unlogged_pending: bool,
    /// `flush_periodically` is parked waiting for work.
    flusher_waiting: bool,
}

impl Spool {
    fn needs_flush(&self) -> bool {
        self.dirty
            || self.waits()
            || self.unlogged_pending
            || (self.broken.is_some() && !self.broken_recorded)
    }
    fn next_obs(&mut self) -> u64 {
        self.obs_seq += 1;
        self.obs_seq
    }

    /// Takes stdout bytes, with an index record per completed line, and
    /// writes them. What a full disk doesn't take [waits](Self::waits).
    /// Returns whether a line with a sync marker completed, which calls for a
    /// sync.
    fn append_out(&mut self, bytes: &[u8]) -> bool {
        if self.broken.is_some() {
            return false;
        }
        let (wall_ms, mono_ns) = (now_us() / 1000, mono_ns());
        let mut result = false;
        let mut line_start = 0;
        let from = self.out.end();
        for i in memchr::memchr_iter(b'\n', bytes) {
            result |= self.marked.finish_line(&bytes[line_start..i]);
            line_start = i + 1;
            let record = IdxRecord {
                out_offset: from + i as u64 + 1,
                wall_ms,
                mono_ns,
                obs_seq: self.next_obs(),
            };
            let record = encode_msg(&record).expect("index records encode");
            self.idx.bytes.extend(record);
            self.idx_ends.push_back(self.idx.end());
        }
        self.marked.feed(&bytes[line_start..]);
        self.out.bytes.extend_from_slice(bytes);
        self.write();
        result
    }

    /// Writes the output taken and not written, then its index.
    fn write(&mut self) {
        if self.broken.is_some() || !self.waits() {
            return;
        }
        self.dirty = true;
        let written = self
            .out
            .write("write")
            .and_then(|()| self.idx.write("index"));
        while self
            .idx_ends
            .front()
            .is_some_and(|&end| end <= self.idx.written)
        {
            self.idx_ends.pop_front();
        }
        if let Err(e) = written
            && !is_full(&e)
        {
            log!("cannot append stdout, dropping further output: {e}");
            self.obs_seq -= self.idx_ends.len() as u64;
            self.break_at(self.out.written, e.to_string());
        }
    }

    /// Whether output waits for room on the disk.
    fn waits(&self) -> bool {
        self.broken.is_none() && !(self.out.is_written() && self.idx.is_written())
    }

    fn break_at(&mut self, out_offset: u64, error: String) {
        self.broken.get_or_insert(SpoolBroken { out_offset, error });
    }

    /// `out.bin` or its index couldn't be synced. The system may have
    /// dropped what it had yet to write, and reports the next sync as fine all
    /// the same. So on a full disk everything since the last sync is written
    /// again.
    fn sync_failed(&mut self, name: &str, e: &io::Error) {
        log!("cannot sync {name}: {e}");
        if is_full(e) {
            for file in [&mut self.out, &mut self.idx] {
                file.written = file.synced;
            }
        } else {
            self.break_at(self.out.synced, format!("cannot sync {name}: {e}"));
        }
    }

    fn append_err(&mut self, bytes: &[u8]) {
        if let Err(e) = self.err.write_all(bytes) {
            log!("cannot append to {ERR}: {e}");
        }
        self.err_end += bytes.len() as u64;
        self.dirty = true;
    }

    /// Whether `out.bin` and its index are on disk as they are. macOS
    /// flushes the disk's own cache for every sync, of an unchanged file
    /// too, which takes milliseconds.
    fn out_synced(&self) -> bool {
        self.out.synced > 0 && self.out.synced == self.out.end() && self.broken.is_none()
    }

    /// Whether `err.bin` is.
    fn err_synced(&self) -> bool {
        self.synced_err == self.err_end
    }
}

/// Test builds only: a file that makes the disk full while it is there. With
/// `write` in it, files take only the start of what they are given and can't
/// be cut back; with `index`, only `out.idx` does so. With `sync`, they take
/// all of it, and lose it when they are synced. With `log`, `in.log` takes a
/// record, and then can neither be synced nor be cut back.
#[cfg(debug_assertions)]
const TEST_FULL_ENV: &str = "CHASM_SHIM_TEST_FULL";

/// Fails if a test makes the disk full for `what`.
fn full_for_test(what: &str) -> io::Result<()> {
    #[cfg(debug_assertions)]
    if let Some(file) = std::env::var_os(TEST_FULL_ENV)
        && std::fs::read(file).is_ok_and(|on| on == what.as_bytes())
    {
        return Err(io::ErrorKind::StorageFull.into());
    }
    let _ = what;
    Ok(())
}

/// Syncs `file`, whose bytes `unsynced` a full disk in a test loses.
fn sync(file: &File, unsynced: std::ops::Range<u64>) -> io::Result<()> {
    if let Err(e) = full_for_test("sync") {
        file.write_at(
            &vec![0; (unsynced.end - unsynced.start) as usize],
            unsynced.start,
        )?;
        return Err(e);
    }
    file.sync_data()
}

/// Whether a write failed for want of room, which may come back.
fn is_full(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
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
    /// The full disk refused to have the file cut back, which comes before
    /// the next append.
    uncut: bool,
    /// The last append failed as the disk is full.
    full: bool,
}

impl InLog {
    /// Appends and syncs one record. On failure, cuts the file back so a
    /// partial record can't be followed by later ones.
    fn append(&mut self, record: &InRecord) -> io::Result<()> {
        if let Some(torn) = &self.torn {
            return Err(io::Error::other(format!("{IN_LOG} is torn: {torn}")));
        }
        let frame = encode_msg(record).map_err(io::Error::other)?;
        let result = self.cut().and_then(|()| {
            self.uncut = true;
            let taken = full_for_test("write").map_or(frame.len() / 2, |()| frame.len());
            let mut left = &frame[..taken];
            while !left.is_empty() {
                let at = self.len + (taken - left.len()) as u64;
                match self.file.write_at(left, at) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => left = &left[n..],
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            for what in ["write", "sync", "log"] {
                full_for_test(what)?;
            }
            self.file.sync_data()
        });
        self.full = result.as_ref().is_err_and(is_full);
        match result {
            Ok(()) => {
                self.uncut = false;
                self.len += frame.len() as u64;
                Ok(())
            }
            Err(e) => {
                if let Err(cut) = self.cut() {
                    // It may be all of the record: a wrong checksum has it
                    // read as torn.
                    let sum = &frame[4..HEADER_LEN];
                    let wrong: Vec<u8> = sum.iter().map(|b| !b).collect();
                    let _ = self.file.write_at(&wrong, self.len + 4);
                    if !is_full(&cut) {
                        self.torn = Some(format!("{e}, then cannot cut it back: {cut}"));
                    }
                }
                Err(e)
            }
        }
    }

    /// Cuts off what a failed append left.
    fn cut(&mut self) -> io::Result<()> {
        if self.uncut {
            full_for_test("write")?;
            full_for_test("log")?;
            self.file.set_len(self.len)?;
            self.uncut = false;
        }
        Ok(())
    }
}

#[derive(Default)]
struct State {
    /// Published length of `out.bin`.
    out_end: u64,
    child_exited: bool,
    exit: Option<ExitInfo>,
    fence: Fence,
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

    fn wake_flusher(&self, spool: &mut Spool) {
        if spool.flusher_waiting && (spool.closed || spool.needs_flush()) {
            spool.flusher_waiting = false;
            self.flush_ready.notify_one();
        }
    }

    /// Syncs what changed since the last sync, `out.bin` before `out.idx`,
    /// outside the spool lock.
    fn sync_spool(&self) {
        let _syncing = self.syncing.lock().unwrap();
        let (out, idx, out_synced, err_end, err_synced) = {
            let spool = self.spool.lock().unwrap();
            (
                spool.out.synced..spool.out.written,
                spool.idx.synced..spool.idx.written,
                spool.out_synced(),
                spool.err_end,
                spool.err_synced(),
            )
        };
        let mut failed = None;
        if !out_synced {
            for (name, file, unsynced) in
                [(OUT, &self.out_file, &out), (OUT_IDX, &self.idx_file, &idx)]
            {
                if let Err(e) = sync(file, unsynced.clone()) {
                    failed = Some((name, e));
                    break;
                }
            }
        }
        let err_written = !err_synced
            && match self.err_file.sync_data() {
                Ok(()) => true,
                Err(e) => {
                    log!("cannot sync {ERR}: {e}");
                    false
                }
            };
        let mut spool = self.spool.lock().unwrap();
        if err_written {
            spool.synced_err = spool.synced_err.max(err_end);
        }
        match failed {
            None => {
                spool.out.synced_to(out.end);
                spool.idx.synced_to(idx.end);
            }
            Some((name, e)) => spool.sync_failed(name, &e),
        }
    }

    /// Writes the output that waits for room and syncs all of it. Returns
    /// whether none waits any more, as [`SAVED`] then says too.
    fn save(&self) -> bool {
        let waits = {
            let mut spool = self.spool.lock().unwrap();
            spool.write();
            spool.waits()
        };
        if !waits {
            self.sync_spool();
        }
        self.note_held()
    }

    /// Has [`SAVED`] say whether output waits for room. Returns whether none
    /// does.
    fn note_held(&self) -> bool {
        let mut held = self.held.lock().unwrap();
        let waits = self.spool.lock().unwrap().waits();
        if *held != waits {
            let path = self.dir.join(SAVED);
            let noted = if waits {
                std::fs::remove_file(&path)
            } else {
                session_dir::open_anywhere(&path).map(drop)
            };
            match noted {
                Ok(()) => *held = waits,
                Err(e) if is_full(&e) => {}
                Err(e) => log!("cannot note in {SAVED} whether output waits: {e}"),
            }
        }
        !waits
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
        if st.fence.controller != Some(id)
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
        let mut redacted = Vec::new();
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
                redacted.clear();
                redacted.extend_from_slice(&buf[..n - data.len()]);
                redactor.feed_into(&data, &mut redacted);
                if ended {
                    redactor.finish_into(&mut redacted);
                    let closed = redactor.interactions.disconnect();
                    if !closed.is_empty() && !redacted.is_empty() && !redacted.ends_with(b"\n") {
                        redacted.push(b'\n');
                    }
                    redacted.extend_from_slice(&closed);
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
                            let out_offset = spool.out.written;
                            spool.break_at(out_offset, "provider request overflow".into());
                            self.wake_flusher(&mut spool);
                            drop(spool);
                            self.record_broken();
                        }
                    }
                }
                for (reply, line) in redactor.private.drain(..) {
                    let mut st = self.state();
                    if let Some(id) = st.fence.controller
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
                data = std::borrow::Cow::Borrowed(&redacted);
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
                Stream::Err => {
                    spool.append_err(&data);
                    self.wake_flusher(&mut spool);
                }
                Stream::Out => {
                    let mut save = spool.append_out(&data);
                    drop(guard);
                    save |= spool.waits() || spool.out.bytes.len() > UNSYNCED_MAX;
                    if save {
                        spool.dirty = false;
                    } else {
                        self.wake_flusher(&mut spool);
                    }
                    drop(spool);
                    if save {
                        self.drain_saves.store(true, Ordering::Release);
                        while !self.save() {
                            thread::sleep(FULL_RETRY);
                        }
                        self.drain_saves.store(false, Ordering::Release);
                    }
                    let end = self.spool.lock().unwrap().out.written;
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
            {
                let mut spool = self.spool.lock().unwrap();
                while !spool.closed && !spool.needs_flush() {
                    spool.flusher_waiting = true;
                    spool = self.flush_ready.wait(spool).unwrap();
                    spool.flusher_waiting = false;
                }
                if spool.closed {
                    return;
                }
                // Coalesce writes for FLUSH_INTERVAL, waking early on shutdown.
                let deadline = Instant::now() + FLUSH_INTERVAL;
                while !spool.closed {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    spool = self.flush_ready.wait_timeout(spool, left).unwrap().0;
                }
                if spool.closed {
                    return;
                }
            }
            {
                let mut log = self.in_log.lock().unwrap();
                self.log_outcomes(&mut log);
                let still_unlogged = !log.unlogged.is_empty() && log.torn.is_none();
                self.spool.lock().unwrap().unlogged_pending = still_unlogged;
            }
            let mut spool = self.spool.lock().unwrap();
            if spool.closed {
                return;
            }
            let waits = spool.waits();
            let dirty = std::mem::take(&mut spool.dirty);
            drop(spool);
            // What waits may have been taken by another thread than the drain,
            // which then doesn't publish it.
            if (dirty || waits) && self.save() && waits {
                let end = self.spool.lock().unwrap().out.written;
                self.publish_end(end);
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
        spool.break_at(spool.out.written, format!("{IN_LOG}: {torn}"));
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
            self.wake_flusher(&mut spool);
            let (end, waits) = (spool.out.written, spool.waits());
            drop(spool);
            self.record_broken();
            // The flusher publishes it once it is written.
            if waits {
                self.note_held();
            } else {
                self.publish_end(end);
            }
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
            if st.fence.controller != Some(s.controller)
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
            if !log.unlogged.is_empty() && log.torn.is_none() {
                let mut spool = self.spool.lock().unwrap();
                spool.unlogged_pending = true;
                self.wake_flusher(&mut spool);
            }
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
            // One while index records wait would be numbered after them and
            // seen before.
            if spool.closed || spool.waits() {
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
            if let Some(id) = st.fence.controller {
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
                        st.fence.controller == Some(id)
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
                        st.fence.controller == Some(id)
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
                if st.fence.controller == Some(id)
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
                let refusal = if st.fence.controller != Some(id) {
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
                    st.fence.controller == Some(id),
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
            | Request::ResumeInput { .. }
            | Request::NumberedInput { .. }
            | Request::Resize { .. }
            | Request::GetRows { .. }
            | Request::Frames { .. }
            | Request::Find(_)
            | Request::Clear
            | Request::Run { .. }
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
        let refusal = if st.fence.controller != Some(id) {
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
            let epoch = st.fence.epoch;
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
        let syncing = self.syncing.lock().unwrap();
        let mut spool = self.spool.lock().unwrap();
        // The output the sender could have seen must outlive the record.
        if spool.broken.is_none()
            && !spool.waits()
            && !spool.out_synced()
            && let Err(e) = sync(&self.out_file, spool.out.synced..spool.out.written)
        {
            spool.sync_failed(OUT, &e);
        }
        if let Some(broken) = &spool.broken {
            let detail = format!("the output spool is broken: {}", broken.error);
            drop(spool);
            // A controller reads the marker to settle the write.
            self.record_broken();
            return refused(Refusal::Unavailable, Some(req_id), detail);
        }
        if spool.waits() {
            drop((spool, syncing));
            self.note_held();
            let detail = "the disk is full, and output waits to be saved";
            return refused(Refusal::Unavailable, Some(req_id), detail);
        }
        let record = InRecord::Accepted {
            req_id,
            epoch,
            out_offset: spool.out.written,
            obs_seq: spool.next_obs(),
            wall_ms: now_us() / 1000,
            payload: bytes,
        };
        if let Err(e) = log.append(&record) {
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
        drop(syncing);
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
                    let (unsynced, synced) = {
                        let spool = self.spool.lock().unwrap();
                        let unsynced = spool.out.unsynced(offset, len).map(<[u8]>::to_vec);
                        (unsynced, spool.out.synced)
                    };
                    let bytes = match unsynced {
                        Some(bytes) => Some(bytes),
                        None => {
                            let len = len.min((synced - offset) as usize);
                            let bytes = &mut buf[..len];
                            let read = self.out_file.read_exact_at(bytes, offset);
                            read.is_ok().then(|| bytes.to_vec())
                        }
                    };
                    let len = bytes.as_ref().map_or(0, Vec::len);
                    let sent = bytes.is_some_and(|bytes| {
                        write_msg(&mut stream, &Event::Data { offset, bytes }).is_ok()
                    });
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
        st.fence.release(id);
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
    /// `exit.json` and lets clients see `Exited`. On a full disk it waits for
    /// room, serving its socket meanwhile, so a chasmd that starts attaches
    /// to it as to any other: ending without `exit.json` would lose the
    /// output, and chasmd couldn't record the end either.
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
        let mut deadline = Instant::now() + drain_grace();
        let mut open = 3;
        while open > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            match done.recv_timeout(left.min(FULL_RETRY)) {
                Ok(()) => open -= 1,
                // More may be in the pipe behind what waits for the disk.
                Err(_) if self.spool.lock().unwrap().waits() => {
                    deadline = Instant::now() + drain_grace();
                }
                // A slow disk took the time.
                Err(_) if left.is_zero() && self.drain_saves.load(Ordering::Acquire) => {
                    deadline = Instant::now() + drain_grace();
                }
                Err(_) if left.is_zero() => {
                    log!("output or input still open after the child exited; closing the spool");
                    break;
                }
                Err(_) => {}
            }
        }
        loop {
            self.save();
            let mut log = self.in_log.lock().unwrap();
            self.log_outcomes(&mut log);
            let mut spool = self.spool.lock().unwrap();
            let unlogged = !log.unlogged.is_empty() && log.full && log.torn.is_none();
            if !spool.waits() && !unlogged {
                spool.closed = true;
                self.flush_ready.notify_one();
                break;
            }
            drop((spool, log));
            thread::sleep(FULL_RETRY);
        }
        while !self.save() {
            thread::sleep(FULL_RETRY);
        }
        self.record_broken();
        let final_offset = self.spool.lock().unwrap().out.written;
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
        loop {
            let written = full_for_test("write")
                .and_then(|()| session_dir::write_json_atomic(&self.dir, EXIT, &exit));
            match written {
                Ok(()) => break,
                Err(e) if is_full(&e) => thread::sleep(FULL_RETRY),
                Err(e) => return Err(format!("cannot write {EXIT}: {e}")),
            }
        }
        // Only for a run without the end just recorded.
        for name in [KEEPS_SAVED, SAVED] {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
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
        let (id, fenced) = common::admit(&mut st.fence, hello.role, hello.epoch)?;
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
        st.fence.release(id);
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
    st.fence.release(id);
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

    /// A file that has all its bytes on disk isn't synced again, and one
    /// that got more, or was cut back, is.
    #[test]
    fn only_what_changed_is_synced() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spool = SpoolFiles::open(tmp.path(), &[]).unwrap().spool;
        // The empty file is, before the first record that relies on it.
        assert_eq!((spool.out_synced(), spool.err_synced()), (false, true));
        spool.append_out(b"a\nb");
        assert_eq!((spool.out_synced(), spool.err_synced()), (false, true));
        let end = spool.out.end();
        spool.out.synced_to(end);
        assert!(spool.out_synced());
        spool.append_err(b"x");
        assert_eq!((spool.out_synced(), spool.err_synced()), (true, false));
        spool.synced_err = spool.err_end;
        assert!(spool.err_synced());
        spool.append_out(b"c");
        assert!(!spool.out_synced());
        let end = spool.out.end();
        spool.out.synced_to(end);
        spool.break_at(end, String::new());
        assert!(!spool.out_synced());
    }

    /// What a full disk takes only the start of goes on from there, in
    /// `out.bin` and in its index, which only ever grow.
    #[test]
    fn output_waits_for_room_on_a_full_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let full = tmp.path().join("full");
        // SAFETY: each test is a process of its own.
        unsafe { std::env::set_var(TEST_FULL_ENV, &full) };
        let mut spool = SpoolFiles::open(tmp.path(), &["mark".to_owned()])
            .unwrap()
            .spool;
        let read = |name| std::fs::read(tmp.path().join(name)).unwrap();
        let whole = b"one\ntwo mark\nthree\nfour\n";
        assert!(!spool.append_out(&whole[..6]));
        let one = read(OUT_IDX).len();
        assert!(!spool.waits());

        std::fs::write(&full, "write").unwrap();
        assert!(spool.append_out(&whole[6..13]), "the marked line is taken");
        assert!(!spool.append_out(&whole[13..19]));
        assert!(spool.waits() && spool.broken.is_none());
        let taken = read(OUT);
        assert!(taken.len() > 6 && whole.starts_with(&taken));
        assert_eq!(read(OUT_IDX).len(), one);

        std::fs::write(&full, "index").unwrap();
        spool.write();
        assert!(spool.waits());
        assert_eq!(read(OUT), whole[..19]);
        let taken = read(OUT_IDX);
        assert!(taken.len() > one && taken.len() < 3 * one);

        std::fs::remove_file(&full).unwrap();
        spool.write();
        assert!(!spool.waits() && spool.idx_ends.is_empty());
        assert!(read(OUT_IDX).starts_with(&taken));
        spool.append_out(&whole[19..]);
        assert_eq!(read(OUT), whole);
        let index = session_dir::scan_log::<IdxRecord>(&tmp.path().join(OUT_IDX)).unwrap();
        assert!(!index.torn());
        let records: Vec<_> = (index.records.iter())
            .map(|r| (r.out_offset, r.obs_seq))
            .collect();
        assert_eq!(records, [(4, 1), (13, 2), (19, 3), (24, 4)]);
    }

    /// A record that can't be cut off again isn't read as one: its write was
    /// refused.
    #[test]
    fn a_refused_write_left_whole_in_the_log_is_no_record() {
        let tmp = tempfile::tempdir().unwrap();
        let full = tmp.path().join("full");
        // SAFETY: each test is a process of its own.
        unsafe { std::env::set_var(TEST_FULL_ENV, &full) };
        let mut log = SpoolFiles::open(tmp.path(), &[]).unwrap().in_log;
        let read = || session_dir::scan_log::<InRecord>(&tmp.path().join(IN_LOG)).unwrap();
        let record = |req_id| InRecord::Written { req_id, obs_seq: 1 };
        log.append(&record(1)).unwrap();
        std::fs::write(&full, "log").unwrap();
        log.append(&record(2)).unwrap_err();
        assert!(log.full && log.torn.is_none());
        let scan = read();
        assert!(scan.torn());
        assert_eq!(scan.records, [record(1)]);
        std::fs::remove_file(&full).unwrap();
        log.append(&record(3)).unwrap();
        let scan = read();
        assert!(!scan.torn());
        assert_eq!(scan.records, [record(1), record(3)]);
    }

    /// An error other than a full disk's breaks the spool, and gives back the
    /// numbers of the lines that didn't make it into the index.
    #[test]
    fn numbers_of_unwritten_index_records_are_given_back() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spool = SpoolFiles::open(tmp.path(), &[]).unwrap().spool;
        spool.append_out(b"one\n");
        spool.idx.file = File::open(tmp.path().join(OUT_IDX)).unwrap();
        spool.append_out(b"two\nthree\n");
        assert_eq!(spool.obs_seq, 1);
        assert_eq!(spool.broken.unwrap().out_offset, 14);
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
    fn idle_spool_needs_no_flush_until_work_arrives() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spool = SpoolFiles::open(tmp.path(), &[]).unwrap().spool;
        assert!(!spool.needs_flush());
        spool.append_out(b"hello\n");
        assert!(spool.needs_flush());
        spool.dirty = false;
        assert!(!spool.needs_flush());
        spool.append_err(b"warn\n");
        assert!(spool.needs_flush());
        spool.dirty = false;
        spool.unlogged_pending = true;
        assert!(spool.needs_flush());
        spool.unlogged_pending = false;
        spool.break_at(6, "io".into());
        assert!(spool.needs_flush());
        spool.broken_recorded = true;
        assert!(!spool.needs_flush());
    }
}
