//! `chasm-shim --pty <session-dir>`: runs a program on a PTY, keeps its
//! terminal in a headless emulator, and serves rendered frames and input
//! over local IPC.
//!
//! The terminal lives in the shim, so a client that attaches later gets
//! the screen as it is, and the program keeps running and gets answers to
//! its terminal queries with no client attached.
//!
//! # Threads
//!
//! - main: startup, then waits for the child and shuts down;
//! - reader: feeds PTY output to the terminal and fans out its effects;
//! - search: scans one query at a time for all viewers;
//! - writer: the only writer to the PTY, for query replies and input,
//!   from a [`WriteQueue`] bounded in bytes;
//! - acceptor, plus a reader and a writer per connection.
//!
//! # Ownership
//!
//! One viewer at a time owns the terminal's size and theme and gets its
//! clipboard writes (OSC 52): the last that negotiated
//! `Features::OWNERSHIP` and reported `Focus(true)`, until it disconnects.
//! Other such viewers' sizes and themes are kept and applied when they
//! take over.
//!
//! While nobody owns the terminal, the only display attached, if it
//! negotiated `Features::CLAIM_GEOMETRY`, claims the size and theme with
//! its size: on asking for one, or with the one it asked for last when
//! the others leave. A claim brings no clipboard writes and no focus
//! report, and lasts until the claimant leaves or a viewer takes
//! ownership; a second display doesn't displace it.
//!
//! Display viewers that didn't negotiate ownership set size and theme
//! while nobody owns or claims them, and get clipboard writes while
//! nobody owns the terminal. A controller never does either.
//!
//! # Input
//!
//! A viewer that negotiated `Features::NUMBERED_INPUT` numbers its input
//! under an ID it keeps when it connects again, and sends again what it
//! doesn't know to be taken. The shim remembers the last number it took of
//! each viewer, so that each reaches the program once and in order,
//! whichever connection brings it first. While the program isn't reading
//! and the queue for it is full, nothing is taken; the viewer is told to
//! send again once there is room.
//!
//! A connection's writer renders the frame it sends from the terminal as
//! it is at that moment, against what that client was last sent. A slow
//! client gets fewer, larger frames; frames are never queued.
//!
//! Locks are taken in the order `term`, `state`.

use chasm_core::ipc::IpcStream;
use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
type Writer = File;
#[cfg(windows)]
type Writer = io::PipeWriter;
use std::io::{self, Read, Write};
use std::net::Shutdown;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(windows)]
#[path = "windows.rs"]
mod windows;
#[cfg(windows)]
use windows::Master;
#[cfg(unix)]
type Master = OwnedFd;
#[cfg(unix)]
use crate::common::{drain_grace, signal_group, wait_exited};
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::term::TermMode;
use chasm_shim_protocol::{
    Effect, Event, Features, Gated, InputEvent, Key, MAX_CELLS, MAX_COLS, MAX_INPUT_TEXT, MAX_ROWS,
    Meta, PROTOCOL, Refusal, Request, Role, ShimKind, write_gated,
};

use crate::common::{
    self, BUILD_ID, CLIENT_GRACE, Hello, MAX_EVENTS, SOCKET_WRITE_TIMEOUT, Service, Startup,
    close_behind, refused,
};
use crate::encode::{self, encode};
use crate::find;
use crate::frames::{ClientFrames, Snapshot, get_rows};
use crate::prompt::{At, Prompt};
use crate::pty_writer::{Class, Rejected, WriteQueue};
use crate::vt::{Core, HISTORY, MAX_HISTORY, Output, Theme};
use chasm_run::fence::Fence;
use chasm_run::session_dir::{self, ChildInfo, EXIT, ExitInfo, Intent, LAST_FRAME, RUN_TOKEN_ENV};
use chasm_shim_protocol::FindQuery;

/// Shortest time between two frames to one client.
const FRAME_INTERVAL: Duration = Duration::from_millis(4);
/// Shortest time between two frames to one client while the screen keeps
/// changing: one frame of a 120 Hz display. The last change of a burst is
/// still sent, at most this long after the frame before it.
const BUSY_FRAME_INTERVAL: Duration = Duration::from_micros(8333);
/// Frames this close together count as one stretch of changes...
const BUSY_GAP: Duration = Duration::from_millis(20);
/// ...and a stretch this long makes the screen busy.
const BUSY_AFTER: Duration = Duration::from_millis(32);
/// For this long after input, frames go at [`FRAME_INTERVAL`] whether or
/// not the screen is busy, so the program's echo isn't held back.
const INPUT_WINDOW: Duration = Duration::from_millis(100);
/// How often `Meta::Activity` and `Meta::Fg` are checked while active.
const META_INTERVAL: Duration = Duration::from_secs(1);
/// Longest interval between metadata checks while PTY I/O is idle.
const MAX_META_INTERVAL: Duration = Duration::from_secs(16);
const DEFAULT_SIZE: (u16, u16) = (80, 24);
/// Most bytes waiting for the PTY, those being written included.
const WRITE_BUDGET: usize = 1024 * 1024;
/// Of [`WRITE_BUDGET`], what only answers to the program's queries may use.
const REPLY_RESERVE: usize = 64 * 1024;
/// Most output read and parsed under one lock of the terminal, so a frame
/// waiting to render it doesn't wait long: about 0.4 ms of parsing. Each
/// read is parsed as it comes, which leaves the program time to write the
/// next: a PTY holds little.
const MAX_LOCKED_READ: usize = 64 * 1024;

/// How often a shell that [`Request::Run`] waits for is looked at.
const RUN_POLL: Duration = Duration::from_millis(20);
/// The longest it is waited for.
const MAX_RUN_WAIT: Duration = Duration::from_secs(120);
/// How long a shell just started has to stay at its prompt before a command
/// is typed: a line editor turns on whole pastes just after the prompt, if
/// it has them...
const RUN_SETTLE: Duration = Duration::from_millis(100);
/// ...and one whose line editor is on but that sent no mark may be about to.
const RUN_SETTLE_UNMARKED: Duration = Duration::from_millis(400);

/// What a batch of reads from the PTY found.
#[cfg(unix)]
struct Batch {
    /// The PTY's other side closed, or reading it failed.
    ended: bool,
    /// The PTY had nothing more to read.
    drained: bool,
    /// When a synchronized update in progress times out.
    sync_deadline: Option<Instant>,
}

/// How many viewers' input numbers are remembered, besides those of the
/// viewers connected.
const MAX_VIEWERS: usize = 256;

/// Runs the shim for the session in `dir` until its child has exited and
/// `exit.json` is written.
pub fn run(dir: &Path) -> Result<(), String> {
    let startup = Startup::begin(dir, ShimKind::Pty)?;
    let listener = startup
        .socket
        .listener
        .try_clone()
        .map_err(|e| e.to_string())?;
    let (cols, rows) = startup.intent.size.unwrap_or(DEFAULT_SIZE);
    let history = startup
        .intent
        .scrollback
        .map_or(HISTORY, |n| n.min(MAX_HISTORY));
    let cols = cols.clamp(2, MAX_COLS);
    let rows = rows
        .clamp(1, MAX_ROWS)
        .min((MAX_CELLS / usize::from(cols)) as u16);
    let geometry = Geometry {
        cols,
        rows,
        cell_width: 0,
        cell_height: 0,
    };
    #[cfg(windows)]
    let (master, reader, writer, child, info) =
        windows::spawn(dir, &startup.intent, startup.boot_uuid.clone(), geometry)?;
    #[cfg(unix)]
    let (master, reader, writer, mut child, info, wake, stop) = {
        let (master, slave) = open_pty(geometry).map_err(|e| format!("cannot open a PTY: {e}"))?;
        let clone = |fd: &OwnedFd| fd.try_clone().map(File::from).map_err(|e| e.to_string());
        let (reader, writer) = (clone(&master)?, clone(&master)?);
        let (wake, stop) =
            IpcStream::pair().map_err(|e| format!("cannot create PTY wakeup: {e}"))?;
        let (child, info) = spawn(dir, &startup.intent, startup.boot_uuid.clone(), slave)?;
        (master, reader, writer, child, info, wake, stop)
    };
    let spawned = Instant::now();
    #[cfg(unix)]
    let child_pid = info.pid;

    let core = Core::with_history(cols, rows, history);
    let shim = Shim::new(dir, startup.intent, info, master, core);

    let (read_done_tx, read_done) = mpsc::channel();
    thread::spawn({
        let shim = shim.clone();
        move || while shim.search_next(|batch| shim.read_search(batch)) {}
    });
    thread::spawn({
        let shim = shim.clone();
        move || {
            #[cfg(windows)]
            shim.read_pipe(reader);
            #[cfg(unix)]
            shim.read_pty(reader, wake);
            let _ = read_done_tx.send(());
        }
    });
    thread::spawn({
        let shim = shim.clone();
        move || write_pty(writer, &shim.writes, || shim.ask_again())
    });
    thread::spawn({
        let shim = shim.clone();
        move || common::accept(shim, listener)
    });

    #[cfg(windows)]
    let status = child.wait().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    wait_exited(child_pid).map_err(|e| format!("cannot wait for the child: {e}"))?;
    let ran = spawned.elapsed();
    shim.state().child_exited = true;
    shim.writes.close();
    #[cfg(windows)]
    {
        shim.master.close();
        let _ = read_done.recv_timeout(common::drain_grace());
    }
    #[cfg(unix)]
    let status = {
        // The unreaped child keeps its session ID from being reused.
        common::terminate_leftovers(&shim.info, child_pid);
        let status = child
            .wait()
            .map_err(|e| format!("cannot reap the child: {e}"))?;
        drain_reader(read_done, &shim.stop_reading, stop, drain_grace());
        status
    };
    shim.finish(status, ran)?;
    drop(startup.socket);
    drop(startup.lock);
    Ok(())
}

#[cfg(unix)]
fn drain_reader(done: mpsc::Receiver<()>, stop: &AtomicBool, peer: IpcStream, grace: Duration) {
    if done.recv_timeout(grace).is_err() {
        log!("the PTY is still open after the child exited; closing it");
        // A busy reader checks the flag between batches. Closing the peer
        // wakes a reader blocked in poll, even if it is just entering poll.
        stop.store(true, Ordering::Relaxed);
        drop(peer);
        let _ = done.recv();
    }
}

/// Opens a PTY pair of the given size. Neither end is inherited by
/// children: the child gets the slave as its stdio explicitly.
#[cfg(unix)]
fn open_pty(geometry: Geometry) -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = geometry.winsize();
    // SAFETY: the out-pointers are valid; name and termios may be null.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            // `*mut` on macOS, `*const` on Linux.
            &raw mut size,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty returned two open descriptors this process owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        // SAFETY: the descriptor is open.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    // The reader drains the master until it would block, and the writer
    // waits for room, both with `poll`. The flag is shared by the
    // master's duplicates; the slave the child gets stays blocking.
    // SAFETY: the descriptor is open.
    let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
    // SAFETY: the descriptor is open.
    if flags == -1
        || unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok((master, slave))
}

/// Starts the child on the PTY slave as the leader of a new session, with
/// the slave as its controlling terminal, and records it. The shim's copies
/// of the slave are closed before this returns, so the PTY ends when the
/// child's side does.
#[cfg(unix)]
fn spawn(
    dir: &Path,
    intent: &Intent,
    boot_uuid: String,
    slave: OwnedFd,
) -> Result<(Child, ChildInfo), String> {
    let (program, args) = intent
        .argv
        .split_first()
        .ok_or_else(|| format!("{} has an empty argv", session_dir::INTENT))?;
    let stdio = |fd: &OwnedFd| fd.try_clone().map(Stdio::from).map_err(|e| e.to_string());
    let mut command = Command::new(program);
    command
        .args(args)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .envs(&intent.env)
        .env(RUN_TOKEN_ENV, &intent.run_token)
        .stdin(stdio(&slave)?)
        .stdout(stdio(&slave)?)
        .stderr(Stdio::from(slave));
    if let Some(cwd) = &intent.cwd {
        command.current_dir(cwd);
    }
    // SAFETY: setsid, ioctl, signal and sigprocmask are async-signal-safe.
    // The child must not already lead a process group, or setsid fails, so
    // no `process_group` here.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            common::reset_child_signals();
            Ok(())
        });
    }
    common::spawn_recorded(dir, command, intent, boot_uuid)
}

/// Writes query replies and input to the PTY in order, until the queue
/// closes or the PTY stops taking them. Calls `room` when input that was
/// turned away may be tried again.
fn write_pty(mut pty: Writer, queue: &WriteQueue, room: impl Fn()) {
    while let Some(bytes) = queue.next() {
        #[cfg(windows)]
        let written = pty.write_all(&bytes);
        #[cfg(unix)]
        let written = write_all(&mut pty, &bytes);
        if queue.done(bytes.len()) {
            room();
        }
        if let Err(e) = written {
            log!("cannot write to the PTY: {e}");
            queue.close();
            return;
        }
    }
}

/// Writes all of `bytes` to the nonblocking PTY, waiting for room.
#[cfg(unix)]
fn write_all(pty: &mut File, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match pty.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut poll = poll_fd(pty, libc::POLLOUT);
                // SAFETY: poll is one valid pollfd.
                unsafe { libc::poll(&mut poll, 1, -1) };
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn poll_fd(fd: &impl AsRawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    }
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(unix)]
enum ReaderEvent {
    Output,
    Deadline,
    Stop,
}

#[cfg(unix)]
fn wait_reader(
    stop: &AtomicBool,
    more: bool,
    meta: Instant,
    sync: Option<Instant>,
    mut now: impl FnMut() -> Instant,
    mut poll: impl FnMut(libc::c_int) -> io::Result<ReaderEvent>,
) -> io::Result<ReaderEvent> {
    let deadline = sync.map_or(meta, |d| d.min(meta));
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(ReaderEvent::Stop);
        }
        if more {
            return Ok(ReaderEvent::Output);
        }
        // Round up so a fractional millisecond doesn't cost a second poll.
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() {
            return Ok(ReaderEvent::Deadline);
        }
        match poll(left.as_nanos().div_ceil(1_000_000) as libc::c_int) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOMEM | libc::EAGAIN)) => {
                // Don't abandon a child that may be blocked writing output.
                thread::sleep(left.min(Duration::from_millis(10)));
            }
            result => return result,
        }
    }
}

#[cfg(unix)]
fn poll_reader(pty: &File, wake: &IpcStream, timeout: libc::c_int) -> io::Result<ReaderEvent> {
    let mut fds = [poll_fd(pty, libc::POLLIN), poll_fd(wake, libc::POLLIN)];
    // SAFETY: fds contains two valid pollfds.
    match unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Ok(ReaderEvent::Deadline),
        _ if fds[1].revents != 0 => Ok(ReaderEvent::Stop),
        // A PTY hangup can still have trailing bytes to drain.
        _ => Ok(ReaderEvent::Output),
    }
}

/// A terminal size in cells, and of a cell in pixels (0 when unknown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    cols: u16,
    rows: u16,
    cell_width: u16,
    cell_height: u16,
}

impl Geometry {
    fn check(self) -> Result<(), String> {
        let Self {
            cols,
            rows,
            cell_width,
            cell_height,
        } = self;
        if !(2..=MAX_COLS).contains(&cols)
            || !(1..=MAX_ROWS).contains(&rows)
            || usize::from(cols) * usize::from(rows) > MAX_CELLS
        {
            return Err(format!(
                "{cols}x{rows} is outside 2x1 to {MAX_COLS}x{MAX_ROWS}, or over {MAX_CELLS} cells"
            ));
        }
        if cols.checked_mul(cell_width).is_none() || rows.checked_mul(cell_height).is_none() {
            return Err(format!(
                "{cols}x{rows} cells of {cell_width}x{cell_height} pixels is over {} pixels",
                u16::MAX
            ));
        }
        Ok(())
    }

    /// The PTY's size. Pixel sizes are those of the whole text area.
    #[cfg(unix)]
    fn winsize(self) -> libc::winsize {
        libc::winsize {
            ws_row: self.rows,
            ws_col: self.cols,
            ws_xpixel: self.cols.saturating_mul(self.cell_width),
            ws_ypixel: self.rows.saturating_mul(self.cell_height),
        }
    }
}

struct Shim {
    dir: PathBuf,
    intent: Intent,
    info: ChildInfo,
    master: Master,
    term: Mutex<Terminal>,
    state: Mutex<State>,
    search_ready: Condvar,
    /// Signaled on every change to `state` a connection writer or `finish`
    /// may wait on.
    changed: Condvar,
    /// Closed once the child has exited.
    writes: WriteQueue,
    /// Query replies are being dropped because the program isn't reading.
    dropping_replies: AtomicBool,
    next_gen: AtomicU64,
    /// Bumped whenever input is queued for the PTY, so idle metadata polling
    /// resets promptly.
    input_seq: AtomicU64,
    #[cfg(unix)]
    stop_reading: AtomicBool,
    /// The terminal's modes as of the last output published, which input
    /// is encoded for without waiting for the terminal's lock.
    mode: AtomicU32,
    /// Itself, for the threads that wait to run a command.
    me: Weak<Self>,
}

struct Terminal {
    core: Core,
    /// The rendering of the current revision, once a writer needed it.
    snapshot: Option<Arc<Snapshot>>,
}

struct SearchRequest {
    viewer: u64,
    query: FindQuery,
    ready: Instant,
}

#[derive(Default)]
struct State {
    fence: Fence,
    conns: HashMap<u64, Conn>,
    /// The last input number taken of each viewer that numbers its input,
    /// the one that connected last at the back.
    viewers: VecDeque<(u128, u64)>,
    /// One waiting query per viewer, in order of first submission.
    searches: VecDeque<SearchRequest>,
    searching: Option<(u64, Arc<AtomicBool>)>,
    /// The viewer that owns size and theme, and whether by focus.
    owner: Option<Owner>,
    /// The terminal's revision as of the last change published to writers.
    rev: u64,
    /// Bytes read from the PTY.
    out_end: u64,
    /// When input for the program was last queued.
    last_input: Option<Instant>,
    /// Someone sent the program input. Focus reports aren't theirs.
    typed: bool,
    prompt: Prompt,
    /// Since when a shell to run a command in was seen ready for it.
    settling: Option<Instant>,
    /// Input was queued and no output published since: the next output
    /// may be its echo, sent without waiting for the frame interval.
    input_unanswered: bool,
    child_exited: bool,
    exit: Option<ExitInfo>,
    /// The latest of each kind of metadata, for clients that attach later.
    title: Option<String>,
    cwd: Option<String>,
    fg: Option<String>,
}

/// Who sets the terminal's size and theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// A viewer that reported `Focus(true)`; it also gets clipboard writes.
    Focused(u64),
    /// The sole display, which claimed them unfocused.
    Claimed(u64),
}

impl Owner {
    fn id(self) -> u64 {
        match self {
            Self::Focused(id) | Self::Claimed(id) => id,
        }
    }
}

struct Conn {
    role: Role,
    events: VecDeque<Event>,
    /// What the connection negotiated; nothing needing more is queued or
    /// sent. A viewer with `Features::OWNERSHIP` may own the terminal.
    features: Features,
    /// The connection's socket, to cut off a client that falls behind.
    socket: Option<IpcStream>,
    /// The size and theme the client last asked for, applied while it owns
    /// the terminal.
    geometry: Option<Geometry>,
    theme: Option<Theme>,
    /// The client takes frames.
    frames: bool,
    /// Send a full frame next.
    resync: bool,
    /// The terminal revision the last frame was rendered from.
    seen_rev: Option<u64>,
    /// The first output after input came: send the next frame without
    /// waiting for the frame interval.
    urgent: bool,
    /// The client asked for no frames for now (`Request::Frames`): only
    /// the last one, once the program has exited, is sent.
    paused: bool,
    /// Send what is queued, then close. Nothing more is queued.
    closing: bool,
    exit_sent: bool,
    /// Whose numbered input it sends (`Request::ResumeInput`).
    viewer: Option<u128>,
    /// Numbered input was turned away for lack of room: ask for it again
    /// once there is some.
    turned_away: bool,
}

/// What sets when a connection's next frame is due, besides the time.
#[derive(Clone, Copy, Debug, Default)]
struct Pace {
    /// Input came within [`INPUT_WINDOW`].
    typing: bool,
    /// The next frame is a full one.
    resync: bool,
    /// The program has exited.
    exited: bool,
    /// The frame may be an echo of input.
    urgent: bool,
}

/// When a connection's next frame is due at `now`, the last one rendered
/// at `last_frame`, frames following each other within [`BUSY_GAP`] since
/// `busy_since`. A busy screen goes at [`BUSY_FRAME_INTERVAL`] unless the
/// user is typing; once the program has exited no more output can come to
/// share the frame, and an echo is due at once.
fn frame_due(
    now: Instant,
    last_frame: Option<Instant>,
    busy_since: Option<Instant>,
    pace: Pace,
) -> Instant {
    let busy = !pace.typing
        && !pace.resync
        && busy_since.is_some_and(|t| now.duration_since(t) >= BUSY_AFTER);
    let interval = if busy {
        BUSY_FRAME_INTERVAL
    } else {
        FRAME_INTERVAL
    };
    match last_frame {
        Some(t) if !pace.exited && !pace.urgent => t + interval,
        _ => now,
    }
}

/// Queues `event` for connection `id`, unless it is closing or didn't
/// negotiate the features the event needs. An event that states something
/// current replaces a waiting one of its kind, so a burst of bells or titles
/// costs one queued event. A controller's notifications coalesce the same
/// way, since chasmd only tells the user of the latest; a viewer gets every
/// one. A connection with [`MAX_EVENTS`] waiting has stopped reading: it
/// loses its role and ownership and its socket is shut down, so a writer
/// blocked on it returns.
fn queue(st: &mut State, id: u64, event: Event) {
    if let Some(conn) = st.conns.get_mut(&id)
        && !conn.closing
    {
        if !conn.features.contains(event.required_features()) {
            return;
        }
        // Viewers get every notification; chasmd, which tells the user of
        // the latest, only that.
        let controller = conn.role == Role::Controller;
        let kind_of = |e: &Event| match e {
            Event::Effect(Effect::Notify { .. }) if controller => Some(8),
            e => latest_only(e),
        };
        if let Some(kind) = kind_of(&event)
            && let Some(waiting) = conn.events.iter_mut().find(|e| kind_of(e) == Some(kind))
        {
            *waiting = event;
        } else if conn.events.len() >= MAX_EVENTS {
            close_behind(
                id,
                &mut conn.closing,
                &mut conn.events,
                conn.socket.as_ref(),
            );
            st.release(id);
        } else {
            conn.events.push_back(event);
        }
    }
}

/// Writes `event` to connection `id`, which negotiated `features`. An event
/// needing more is a shim bug: it is logged, and the connection closes
/// rather than skip the event.
fn send(stream: &mut IpcStream, id: u64, features: Features, event: &Event) -> Sent {
    match write_gated(stream, features, event) {
        Ok(()) => Sent::Yes,
        Err(e @ chasm_shim_protocol::Error::NotNegotiated(_)) => {
            log!("connection {id}: {e}; closing it");
            debug_assert!(false, "connection {id}: {e}");
            Sent::Failed
        }
        // macOS says `NotConnected` when the client closes during the write.
        Err(chasm_shim_protocol::Error::Io(e))
            if matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
            ) =>
        {
            Sent::HungUp
        }
        Err(_) => Sent::Failed,
    }
}

/// How sending a client an event went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sent {
    Yes,
    /// The client closed the connection. What it sent before that may
    /// still be unread.
    HungUp,
    Failed,
}

/// For an event only the latest of which matters, its kind.
fn latest_only(event: &Event) -> Option<u8> {
    match event {
        Event::Meta(Meta::Title(_)) => Some(0),
        Event::Meta(Meta::Cwd(_)) => Some(1),
        Event::Meta(Meta::Fg { .. }) => Some(2),
        Event::Meta(Meta::Activity { .. }) => Some(3),
        Event::Meta(Meta::Bell { .. }) => Some(4),
        Event::Effect(Effect::Bell) => Some(5),
        Event::Effect(Effect::Clipboard(_)) => Some(6),
        Event::Ownership { .. } => Some(7),
        Event::Found(_) => Some(9),
        Event::InputTaken { resend: false, .. } => Some(10),
        _ => None,
    }
}

/// Refuses more text than one event may carry.
fn check_text(event: &InputEvent) -> Result<(), Event> {
    let text = match event {
        InputEvent::Paste(text) | InputEvent::ImeCommit { text } => text.len(),
        InputEvent::Key { key, text, .. } => {
            let key = match key {
                Key::Char(c) => c.len(),
                _ => 0,
            };
            key + text.as_ref().map_or(0, String::len)
        }
        _ => 0,
    };
    if text <= MAX_INPUT_TEXT {
        return Ok(());
    }
    let detail =
        format!("{text} bytes of text is over the {MAX_INPUT_TEXT}-byte limit; nothing was sent");
    Err(refused(Refusal::BadRequest, None, detail))
}

/// The refusal for `len` bytes of input the queue rejected.
fn not_queued(why: Rejected, len: usize) -> Event {
    match why {
        Rejected::Full => refused(
            Refusal::Unavailable,
            None,
            "the program isn't reading its input; this input was dropped",
        ),
        Rejected::TooLarge => refused(
            Refusal::BadRequest,
            None,
            format!("{len} bytes of input is more than the PTY queue holds"),
        ),
        Rejected::Closed => refused(Refusal::ChildExited, None, "input not sent"),
    }
}

impl Shim {
    fn new(dir: &Path, intent: Intent, info: ChildInfo, master: Master, core: Core) -> Arc<Self> {
        let mode = AtomicU32::new(core.mode().bits());
        Arc::new_cyclic(|me| Self {
            dir: dir.to_owned(),
            intent,
            info,
            master,
            term: Mutex::new(Terminal {
                core,
                snapshot: None,
            }),
            state: Mutex::new(State::default()),
            search_ready: Condvar::new(),
            changed: Condvar::new(),
            writes: WriteQueue::new(WRITE_BUDGET, REPLY_RESERVE),
            dropping_replies: AtomicBool::new(false),
            next_gen: AtomicU64::new(0),
            input_seq: AtomicU64::new(0),
            #[cfg(unix)]
            stop_reading: AtomicBool::new(false),
            mode,
            me: me.clone(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn term(&self) -> MutexGuard<'_, Terminal> {
        self.term.lock().unwrap()
    }

    fn submit_find(&self, id: u64, query: FindQuery) {
        let immediate = find::immediate(&query, || self.term().core.history_gen());
        let mut st = self.state();
        if !st.conns.get(&id).is_some_and(|c| !c.closing) || st.exit.is_some() {
            return;
        }
        st.cancel_running(id);
        if let Some(found) = immediate {
            st.searches.retain(|s| s.viewer != id);
            queue(&mut st, id, Event::Found(found));
            self.changed.notify_all();
            return;
        }
        let request = SearchRequest {
            viewer: id,
            query,
            ready: Instant::now(),
        };
        if let Some(waiting) = st.searches.iter_mut().find(|s| s.viewer == id) {
            *waiting = request;
        } else {
            st.searches.push_back(request);
        }
        self.search_ready.notify_one();
    }

    fn read_search(&self, batch: &mut find::Batch) -> bool {
        batch.read(&self.term().core)
    }

    fn search_next(&self, read: impl FnMut(&mut find::Batch) -> bool) -> bool {
        let mut st = self.state();
        while st.exit.is_none() {
            let now = Instant::now();
            let Some(index) = st.searches.iter().position(|s| s.ready <= now) else {
                st = match st.searches.iter().map(|s| s.ready).min() {
                    Some(ready) => self.search_ready.wait_timeout(st, ready - now).unwrap().0,
                    None => self.search_ready.wait(st).unwrap(),
                };
                continue;
            };
            let mut request = st.searches.remove(index).unwrap();
            let id = request.viewer;
            let cancelled = Arc::new(AtomicBool::new(false));
            st.searching = Some((id, cancelled.clone()));
            drop(st);
            let answer = find::find(&request.query, read, || cancelled.load(Ordering::Relaxed));
            st = self.state();
            st.searching = None;
            if !cancelled.load(Ordering::Relaxed) && st.exit.is_none() {
                if let Some(found) = answer {
                    queue(&mut st, id, Event::Found(found));
                    self.changed.notify_all();
                } else {
                    // Coalesce resize bursts without delaying fresh queries.
                    request.ready = Instant::now() + Duration::from_millis(75);
                    st.searches.push_back(request);
                }
            }
            return true;
        }
        false
    }

    /// Queues an answer to the program's query. One that doesn't fit even
    /// the reserve is dropped: output keeps being read either way.
    fn send_reply(&self, bytes: Vec<u8>) {
        match self.writes.push(bytes, Class::Reply) {
            Ok(()) => self.dropping_replies.store(false, Ordering::Relaxed),
            Err(Rejected::Full | Rejected::TooLarge) => {
                if !self.dropping_replies.swap(true, Ordering::Relaxed) {
                    log!("the program isn't reading its input; dropping query replies");
                }
            }
            Err(Rejected::Closed) => {}
        }
    }

    /// Feeds PTY output to the terminal until the PTY ends, or until
    /// the drain grace runs out once the child is gone.
    #[cfg(unix)]
    fn read_pty(&self, pty: File, wake: IpcStream) {
        if let Err(e) = self.read_until_end(pty, wake) {
            log!("cannot poll the PTY: {e}");
        }
        // A synchronized update the program never ended shows as it is.
        let mut term = self.term();
        let mut out = Vec::new();
        term.core.stop_sync(&mut out);
        self.publish(Some(&term), 0, out);
    }

    #[cfg(unix)]
    fn read_until_end(&self, mut pty: File, wake: IpcStream) -> io::Result<()> {
        let mut buf = vec![0; MAX_LOCKED_READ];
        let mut meta_interval = META_INTERVAL;
        let mut next_meta = Instant::now() + meta_interval;
        let mut reported = Reported::default();
        let mut sync_deadline = None;
        // Whether the last batch stopped with output still waiting.
        let mut more = false;
        loop {
            match wait_reader(
                &self.stop_reading,
                more,
                next_meta,
                sync_deadline,
                Instant::now,
                |ms| poll_reader(&pty, &wake, ms),
            )? {
                ReaderEvent::Stop => return Ok(()),
                ReaderEvent::Deadline => {}
                ReaderEvent::Output => {
                    let batch = self.read_batch(&mut pty, &mut buf);
                    sync_deadline = batch.sync_deadline;
                    if batch.ended {
                        return Ok(());
                    }
                    more = !batch.drained;
                    meta_interval = META_INTERVAL;
                    let soon = Instant::now() + META_INTERVAL;
                    if next_meta > soon {
                        next_meta = soon;
                    }
                }
            }
            let now = Instant::now();
            if sync_deadline.is_some_and(|d| d <= now) {
                let mut term = self.term();
                let mut out = Vec::new();
                term.core.stop_sync(&mut out);
                sync_deadline = term.core.sync_deadline();
                self.publish(Some(&term), 0, out);
            }
            if now >= next_meta {
                if self.report_meta(&mut reported) {
                    meta_interval = META_INTERVAL;
                } else {
                    meta_interval = (meta_interval * 2).min(MAX_META_INTERVAL);
                }
                next_meta = now + meta_interval;
            }
        }
    }

    /// Reads and parses what the PTY has, up to [`MAX_LOCKED_READ`] bytes
    /// under one lock of the terminal, and publishes it once.
    #[cfg(unix)]
    fn read_batch(&self, pty: &mut File, buf: &mut [u8]) -> Batch {
        let mut term = self.term();
        let mut out = Vec::new();
        let (mut read, mut ended, mut drained) = (0, false, false);
        while read < MAX_LOCKED_READ {
            let room = buf.len().min(MAX_LOCKED_READ - read);
            match pty.read(&mut buf[..room]) {
                // EIO is how macOS reports a PTY whose slave side is
                // closed.
                Ok(0) => ended = true,
                Err(e) if e.raw_os_error() == Some(libc::EIO) => ended = true,
                Ok(n) => {
                    term.core.feed(&buf[..n], &mut out);
                    read += n;
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => drained = true,
                Err(e) => {
                    log!("cannot read the PTY: {e}");
                    ended = true;
                }
            }
            break;
        }
        let sync_deadline = term.core.sync_deadline();
        if read > 0 || !out.is_empty() {
            self.publish(Some(&term), read as u64, out);
        }
        Batch {
            ended,
            drained,
            sync_deadline,
        }
    }

    /// Hands what the terminal produced to the PTY and the clients, and,
    /// given the terminal, publishes its revision. Called with the terminal
    /// locked, so what clients see follows the terminal's order: a client
    /// admitted after an effect never gets it.
    fn publish(&self, term: Option<&Terminal>, read: u64, out: Vec<Output>) {
        if let Some(term) = term {
            self.mode.store(term.core.mode().bits(), Ordering::Relaxed);
        }
        let mut events = Vec::new();
        let mut marks = Vec::new();
        for output in out {
            match output {
                Output::Mark(mark, at) => marks.push((mark, at)),
                Output::Reply(bytes) => self.send_reply(bytes),
                Output::Effect(effect) => events.push(Event::Effect(effect)),
                Output::Meta(meta) => events.push(Event::Meta(meta)),
            }
        }
        let mut st = self.state();
        for (mark, at) in marks {
            st.prompt.mark(mark, at);
        }
        // Writers that already have a frame to send wait for its time and
        // need no wake-up for a newer revision, which that frame will
        // show; under a flood that is every batch.
        let mut wake = !events.is_empty();
        if let Some(term) = term {
            wake |= st.advance(term.core.rev());
        }
        st.out_end += read;
        for event in events {
            if let Event::Meta(meta) = &event {
                st.remember(meta);
            }
            // Clipboard writes are for the owner, or while there is none
            // for displays that can't own; notifications for displays and
            // the controller, which tells the app while no display is
            // attached; other effects for displays, and metadata for every
            // client.
            let ids: Vec<u64> = match (&event, st.focused()) {
                (Event::Effect(Effect::Clipboard(_)), Some(owner)) => vec![owner],
                (Event::Effect(Effect::Clipboard(_)), None) => (st.conns.iter())
                    .filter(|(_, c)| c.frames && !c.features.contains(Features::OWNERSHIP))
                    .map(|(id, _)| *id)
                    .collect(),
                (Event::Effect(Effect::Notify { .. }), _) => (st.conns.iter())
                    .filter(|(_, c)| c.frames || c.role == Role::Controller)
                    .map(|(id, _)| *id)
                    .collect(),
                (Event::Effect(_), _) => (st.conns.iter())
                    .filter(|(_, c)| c.frames)
                    .map(|(id, _)| *id)
                    .collect(),
                _ => st.conns.keys().copied().collect(),
            };
            for id in ids {
                queue(&mut st, id, event.clone());
            }
        }
        drop(st);
        if wake {
            self.changed.notify_all();
        }
    }

    /// Sends `Meta::Activity` if output arrived since the last report,
    /// `Meta::Fg` if the foreground process changed, and `Meta::Cwd` if
    /// the child moved to another directory. Returns whether any I/O or
    /// metadata change occurred.
    fn report_meta(&self, reported: &mut Reported) -> bool {
        let (out_end, cwd) = {
            let st = self.state();
            (st.out_end, st.cwd.clone())
        };
        let input_seq = self.input_seq.load(Ordering::Relaxed);
        let had_io = out_end != reported.out_end || input_seq != reported.input_seq;
        reported.input_seq = input_seq;
        let mut out = Vec::new();
        if out_end != reported.out_end {
            reported.out_end = out_end;
            out.push(Output::Meta(Meta::Activity {
                out_offset: out_end,
            }));
        }
        #[cfg(windows)]
        let name = windows::foreground(self.info.pid).map(|(_, name)| name);
        // SAFETY: the master is open.
        #[cfg(unix)]
        let pgid = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        #[cfg(unix)]
        let name = (pgid > 0).then(|| proc_name(pgid)).flatten();
        if name.is_some() && name != reported.fg {
            reported.fg.clone_from(&name);
            out.push(Output::Meta(Meta::Fg {
                name: name.unwrap_or_default(),
            }));
        }
        // The child's own directory, not the foreground job's: a shell
        // reopens where it was. A shell that reports its directory
        // (OSC 7) spells it as the user does, through symlinks, so a report
        // since the last look only moves the baseline the kernel's path is
        // compared with. A report needn't name the child's directory: a
        // shell run inside it reports its own. When OSC 7 is active and the
        // PTY has been quiet past one follow-up tick, skip polling proc_cwd.
        let osc7_changed = cwd != reported.cwd;
        if osc7_changed {
            reported.osc7_active = true;
            reported.cwd = cwd;
            reported.sampled = proc_cwd(self.info.pid);
        } else if (had_io || reported.just_active || !reported.osc7_active)
            && let Some(now) = proc_cwd(self.info.pid)
            && reported.sampled.as_ref() != Some(&now)
        {
            reported.sampled = Some(now.clone());
            if reported.cwd.as_ref() != Some(&now) {
                reported.cwd = Some(now.clone());
                out.push(Output::Meta(Meta::Cwd(now)));
            }
        }
        reported.just_active = had_io;
        let changed = had_io || osc7_changed || !out.is_empty();
        if !out.is_empty() {
            self.publish(None, 0, out);
        }
        changed
    }

    /// The current rendering, made at most once per terminal revision.
    fn snapshot(&self) -> Arc<Snapshot> {
        let mut term = self.term();
        let rev = term.core.rev();
        if let Some(snap) = &term.snapshot
            && snap.rev == rev
        {
            return snap.clone();
        }
        let snap = Arc::new(Snapshot::of(&mut term.core));
        term.snapshot = Some(snap.clone());
        snap
    }

    /// Sends a connection's queued events and frames, then `Exited`, until
    /// it closes.
    fn stream_events(&self, id: u64, mut stream: IpcStream) {
        enum Next {
            Event(Event),
            Frame { resync: bool },
            Exited(Event),
            Close,
        }
        let _ = stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT));
        let Some(features) = self.state().conns.get_mut(&id).map(|c| {
            c.socket = stream.try_clone().ok();
            c.features
        }) else {
            return;
        };
        let mut frames = ClientFrames::new(features);
        // The last frame sent, its storage kept for the next one.
        let mut spare = None;
        // When the last frame was rendered, whether or not it was sent.
        let mut last_frame: Option<Instant> = None;
        // Since when frames have followed each other within `BUSY_GAP`.
        let mut busy_since: Option<Instant> = None;
        let ended = loop {
            let next = {
                let mut st = self.state();
                loop {
                    let (rev, exit) = (st.rev, st.exit.clone());
                    let typing = st.last_input.is_some_and(|t| t.elapsed() < INPUT_WINDOW);
                    let Some(conn) = st.conns.get_mut(&id) else {
                        break Next::Close;
                    };
                    let dirty = conn.frames
                        && (!conn.paused || exit.is_some())
                        && (conn.resync || conn.seen_rev != Some(rev));
                    // Once the program has exited, its last frame goes
                    // ahead of events still queued; `Exited` follows them
                    // all. A connection that has had no frame yet gets its
                    // `HelloAck` first.
                    let last = exit.is_some() && dirty && !conn.closing && conn.seen_rev.is_some();
                    if !last && let Some(event) = conn.events.pop_front() {
                        break Next::Event(event);
                    }
                    if conn.closing {
                        break Next::Close;
                    }
                    if dirty {
                        let now = Instant::now();
                        let due = frame_due(
                            now,
                            last_frame,
                            busy_since,
                            Pace {
                                typing,
                                resync: conn.resync,
                                exited: exit.is_some(),
                                urgent: conn.urgent,
                            },
                        );
                        if now >= due {
                            conn.urgent = false;
                            break Next::Frame {
                                resync: std::mem::take(&mut conn.resync),
                            };
                        }
                        st = self.changed.wait_timeout(st, due - now).unwrap().0;
                        continue;
                    }
                    if let Some(exit) = exit
                        && !conn.exit_sent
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
                Next::Close => break Sent::Yes,
                Next::Event(event) => send(&mut stream, id, features, &event),
                Next::Frame { resync } => {
                    // Frames are paced from when they start, so the
                    // interval is the period whatever building one takes.
                    let started = Instant::now();
                    if resync {
                        frames.resync();
                    }
                    let snap = self.snapshot();
                    // The revision rendered, which may be newer than the
                    // one that made the connection dirty.
                    if let Some(conn) = self.state().conns.get_mut(&id) {
                        conn.seen_rev = Some(snap.rev);
                    }
                    let next_gen = || self.next_gen.fetch_add(1, Ordering::Relaxed) + 1;
                    // Paced even when nothing visible changed: rendering
                    // is the work pacing saves.
                    busy_since = match last_frame {
                        Some(t) if started.duration_since(t) <= BUSY_GAP => {
                            Some(busy_since.unwrap_or(t))
                        }
                        _ => None,
                    };
                    last_frame = Some(started);
                    match frames.frame_reusing(&snap, next_gen, spare.take()) {
                        Some(frame) => {
                            drop(snap);
                            let frame = Event::Frame(frame);
                            let sent = send(&mut stream, id, features, &frame);
                            if let Event::Frame(frame) = frame {
                                spare = Some(frame);
                            }
                            sent
                        }
                        None => Sent::Yes,
                    }
                }
                Next::Exited(event) => {
                    let sent = send(&mut stream, id, features, &event);
                    if sent == Sent::Yes
                        && let Some(conn) = self.state().conns.get_mut(&id)
                    {
                        conn.exit_sent = true;
                    }
                    self.changed.notify_all();
                    sent
                }
            };
            if sent != Sent::Yes {
                break sent;
            }
        };
        if ended == Sent::HungUp {
            // A line typed just before the view closed still reaches the
            // program: the connection may act until its reader has read
            // everything the client sent, and marks it closing.
            let st = self.state();
            drop(
                self.changed
                    .wait_while(st, |st| st.conns.get(&id).is_some_and(|c| !c.closing))
                    .unwrap(),
            );
        }
        self.leave(id, true);
        let _ = stream.shutdown(Shutdown::Both);
    }

    /// Whether connection `id` may still act: it exists and isn't closing,
    /// as a fenced controller is.
    fn live(&self, id: u64) -> bool {
        self.state().conns.get(&id).is_some_and(|c| !c.closing)
    }

    fn input(&self, id: u64, event: InputEvent) {
        if let Err(refusal) = check_text(&event) {
            self.reply(id, refusal);
            return;
        }
        match event {
            InputEvent::Theme {
                fg,
                bg,
                cursor,
                ansi,
            } => {
                let theme = Theme {
                    fg,
                    bg,
                    cursor,
                    ansi,
                };
                self.set_display(id, None, Some(theme));
            }
            InputEvent::Focus(focused) => self.focus(id, focused),
            event => {
                if let Err(refusal) = self.push_input(self.encode(&event), true) {
                    self.reply(id, refusal);
                }
            }
        }
    }

    fn encode(&self, event: &InputEvent) -> Vec<u8> {
        let mode = TermMode::from_bits_truncate(self.mode.load(Ordering::Relaxed));
        encode(event, mode)
    }

    /// Connection `id` goes on with the input of `viewer`.
    fn resume_input(&self, id: u64, viewer: u128) {
        let mut st = self.state();
        if let Some(conn) = st.conns.get_mut(&id) {
            conn.viewer = Some(viewer);
        }
        let taken = st.resume_viewer(viewer);
        queue(&mut st, id, Event::InputResumed { taken });
        drop(st);
        self.changed.notify_all();
    }

    /// Takes input `seq` of connection `id`'s viewer if it is the next, all
    /// under the state's lock, so that two connections of a viewer can't
    /// both have it taken.
    fn numbered_input(&self, id: u64, seq: u64, event: &InputEvent) {
        // Input that can never be taken still uses up its number.
        let bytes = match event {
            InputEvent::Theme { .. } | InputEvent::Focus(_) => Err(refused(
                Refusal::BadRequest,
                None,
                "themes and focus aren't numbered",
            )),
            event => check_text(event).map(|()| self.encode(event)),
        };
        let mut st = self.state();
        let Some(last) = st.taken(id) else {
            drop(st);
            let detail = "numbered input before ResumeInput";
            self.reply(id, refused(Refusal::BadRequest, None, detail));
            return;
        };
        if seq > last + 1 {
            // Input before it was turned away, and both come again.
            return;
        }
        if seq == last + 1 {
            let refusal = match bytes {
                Err(refusal) => Some(refusal),
                Ok(bytes) => {
                    let len = bytes.len();
                    match self.push_locked(&mut st, bytes, true) {
                        Ok(()) => None,
                        Err(Rejected::Full) => {
                            if let Some(conn) = st.conns.get_mut(&id) {
                                conn.turned_away = true;
                            }
                            return;
                        }
                        Err(e) => Some(not_queued(e, len)),
                    }
                }
            };
            st.set_taken(id, seq);
            if let Some(refusal) = refusal {
                queue(&mut st, id, refusal);
            }
        }
        let seq = seq.max(last);
        let resend = false;
        queue(&mut st, id, Event::InputTaken { seq, resend });
        drop(st);
        self.changed.notify_all();
    }

    /// Asks the viewers whose numbered input was turned away to send it
    /// again.
    fn ask_again(&self) {
        let mut st = self.state();
        let ids: Vec<u64> = (st.conns.iter_mut())
            .filter_map(|(id, c)| std::mem::take(&mut c.turned_away).then_some(*id))
            .collect();
        for id in ids {
            if let Some(seq) = st.taken(id) {
                let resend = true;
                queue(&mut st, id, Event::InputTaken { seq, resend });
            }
        }
        drop(st);
        self.changed.notify_all();
    }

    /// Queues input for the program, or says why it can't be. `typed` says
    /// whether someone sent it, rather than the terminal reporting a change.
    fn push_input(&self, bytes: Vec<u8>, typed: bool) -> Result<(), Event> {
        let len = bytes.len();
        self.push_locked(&mut self.state(), bytes, typed)
            .map_err(|e| not_queued(e, len))
    }

    fn push_locked(&self, st: &mut State, bytes: Vec<u8>, typed: bool) -> Result<(), Rejected> {
        if bytes.is_empty() {
            return Ok(());
        }
        // Marked before the state is unlocked, so the echo can't be
        // published first. The queue's lock never takes the state's.
        let mut prompt = st.prompt;
        if typed {
            prompt.input(&bytes);
        }
        self.writes.push(bytes, Class::Input)?;
        self.input_seq.fetch_add(1, Ordering::Relaxed);
        st.prompt = prompt;
        st.last_input = Some(Instant::now());
        st.input_unanswered = true;
        st.typed |= typed;
        Ok(())
    }

    /// Types `command` at the shell's prompt, now or once it is there within
    /// `wait`, and tells connection `id`.
    fn run_command(&self, id: u64, request: u64, command: String, wait: Duration) {
        if let Err(refusal) = check_text(&InputEvent::Paste(command.clone())) {
            self.reply(id, refusal);
            return self.ran(id, request, false);
        }
        if wait.is_zero() {
            let typed = self.try_run(&command, false) == Some(At::Prompt);
            return self.ran(id, request, typed);
        }
        let Some(me) = self.me.upgrade() else {
            return;
        };
        let until = Instant::now() + wait.min(MAX_RUN_WAIT);
        thread::spawn(move || {
            // The command is for who asked: not typed once they are gone.
            let typed = loop {
                if !me.live(id) || Instant::now() >= until {
                    break false;
                }
                match me.try_run(&command, true) {
                    Some(At::Prompt) => break true,
                    // The user goes on by hand.
                    Some(At::Typed) => break false,
                    _ => thread::sleep(RUN_POLL),
                }
            };
            me.ran(id, request, typed);
        });
    }

    fn ran(&self, id: u64, request: u64, typed: bool) {
        self.reply(id, Event::Ran { id: request, typed });
    }

    /// Types `command` if the shell is surely at its prompt with nothing
    /// typed, and says where it was; `None` if the command wasn't typed
    /// though it may be there. A `new` shell has to stay there a moment,
    /// and needs no mark. Looked at and typed with the terminal and the
    /// state held, so no output is parsed and nothing else typed between.
    fn try_run(&self, command: &str, new: bool) -> Option<At> {
        let term = self.term();
        let mut st = self.state();
        let mode = term.core.mode();
        let whole_pastes = mode.contains(TermMode::BRACKETED_PASTE);
        let at = st.prompt.at(term.core.cursor(), whole_pastes);
        let settle = match at {
            At::Prompt if !new || whole_pastes => Duration::ZERO,
            At::Prompt => RUN_SETTLE,
            At::Unmarked if new && !st.typed && (whole_pastes || self.edits_line()) => {
                RUN_SETTLE_UNMARKED
            }
            _ => {
                st.settling = None;
                return Some(at);
            }
        };
        let reads = !st.child_exited
            && !mode.contains(TermMode::ALT_SCREEN)
            && term.core.sync_deadline().is_none()
            && self.reads_line();
        if !reads {
            st.settling = None;
            return None;
        }
        let since = *st.settling.get_or_insert_with(Instant::now);
        if since.elapsed() < settle {
            return None;
        }
        st.settling = None;
        let bytes = encode::command(command, mode);
        self.push_locked(&mut st, bytes, true).ok()?;
        st.prompt.ran();
        Some(At::Prompt)
    }

    /// Whether the shell itself reads the terminal, a key at a time as its
    /// line editor does: programs run in groups of their own, and it gives
    /// the terminal back its line mode for what it runs.
    #[cfg(unix)]
    fn reads_line(&self) -> bool {
        // SAFETY: the master is open.
        (unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) }) == self.info.pgid
            && (self.termios()).is_some_and(|t| t.c_lflag & libc::ICANON == 0)
    }

    /// Whether the terminal is as a line editor has it, which also echoes
    /// keys itself and tells Enter from a line feed. A shell's `read` of a
    /// key leaves Enter as it is. For editors that don't take whole pastes,
    /// as bash 3.2's, which macOS has.
    #[cfg(unix)]
    fn edits_line(&self) -> bool {
        self.termios().is_some_and(|t| {
            t.c_lflag & (libc::ICANON | libc::ECHO) == 0 && t.c_iflag & libc::ICRNL == 0
        })
    }

    #[cfg(unix)]
    fn termios(&self) -> Option<libc::termios> {
        // SAFETY: the master is open, and `termios` is plain data that is
        // read only once filled in.
        unsafe {
            let mut termios = std::mem::zeroed::<libc::termios>();
            (libc::tcgetattr(self.master.as_raw_fd(), &mut termios) == 0).then_some(termios)
        }
    }

    #[cfg(windows)]
    fn reads_line(&self) -> bool {
        false
    }

    #[cfg(windows)]
    fn edits_line(&self) -> bool {
        false
    }

    /// Handles a focus report from `id`. Gaining focus makes a viewer that
    /// negotiated ownership the owner, and applies the size and theme it
    /// asked for. The report reaches the program, if it asked for them,
    /// unless another viewer owns the terminal. All under the terminal
    /// lock, so reports reach the program in the order ownership moved.
    fn focus(&self, id: u64, focused: bool) {
        let mut term = self.term();
        let mut st = self.state();
        let Some(conn) = st.conns.get(&id).filter(|c| !c.closing) else {
            return;
        };
        let (geometry, theme) = (conn.geometry, conn.theme);
        if focused
            && conn.features.contains(Features::OWNERSHIP)
            && st.owner != Some(Owner::Focused(id))
        {
            queue(&mut st, id, Event::Ownership { owned: true });
            // Telling it may have closed it, as too far behind.
            if !st.conns.get(&id).is_some_and(|c| !c.closing) {
                drop(st);
                self.changed.notify_all();
                return;
            }
            // A claimant was never told it owned.
            if let Some(Owner::Focused(old)) = st.owner.replace(Owner::Focused(id)) {
                queue(&mut st, old, Event::Ownership { owned: false });
            }
            drop(st);
            self.changed.notify_all();
            self.apply(&mut term, geometry, theme);
        } else {
            let forward = st.focused().is_none_or(|owner| owner == id);
            drop(st);
            if !forward {
                return;
            }
        }
        let report = encode(&InputEvent::Focus(focused), term.core.mode());
        if let Err(refusal) = self.push_input(report, false) {
            drop(term);
            self.reply(id, refusal);
        }
    }

    fn resize(&self, id: u64, geometry: Geometry) {
        match geometry.check() {
            Ok(()) => self.set_display(id, Some(geometry), None),
            Err(detail) => self.reply(id, refused(Refusal::BadRequest, None, detail)),
        }
    }

    /// Records the size or theme connection `id` asks for, and applies it
    /// if the connection has the say: it owns or claimed the terminal, a
    /// size claims it, or nobody owns it and the connection didn't
    /// negotiate ownership. Only a display viewer has it.
    fn set_display(&self, id: u64, geometry: Option<Geometry>, theme: Option<Theme>) {
        let mut term = self.term();
        let mut st = self.state();
        let claims = geometry.is_some() && st.owner.is_none() && st.claimant() == Some(id);
        let owner = st.owner;
        let Some(conn) = st.conns.get_mut(&id).filter(|c| !c.closing) else {
            return;
        };
        if conn.role == Role::Controller || !conn.frames {
            drop(st);
            drop(term);
            let detail = "only a display sizes and themes the terminal";
            self.reply(id, refused(Refusal::Unsupported, None, detail));
            return;
        }
        conn.geometry = geometry.or(conn.geometry);
        conn.theme = theme.or(conn.theme);
        let applies = match owner {
            Some(owner) => owner.id() == id,
            None => !conn.features.contains(Features::OWNERSHIP),
        };
        if claims {
            let (geometry, theme) = (conn.geometry, conn.theme);
            st.owner = Some(Owner::Claimed(id));
            drop(st);
            self.apply(&mut term, geometry, theme);
        } else if applies {
            drop(st);
            self.apply(&mut term, geometry, theme);
        }
    }

    /// Forgets connection `id`, closing or gone, as the controller and the
    /// owner, and lets the display left alone, if nobody owns the terminal,
    /// claim it with the size and theme it asked for last. In one step, so
    /// a client attaching meanwhile can't stop the claim.
    fn leave(&self, id: u64, gone: bool) {
        let mut term = self.term();
        let mut st = self.state();
        if gone {
            st.conns.remove(&id);
        } else if let Some(conn) = st.conns.get_mut(&id) {
            conn.closing = true;
        }
        st.release(id);
        self.changed.notify_all();
        if st.owner.is_some() || st.child_exited {
            return;
        }
        let Some(id) = st.claimant() else {
            return;
        };
        let conn = &st.conns[&id];
        let (Some(geometry), theme) = (conn.geometry, conn.theme) else {
            return;
        };
        st.owner = Some(Owner::Claimed(id));
        drop(st);
        self.apply(&mut term, Some(geometry), theme);
    }

    /// Sets the terminal's theme and the PTY's size, publishing a resize.
    fn apply(&self, term: &mut Terminal, geometry: Option<Geometry>, theme: Option<Theme>) {
        if let Some(theme) = theme {
            term.core.set_theme(theme);
        }
        let Some(geometry) = geometry else {
            return;
        };
        // The program redraws on SIGWINCH, onto the resized grid, and its
        // size queries see the new cell size. The kernel signals only a
        // change, so setting the size the PTY has is harmless.
        let mut out = Vec::new();
        term.core.resize(geometry.cols, geometry.rows, &mut out);
        term.core
            .set_cell_size(geometry.cell_width, geometry.cell_height);
        #[cfg(windows)]
        self.master.resize(geometry);
        // SAFETY: the master is open and the winsize is valid.
        #[cfg(unix)]
        if unsafe {
            libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ,
                &geometry.winsize(),
            )
        } == -1
        {
            log!("cannot resize the PTY: {}", io::Error::last_os_error());
        }
        self.publish(Some(term), 0, out);
    }

    /// After the reader finishes, writes `last_frame.bin` and `exit.json`
    /// and lets clients see the last frame and `Exited`.
    fn finish(&self, status: ExitStatus, ran: Duration) -> Result<(), String> {
        self.save_last_frame();
        let (final_offset, typed) = {
            let st = self.state();
            (st.out_end, st.typed)
        };
        let exit = ExitInfo {
            status: status.code(),
            #[cfg(windows)]
            signal: None,
            #[cfg(unix)]
            signal: status.signal(),
            final_offset,
            spool_broken_at: None,
            ran_ms: Some(u64::try_from(ran.as_millis()).unwrap_or(u64::MAX)),
            typed,
        };
        session_dir::write_json_atomic(&self.dir, EXIT, &exit)
            .map_err(|e| format!("cannot write {EXIT}: {e}"))?;
        session_dir::remove_pastes(&self.dir);
        let mut st = self.state();
        st.exit = Some(exit);
        if let Some((_, cancelled)) = &st.searching {
            cancelled.store(true, Ordering::Relaxed);
        }
        self.search_ready.notify_one();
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

    /// Keeps the screen the child left for a viewer that attaches only
    /// after the shim is gone, as one for a command that failed at once
    /// does. Without the shim no `GetRows` is answered, so it has no
    /// scrollback.
    fn save_last_frame(&self) {
        let snap = self.snapshot();
        let Some(mut frame) = ClientFrames::new(Features::EMPTY).frame(&snap, || 1) else {
            return;
        };
        frame.history_len = 0;
        let saved = chasm_shim_protocol::encode_msg(&frame)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                session_dir::write_ephemeral(&self.dir, LAST_FRAME, &bytes)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = saved {
            log!("cannot write {LAST_FRAME}: {e}");
        }
    }
}

impl State {
    /// The last input taken of `viewer`, which connected, if it is known.
    /// Forgets the viewers longest gone beyond [`MAX_VIEWERS`].
    fn resume_viewer(&mut self, viewer: u128) -> Option<u64> {
        let known = self.viewers.iter().position(|(v, _)| *v == viewer);
        let taken = known.and_then(|i| self.viewers.remove(i)).map(|(_, n)| n);
        self.viewers.push_back((viewer, taken.unwrap_or(0)));
        let conns = &self.conns;
        let mut excess = self.viewers.len().saturating_sub(MAX_VIEWERS);
        self.viewers.retain(|(v, _)| {
            let forget = excess > 0 && !conns.values().any(|c| c.viewer == Some(*v));
            excess -= usize::from(forget);
            !forget
        });
        taken
    }

    /// The last input taken of connection `id`'s viewer.
    fn taken(&self, id: u64) -> Option<u64> {
        let viewer = self.conns.get(&id)?.viewer?;
        (self.viewers.iter().rev())
            .find(|(v, _)| *v == viewer)
            .map(|(_, taken)| *taken)
    }

    fn set_taken(&mut self, id: u64, seq: u64) {
        let viewer = self.conns.get(&id).and_then(|c| c.viewer);
        let mut viewers = self.viewers.iter_mut().rev();
        if let Some((_, taken)) = viewers.find(|(v, _)| Some(*v) == viewer) {
            *taken = seq;
        }
    }

    fn cancel_running(&self, id: u64) {
        if let Some((viewer, cancelled)) = &self.searching
            && *viewer == id
        {
            cancelled.store(true, Ordering::Relaxed);
        }
    }

    /// Takes the terminal's revision `rev` as published: the first output
    /// after input makes the next frame of every connection taking frames
    /// now due at once, as it may be the input's echo. Returns whether a
    /// writer must wake: one that was up to date, or one with an echo to
    /// send.
    fn advance(&mut self, rev: u64) -> bool {
        if self.rev == rev {
            return false;
        }
        let shown = Some(self.rev);
        self.rev = rev;
        let urgent = std::mem::take(&mut self.input_unanswered);
        let mut wake = false;
        for conn in self.conns.values_mut() {
            let frames = conn.frames && !conn.paused;
            conn.urgent |= urgent && frames;
            wake |= frames && (urgent || conn.seen_rev == shown);
        }
        wake
    }

    /// Forgets `id` as the controller and the owner.
    fn release(&mut self, id: u64) {
        self.cancel_running(id);
        self.searches.retain(|s| s.viewer != id);
        self.fence.release(id);
        if self.owner.is_some_and(|owner| owner.id() == id) {
            self.owner = None;
        }
    }

    /// The viewer that owns the terminal by focus.
    fn focused(&self) -> Option<u64> {
        match self.owner {
            Some(Owner::Focused(id)) => Some(id),
            _ => None,
        }
    }

    /// The display that may claim the terminal unfocused: the only one
    /// attached, if it negotiated the claim.
    fn claimant(&self) -> Option<u64> {
        let mut displays =
            (self.conns.iter()).filter(|(_, c)| c.role == Role::Viewer && c.frames && !c.closing);
        match (displays.next(), displays.next()) {
            (Some((id, c)), None) if c.features.contains(Features::CLAIM_GEOMETRY) => Some(*id),
            _ => None,
        }
    }

    fn remember(&mut self, meta: &Meta) {
        match meta {
            Meta::Title(title) => self.title = Some(title.clone()),
            Meta::Cwd(cwd) => self.cwd = Some(cwd.clone()),
            Meta::Fg { name } => self.fg = Some(name.clone()),
            _ => {}
        }
    }

    /// The metadata a client attaching now should start from. Bells,
    /// activity and command ends are moments, not state, and aren't
    /// repeated.
    fn current_meta(&self) -> Vec<Event> {
        let title = self.title.clone().map(Meta::Title);
        let cwd = self.cwd.clone().map(Meta::Cwd);
        let fg = self.fg.clone().map(|name| Meta::Fg { name });
        [title, cwd, fg]
            .into_iter()
            .flatten()
            .map(Event::Meta)
            .collect()
    }
}

impl Service for Shim {
    fn features(&self, hello: &Hello) -> Features {
        // Any connection may type.
        let mut features =
            Features::KEY_EVENTS.0 | Features::IME_COMMIT.0 | Features::NUMBERED_INPUT.0;
        if cfg!(unix) {
            features |= Features::RUN.0;
        }
        if hello.frames {
            features |= Features::PALETTE_RESETS.0
                | Features::PACKED_FRAMES.0
                | Features::PAUSE_FRAMES.0
                | Features::FIND.0
                | Features::CLEAR.0;
            // Only a display can own the terminal, and claim it only with
            // ownership.
            if hello.role == Role::Viewer {
                features |= Features::OWNERSHIP.0;
                if hello.features.contains(Features::OWNERSHIP) {
                    features |= Features::CLAIM_GEOMETRY.0;
                }
            }
        }
        if hello.role == Role::Controller {
            features |= Features::SIGNALS.0;
        }
        if hello.role == Role::Controller && hello.features.contains(Features::SIGNAL_FOREGROUND) {
            features |= Features::SIGNAL_FOREGROUND.0;
        }
        Features(features)
    }

    fn intent(&self) -> &Intent {
        &self.intent
    }

    fn admit(&self, hello: Hello) -> Result<u64, Event> {
        let mut st = self.state();
        let (id, fenced) = common::admit(&mut st.fence, hello.role, hello.epoch)?;
        if let Some(old) = fenced {
            // Sent even past the event limit: it says why the connection
            // closes.
            if let Some(conn) = st.conns.get_mut(&old)
                && !conn.closing
            {
                conn.events.push_back(common::fenced(hello.epoch));
                conn.closing = true;
            }
        }
        let mut events = VecDeque::from([Event::HelloAck {
            protocol: PROTOCOL,
            kind: ShimKind::Pty,
            build_id: BUILD_ID.into(),
            child_pid: self.info.pid,
            pgid: self.info.pgid,
            out_start: 0,
            out_end: st.out_end,
            session_id: Some(self.intent.session_id.clone()),
            run_id: Some(self.intent.run_id.clone()),
            features: hello.features,
        }]);
        if hello.features.contains(Features::OWNERSHIP) {
            events.push_back(Event::Ownership { owned: false });
        }
        events.extend(st.current_meta());
        st.conns.insert(
            id,
            Conn {
                role: hello.role,
                events,
                features: hello.features,
                socket: None,
                geometry: None,
                theme: None,
                frames: hello.frames,
                resync: true,
                seen_rev: None,
                closing: false,
                exit_sent: false,
                urgent: false,
                paused: false,
                viewer: None,
                turned_away: false,
            },
        );
        self.changed.notify_all();
        Ok(id)
    }

    fn handle(&self, id: u64, role: Role, request: Request) {
        if !self.live(id) {
            return;
        }
        match request {
            Request::Hello { .. } => unreachable!("common::serve handles a repeated Hello"),
            Request::Attach { .. } => {
                if let Some(conn) = self.state().conns.get_mut(&id) {
                    conn.resync = true;
                }
                self.changed.notify_all();
            }
            Request::Input(event) => self.input(id, event),
            Request::ResumeInput { viewer } => self.resume_input(id, viewer),
            Request::NumberedInput { seq, input } => self.numbered_input(id, seq, &input),
            Request::Resize {
                cols,
                rows,
                cell_width,
                cell_height,
            } => self.resize(
                id,
                Geometry {
                    cols,
                    rows,
                    cell_width,
                    cell_height,
                },
            ),
            Request::GetRows {
                from_abs_line,
                count,
            } => {
                let rows = get_rows(&self.term().core, from_abs_line, count);
                self.reply(id, rows);
            }
            Request::SendSignal { .. } => unreachable!("normalized by serve"),
            #[cfg(windows)]
            Request::Signal { sig } => self.windows_signal(id, role, sig, None),
            #[cfg(windows)]
            Request::SignalForeground { sig, pgid } => {
                self.windows_signal(id, role, sig, Some(pgid))
            }
            #[cfg(unix)]
            Request::Signal { sig } => {
                let st = self.state();
                let refusal = signal_group(
                    role == Role::Controller && st.fence.controller == Some(id),
                    st.child_exited,
                    self.info.pgid,
                    sig,
                    || {},
                );
                drop(st);
                if let Some(event) = refusal {
                    self.reply(id, event);
                }
            }
            #[cfg(unix)]
            Request::SignalForeground { sig, pgid } => {
                let st = self.state();
                let refusal = if role != Role::Controller || st.fence.controller != Some(id) {
                    Some(Refusal::NotController)
                } else if st.child_exited {
                    Some(Refusal::ChildExited)
                } else {
                    // SAFETY: no preconditions.
                    let fg = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
                    // Checked just before the signal, with the state held:
                    // a group that left the foreground isn't signalled.
                    if pgid > 1 && fg == pgid && pgid != self.info.pgid {
                        // SAFETY: no preconditions.
                        unsafe { libc::kill(-pgid, sig) };
                        None
                    } else {
                        Some(Refusal::Unavailable)
                    }
                };
                drop(st);
                if let Some(reason) = refusal {
                    let detail = format!("signal {sig} not sent to group {pgid}");
                    self.reply(id, refused(reason, None, detail));
                }
            }
            Request::Private(_) => {
                self.reply(id, refused(Refusal::Unsupported, None, "not an agent"))
            }
            Request::Write { req_id, .. } => {
                let detail = "a PTY takes Input, not Write";
                self.reply(id, refused(Refusal::Unsupported, Some(req_id), detail));
            }
            Request::Ack { .. } => {}
            Request::Frames { on } => {
                if let Some(conn) = self.state().conns.get_mut(&id) {
                    conn.paused = !on;
                }
                self.changed.notify_all();
            }
            Request::Find(query) => self.submit_find(id, query),
            Request::Run {
                id: request,
                command,
                wait_ms,
            } => self.run_command(id, request, command, Duration::from_millis(wait_ms.into())),
            Request::Clear => {
                let mut term = self.term();
                let mut out = Vec::new();
                term.core.clear(&mut out);
                self.publish(Some(&term), 0, out);
            }
        }
    }

    fn reply(&self, id: u64, event: Event) {
        queue(&mut self.state(), id, event);
        self.changed.notify_all();
    }

    fn send_events(self: Arc<Self>, id: u64, stream: IpcStream) {
        self.stream_events(id, stream);
    }

    fn reader_closed(&self, id: u64) {
        self.leave(id, false);
    }
}

/// What [`Shim::report_meta`] last reported, or saw reported.
#[derive(Default)]
struct Reported {
    out_end: u64,
    input_seq: u64,
    fg: Option<String>,
    /// The directory last reported, by the shell or by the shim.
    cwd: Option<String>,
    /// The child's directory as the kernel last gave it.
    sampled: Option<String>,
    /// Whether the shell has emitted OSC 7 CWD updates.
    osc7_active: bool,
    /// Whether the previous tick observed I/O, so one follow-up CWD check runs.
    just_active: bool,
}

/// The working directory of process `pid`, if it can be read and is an
/// absolute UTF-8 path.
fn proc_cwd(pid: i32) -> Option<String> {
    let path = chasm_run::sample::cwd(pid)?
        .into_os_string()
        .into_string()
        .ok()?;
    path.starts_with('/').then_some(path)
}

/// The name of process `pid`, if it can be read.
#[cfg(unix)]
fn proc_name(pid: i32) -> Option<String> {
    chasm_run::sample::proc_name(pid)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn idle_reader_waits_until_metadata_or_sync_is_due() {
        let now = Instant::now();
        let meta = now + META_INTERVAL;
        for (sync, expected) in [
            (None, 1000),
            (Some(meta + META_INTERVAL), 1000),
            (Some(now + Duration::from_micros(250_001)), 251),
        ] {
            let mut waits = Vec::new();
            wait_reader(
                &AtomicBool::new(false),
                false,
                meta,
                sync,
                || now,
                |ms| {
                    waits.push(ms);
                    Ok(ReaderEvent::Deadline)
                },
            )
            .unwrap();
            assert_eq!(waits, [expected]);
        }
    }

    #[test]
    fn polling_failures_yield_to_shutdown() {
        let now = Instant::now();
        let meta = now + META_INTERVAL;
        let stop = AtomicBool::new(false);
        let mut retried = false;
        let event = wait_reader(
            &stop,
            false,
            meta,
            None,
            || now,
            |_| {
                assert!(!retried);
                retried = true;
                stop.store(true, Ordering::Relaxed);
                Err(io::Error::from_raw_os_error(libc::ENOMEM))
            },
        )
        .unwrap();
        assert_eq!(event, ReaderEvent::Stop);
    }

    #[test]
    fn interrupted_reader_retries_against_the_original_deadline() {
        let now = Instant::now();
        let mut times = [now, now + Duration::from_millis(300), now + META_INTERVAL].into_iter();
        let mut waits = Vec::new();
        let event = wait_reader(
            &AtomicBool::new(false),
            false,
            now + META_INTERVAL,
            None,
            || times.next().unwrap(),
            |ms| {
                waits.push(ms);
                Err(io::ErrorKind::Interrupted.into())
            },
        )
        .unwrap();
        assert_eq!(waits, [1000, 700]);
        assert_eq!(event, ReaderEvent::Deadline);
    }

    fn test_pty() -> (File, File) {
        let (master, slave) = open_pty(Geometry {
            cols: 80,
            rows: 24,
            cell_width: 0,
            cell_height: 0,
        })
        .unwrap();
        (master.into(), slave.into())
    }

    #[test]
    fn drain_expiry_wakes_a_reader_with_the_slave_still_open() {
        let (pty, _slave) = test_pty();
        let (wake, peer) = IpcStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        let (done_tx, done) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        thread::scope(|scope| {
            let stop = &stop;
            let reader = scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let event = wait_reader(stop, false, deadline, None, Instant::now, |ms| {
                    ready_tx.send(()).unwrap();
                    poll_reader(&pty, &wake, ms)
                });
                done_tx.send(()).unwrap();
                event.unwrap()
            });
            ready.recv().unwrap();
            drain_reader(done, stop, peer, Duration::ZERO);
            assert_eq!(reader.join().unwrap(), ReaderEvent::Stop);
        });
    }

    #[test]
    fn shutdown_wins_over_pending_output_and_full_batches() {
        let (pty, mut slave) = test_pty();
        let (wake, peer) = IpcStream::pair().unwrap();
        let stop = AtomicBool::new(false);
        let wait = |more| {
            wait_reader(
                &stop,
                more,
                Instant::now() + META_INTERVAL,
                None,
                Instant::now,
                |ms| poll_reader(&pty, &wake, ms),
            )
            .unwrap()
        };
        slave.write_all(b"pending").unwrap();
        assert_eq!(wait(false), ReaderEvent::Output);
        drop(peer);
        assert_eq!(wait(false), ReaderEvent::Stop);
        assert_eq!(wait(true), ReaderEvent::Output);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(wait(true), ReaderEvent::Stop);
    }

    fn conn(frames: bool, seen_rev: Option<u64>) -> Conn {
        Conn {
            role: Role::Viewer {},
            events: VecDeque::new(),
            features: Features::default(),
            socket: None,
            geometry: None,
            theme: None,
            frames,
            resync: false,
            seen_rev,
            urgent: false,
            paused: false,
            closing: false,
            exit_sent: false,
            viewer: None,
            turned_away: false,
        }
    }

    fn search_shim(pty: &File) -> Arc<Shim> {
        let intent = serde_json::from_value(serde_json::json!({
            "session_id":"test", "run_id":"test", "channel":"test", "argv":[]
        }))
        .unwrap();
        let info = serde_json::from_value(serde_json::json!({
            "pid":1, "pgid":1, "boot_uuid":"test"
        }))
        .unwrap();
        let shim = Shim::new(
            Path::new(""),
            intent,
            info,
            pty.try_clone().unwrap().into(),
            Core::new(80, 24),
        );
        for id in [1, 2] {
            let mut viewer = conn(true, Some(0));
            viewer.features = Features::FIND;
            shim.state().conns.insert(id, viewer);
        }
        shim
    }

    fn typing(st: &mut State, id: u64) {
        let mut viewer = conn(true, Some(0));
        viewer.features = Features::NUMBERED_INPUT;
        st.conns.insert(id, viewer);
    }

    fn events(shim: &Shim, id: u64) -> Vec<Event> {
        let mut st = shim.state();
        st.conns.get_mut(&id).unwrap().events.drain(..).collect()
    }

    fn taken(seq: u64, resend: bool) -> Event {
        Event::InputTaken { seq, resend }
    }

    #[test]
    fn numbered_input_is_taken_once_and_in_order_over_two_connections() {
        let (pty, _slave) = test_pty();
        let shim = search_shim(&pty);
        for id in [1, 2] {
            typing(&mut shim.state(), id);
        }
        let paste = |id, seq, text: &str| {
            shim.numbered_input(id, seq, &InputEvent::Paste(text.into()));
        };
        paste(1, 1, "unannounced");
        let refusal = &events(&shim, 1)[..];
        assert!(matches!(refusal, [Event::Refused { .. }]), "{refusal:?}");

        shim.resume_input(1, 7);
        paste(1, 1, "a");
        paste(1, 2, "b");
        assert_eq!(
            events(&shim, 1),
            [Event::InputResumed { taken: None }, taken(2, false)]
        );
        // The viewer connects again and sends what it has no answer for,
        // while the first connection still brings some of it.
        shim.resume_input(2, 7);
        paste(2, 2, "b");
        paste(2, 3, "c");
        paste(1, 3, "c");
        paste(1, 5, "e");
        paste(1, 4, "d");
        paste(2, 4, "d");
        paste(2, 5, "e");
        assert_eq!(
            events(&shim, 2),
            [Event::InputResumed { taken: Some(2) }, taken(5, false)]
        );
        // Too much text is refused and uses up its number.
        paste(2, 6, &"x".repeat(MAX_INPUT_TEXT + 1));
        paste(2, 7, "g");
        let answers = events(&shim, 2);
        assert!(matches!(answers[0], Event::Refused { .. }), "{answers:?}");
        assert_eq!(answers[1..], [taken(7, false)]);
        for want in ["a", "b", "c", "d", "e", "g"] {
            assert_eq!(&*shim.writes.next().unwrap(), want.as_bytes());
        }
    }

    #[test]
    fn numbered_input_without_room_comes_again() {
        let (pty, _slave) = test_pty();
        let shim = search_shim(&pty);
        typing(&mut shim.state(), 1);
        shim.resume_input(1, 7);
        let fill = "x".repeat(MAX_INPUT_TEXT - 1);
        let mut seq = 0;
        while !shim.state().conns[&1].turned_away {
            seq += 1;
            shim.numbered_input(1, seq, &InputEvent::Paste(fill.clone()));
        }
        // Smaller input after it would fit, and isn't taken either.
        shim.numbered_input(1, seq + 1, &InputEvent::Paste("later".into()));
        let last = seq - 1;
        assert_eq!(events(&shim, 1).pop(), Some(taken(last, false)));
        for _ in 0..last {
            let bytes = shim.writes.next().unwrap();
            if shim.writes.done(bytes.len()) {
                shim.ask_again();
            }
        }
        assert_eq!(events(&shim, 1), [taken(last, true)]);
        shim.numbered_input(1, seq, &InputEvent::Paste("now".into()));
        assert_eq!(&*shim.writes.next().unwrap(), b"now");
    }

    #[test]
    fn viewers_remembered_are_bounded_but_for_those_connected() {
        let mut st = State::default();
        typing(&mut st, 1);
        st.conns.get_mut(&1).unwrap().viewer = Some(1);
        st.resume_viewer(1);
        st.set_taken(1, 9);
        for gone in 2..=2 * MAX_VIEWERS as u128 {
            st.resume_viewer(gone);
        }
        assert_eq!(st.viewers.len(), MAX_VIEWERS);
        assert_eq!(st.taken(1), Some(9));
        assert_eq!(st.resume_viewer(2), None);
        assert_eq!(st.resume_viewer(2), Some(0));
    }

    #[test]
    fn find_retries_resize_behind_other_viewers_and_empty_cancels() {
        let (pty, _slave) = test_pty();
        let shim = search_shim(&pty);
        let query = FindQuery {
            id: 8,
            query: "m".into(),
            ..FindQuery::default()
        };
        shim.submit_find(1, query.clone());
        shim.submit_find(2, query.clone());
        for cols in 81..85 {
            let mut reads = 0;
            assert!(shim.search_next(|batch| {
                reads += 1;
                if reads == 2 {
                    shim.term().core.resize(cols, 24, &mut Vec::new());
                }
                shim.read_search(batch)
            }));
            assert_eq!(shim.state().searches.len(), 2);
            assert_eq!(shim.state().searches[0].viewer, 1 + u64::from(cols % 2));
            shim.state().searches[1].ready = Instant::now();
        }
        assert!(shim.search_next(|batch| shim.read_search(batch)));
        let st = shim.state();
        let Event::Found(answer) = &st.conns[&1].events[0] else {
            panic!()
        };
        assert_eq!(answer.history_gen, 5);
        assert!(answer.error.is_none());
        drop(st);
        assert!(shim.search_next(|batch| {
            let ok = shim.read_search(batch);
            shim.submit_find(2, FindQuery::default());
            ok
        }));
        let st = shim.state();
        assert!(st.searches.is_empty());
        let Event::Found(answer) = &st.conns[&2].events[0] else {
            panic!()
        };
        assert_eq!(answer.id, 0);
    }

    #[test]
    fn find_allows_pty_progress_and_only_the_latest_query_finishes() {
        let (mut pty, mut slave) = test_pty();
        let shim = search_shim(&pty);
        let ask = |id| {
            shim.handle(
                1,
                Role::Viewer {},
                Request::Find(FindQuery {
                    id,
                    query: format!("needle{id}"),
                    ..FindQuery::default()
                }),
            )
        };
        ask(1);
        let (copied_tx, copied) = mpsc::channel();
        let (resume_tx, resume) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        thread::scope(|scope| {
            let shim = &shim;
            scope.spawn(move || {
                assert!(shim.search_next(|batch| {
                    let ok = shim.read_search(batch);
                    copied_tx.send(()).unwrap();
                    resume.recv_timeout(timeout).unwrap();
                    ok
                }));
            });
            copied.recv_timeout(timeout).unwrap();
            let (wake, _peer) = IpcStream::pair().unwrap();
            slave.write_all(b"needle101").unwrap();
            assert_eq!(poll_reader(&pty, &wake, 5000).unwrap(), ReaderEvent::Output);
            shim.read_batch(&mut pty, &mut [0; 1024]);
            assert_eq!(shim.state().out_end, 9);
            assert!(shim.state().rev > 0);
            for id in 2..=101 {
                ask(id);
            }
            assert_eq!(shim.state().searches.len(), 1);
            resume_tx.send(()).unwrap();
        });
        assert!(shim.state().conns[&1].events.is_empty());
        assert!(shim.search_next(|batch| shim.read_search(batch)));
        let st = shim.state();
        let Event::Found(answer) = &st.conns[&1].events[0] else {
            panic!()
        };
        assert_eq!((answer.id, answer.matches.len()), (101, 1));
        assert!(st.searches.is_empty());
        drop(st);
        ask(102);
        shim.leave(1, true);
        assert!(shim.state().searches.is_empty());
    }

    #[test]
    fn the_first_output_after_input_is_urgent_for_frame_viewers_alone() {
        let mut st = State::default();
        st.conns.insert(1, conn(true, Some(0)));
        st.conns.insert(2, conn(true, None));
        st.conns.insert(3, conn(false, None));

        // Output with no input waiting: only the up-to-date writer wakes.
        assert!(st.advance(1));
        assert!(st.conns.values().all(|c| !c.urgent));
        assert!(!st.advance(2), "a writer behind needed waking");

        // Input, then output: frame viewers send at once, and wake.
        st.input_unanswered = true;
        assert!(st.advance(3));
        assert!(st.conns[&1].urgent && st.conns[&2].urgent);
        assert!(!st.conns[&3].urgent);
        assert!(!st.input_unanswered);

        // The same revision again is no news.
        st.conns.get_mut(&1).unwrap().urgent = false;
        st.input_unanswered = true;
        assert!(!st.advance(3));
        assert!(!st.conns[&1].urgent);
    }
}
