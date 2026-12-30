//! A direct view of one terminal run: the client side of its PTY shim's
//! socket, independent of the chasmd connection, so a terminal stays usable
//! while chasmd is down or restarting.
//!
//! [`Viewer::open`] resolves the run's socket with
//! [`ChannelPaths::shim_socket_path`] inside the private per-user runtime
//! directory, the trust boundary, and checks every connection before
//! enabling input: the shim refuses a `Hello` for another channel, session
//! or run, and the viewer refuses an ack that isn't from a PTY shim of the
//! session and run asked for, or that names another child than the first
//! connection did.
//!
//! A background thread reads the socket and applies every frame to the
//! [`Screen`] in order. A delta that doesn't follow asks the shim for a
//! full frame, and the screen keeps its last good state until it arrives.
//! The consumer is woken once per batch of changes: the `wake` callback
//! runs when the first change lands after [`Viewer::take_updates`], which
//! the consumer calls to see what changed and to arm the next wake.
//!
//! The view's size, theme and focus are its state rather than input: the
//! viewer remembers them and sends them again on every new connection, so
//! a focused view takes ownership of the terminal again after a drop.
//!
//! What is typed and pasted is numbered and kept, bounded by
//! [`MAX_INPUT_EVENTS`] and [`MAX_INPUT_BYTES`], until the shim says it has
//! it. After a drop the viewer sends what the shim doesn't have again, then
//! what was typed meanwhile, so the program gets all of it once and in
//! order; [`Viewer::reattach`] hands it on to the new viewer. A shim without
//! `Features::NUMBERED_INPUT` can't tell what it has: what it wasn't sent
//! when the connection drops is discarded, and nothing is taken until the
//! next connection. Effects (bell, clipboard, notifications) arrive only
//! while attached and are never replayed.
//!
//! ```no_run
//! # use chasm_client::terminal::*;
//! # fn demo(paths: chasm_core::channel::ChannelPaths, id: chasm_model::TerminalId) {
//! let (tx, rx) = std::sync::mpsc::sync_channel(1);
//! let viewer = Viewer::open(paths, id, chasm_model::RunSeq(1), move || {
//!     let _ = tx.try_send(());
//! });
//! while rx.recv().is_ok() {
//!     let updates = viewer.take_updates();
//!     if updates.screen_changed {
//!         viewer.with_screen(|screen| { /* paint */ });
//!     }
//!     if matches!(updates.status, Status::Exited { .. } | Status::Failed(_)) {
//!         break;
//!     }
//! }
//! # }
//! ```

mod input;
mod read;
mod state;
pub use input::{fit, input_bytes};
pub use read::{ReadError, Snapshot, read, read_with, rows_to_text};

use chasm_core::ipc::IpcStream;
use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use chasm_core::channel::ChannelPaths;
use chasm_model::{RunSeq, TerminalId};
use chasm_run::session_dir::{self, ExitInfo};
use chasm_shim_protocol::{
    Effect, Event, Features, Frame, Hyperlink, InputEvent, Refusal, Request, Rgb, Row, RowShift,
    Screen, read_msg, write_gated,
};
pub use chasm_shim_protocol::{FindMatch, FindQuery, Found, MAX_FIND_QUERY};

use self::state::{Handshake, State};

/// Input events the shim hasn't acknowledged, or, if it can't, that wait to
/// be written.
pub const MAX_INPUT_EVENTS: usize = 1024;
/// Bytes of text in them.
pub const MAX_INPUT_BYTES: usize = 1 << 20;
/// Effects, and refusals, waiting for the consumer; older ones are
/// dropped beyond it.
pub const MAX_EFFECTS: usize = 64;
/// How long a shim may take to answer `Hello`, and to take one write.
pub const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the run's socket may stay unreachable, from the start or from
/// the end of the last verified connection, before the viewer gives up.
pub const OUTAGE_LIMIT: Duration = Duration::from_secs(5);
/// How long a connection must keep serving frames before it counts as a
/// recovery: one that drops sooner keeps the backoff and the outage clock.
pub const HEALTHY: Duration = crate::core::RESYNC_HEALTHY;
const BACKOFF_MIN: Duration = Duration::from_millis(50);
const BACKOFF_MAX: Duration = Duration::from_secs(1);

/// The run a viewer attaches to, in the shim's terms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub channel: String,
    /// The terminal ID.
    pub session_id: String,
    /// The run of the terminal.
    pub run_id: String,
}

impl Target {
    pub fn new(paths: &ChannelPaths, terminal: TerminalId, run: RunSeq) -> Self {
        Self::for_channel(paths.channel.as_str(), terminal, run)
    }

    /// Targets a terminal run directly by channel name without local paths.
    pub fn for_channel(channel: impl Into<String>, terminal: TerminalId, run: RunSeq) -> Self {
        Self {
            channel: channel.into(),
            session_id: terminal.to_string(),
            run_id: run.to_string(),
        }
    }
}

/// Opens a connection to a target's shim.
pub trait ShimConnector: Send + 'static {
    fn connect(&mut self, target: &Target) -> io::Result<IpcStream>;

    /// Whether a connection error should be retried until [`OUTAGE_LIMIT`].
    /// Fatal identity or configuration errors return `false` to fail closed.
    fn should_retry(&self, _err: &io::Error) -> bool {
        true
    }

    /// How the target's child exited, `(status, signal)`, if its shim
    /// recorded that: the shim may be gone before a viewer hears it.
    fn exited(&self, _target: &Target) -> Option<(Option<i32>, Option<i32>)> {
        None
    }

    /// The screen the target's child left, if its shim saved it, as a
    /// full frame without scrollback.
    fn last_frame(&self, _target: &Target) -> Option<Frame> {
        None
    }
}

impl<F: FnMut(&Target) -> io::Result<IpcStream> + Send + 'static> ShimConnector for F {
    fn connect(&mut self, target: &Target) -> io::Result<IpcStream> {
        self(target)
    }
}

/// Connects to the run's socket in a channel's runtime directory, after
/// checking the directory is private to the user.
pub struct ShimSocket(pub ChannelPaths);

impl ShimConnector for ShimSocket {
    fn connect(&mut self, target: &Target) -> io::Result<IpcStream> {
        let paths = self.0.connection_paths()?;
        paths.ensure_shim_socket_dir()?;
        let path = paths
            .shim_socket_path(&target.session_id, &target.run_id)
            .map_err(io::Error::other)?;
        IpcStream::connect(path)
    }

    fn exited(&self, target: &Target) -> Option<(Option<i32>, Option<i32>)> {
        let dir = chasm_run::run_dir(&self.0, &target.session_id, &target.run_id);
        let exit: ExitInfo = session_dir::read_json(&dir, session_dir::EXIT).ok()??;
        Some((exit.status, exit.signal))
    }

    fn last_frame(&self, target: &Target) -> Option<Frame> {
        let dir = chasm_run::run_dir(&self.0, &target.session_id, &target.run_id);
        let file = std::fs::File::open(dir.join(session_dir::LAST_FRAME)).ok()?;
        let frame: Frame = read_msg(&mut BufReader::new(file)).ok()??;
        frame.full.then_some(frame)
    }
}

/// Where a viewer stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Status {
    /// No verified connection: attaching, or reattaching after a drop.
    #[default]
    Connecting,
    /// A verified connection; input goes to it.
    Ready(Attached),
    /// The child exited. Final.
    Exited {
        status: Option<i32>,
        signal: Option<i32>,
    },
    /// The viewer gave up. Final.
    Failed(Failure),
}

/// A verified connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attached {
    /// Numbers the viewer's connections from 1.
    pub conn: u64,
    pub child_pid: i32,
    pub build_id: String,
    /// What the connection negotiated. Input needing more is refused.
    pub features: Features,
    /// Whether this viewer owns the terminal's size, theme and clipboard
    /// writes; `None` when the shim doesn't assign ownership. A size
    /// claimed unfocused (`Features::CLAIM_GEOMETRY`) isn't ownership.
    pub owned: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The shim refused the `Hello`: another channel, session or run.
    Refused(Refused),
    /// The shim isn't the target: another kind, session, run or child.
    Mismatch(String),
    /// The socket stayed unreachable for [`OUTAGE_LIMIT`].
    Unreachable(String),
}

impl Failure {
    /// Whether the run asked for isn't there, so that attaching again can't
    /// help.
    pub fn is_final(&self) -> bool {
        match self {
            Failure::Refused(_) | Failure::Mismatch(_) => true,
            Failure::Unreachable(_) => false,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Refused(refused) => write!(f, "shim refused: {refused}"),
            Failure::Mismatch(detail) => write!(f, "not the terminal asked for: {detail}"),
            Failure::Unreachable(detail) => write!(f, "shim unreachable: {detail}"),
        }
    }
}

/// A refusal from the shim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub reason: Refusal,
    pub detail: String,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.reason)?;
        if !self.detail.is_empty() {
            write!(f, " ({})", self.detail)?;
        }
        Ok(())
    }
}

/// Why a request wasn't queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// No verified connection, or (for history) no screen yet.
    NotReady,
    Exited,
    /// The connection didn't negotiate the features the input needs.
    NotNegotiated(Features),
    /// The input has more text than the shim takes in one event,
    /// [`chasm_shim_protocol::MAX_INPUT_TEXT`].
    TooLarge,
    /// The input queue was full, and nothing more is taken until the shim
    /// has all of it.
    Full,
    /// A history request is already waiting for its reply.
    Busy,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::NotReady => f.write_str("not attached"),
            SendError::Exited => f.write_str("the terminal exited"),
            SendError::NotNegotiated(features) => {
                write!(f, "needs unnegotiated features {:#x}", features.0)
            }
            SendError::TooLarge => f.write_str("input too large"),
            SendError::Full => f.write_str("input queue full"),
            SendError::Busy => f.write_str("a history request is pending"),
        }
    }
}

impl std::error::Error for SendError {}

/// Scrollback rows, answering [`Viewer::get_rows`]. Delivered only if the
/// screen's history generation hasn't changed since the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPage {
    /// The first row's line: may differ from the line asked for when the
    /// range reached past either end.
    pub from_abs_line: u64,
    pub evicted_before: u64,
    pub rows: Vec<Row>,
    pub history_gen: Option<u64>,
    /// The page's own hyperlink table.
    pub links: Vec<Hyperlink>,
}

/// Viewport rows that changed since the consumer last took updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Damage {
    #[default]
    None,
    Rows(BTreeSet<u16>),
    /// Every row, and perhaps the screen's size: a full frame came.
    All,
}

impl Damage {
    pub fn add(&mut self, rows: impl IntoIterator<Item = u16>) {
        match self {
            Damage::All => {}
            Damage::Rows(set) => set.extend(rows),
            Damage::None => {
                let set: BTreeSet<u16> = rows.into_iter().collect();
                if !set.is_empty() {
                    *self = Damage::Rows(set);
                }
            }
        }
    }

    pub fn merge(&mut self, other: Damage) {
        match other {
            Damage::None => {}
            Damage::All => *self = Damage::All,
            Damage::Rows(rows) => self.add(rows),
        }
    }

    /// Remaps tracked row indices across `shift`, dropping indices shifted
    /// out of `shift.top..shift.bottom` and moving surviving ones by
    /// `-shift.delta`.
    pub(crate) fn shift(&mut self, shift: RowShift) {
        let Damage::Rows(set) = self else {
            return;
        };
        if set.is_empty() {
            return;
        }
        let d = shift.delta.unsigned_abs();
        *set = set
            .iter()
            .filter_map(|&r| {
                if r < shift.top || r >= shift.bottom {
                    Some(r)
                } else if shift.delta > 0 {
                    (r >= shift.top + d).then(|| r - d)
                } else {
                    (r < shift.bottom - d).then(|| r + d)
                }
            })
            .collect();
    }
}

/// What came of a command the shim was asked to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ran {
    /// It was typed at the shell's prompt.
    Typed,
    /// It wasn't, and won't be.
    NotTyped,
    /// The connection went before the shim said.
    Unknown,
}

/// What happened since the consumer last took updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Updates {
    pub status: Status,
    /// The screen changed: read it with [`Viewer::with_screen`].
    pub screen_changed: bool,
    /// The rows replaced after [`Self::shifts`] are applied, when
    /// `screen_changed`; the cursor, modes, colours or title may change
    /// without any.
    pub damage: Damage,
    /// With [`Damage::Rows`], the shifts that moved rows since the copy the
    /// damage is relative to, in order: apply these before copying
    /// [`Self::damage`]. Empty with [`Damage::All`].
    pub shifts: Vec<RowShift>,
    pub effects: Vec<Effect>,
    pub pages: Vec<HistoryPage>,
    /// What came of [`Viewer::run`], once.
    pub ran: Option<Ran>,
    /// The answer to the latest [`Viewer::find`] that came, if one did.
    pub found: Option<Found>,
    /// Requests the shim refused on a live connection. A PTY request has
    /// no ID, so a refusal can't be tied to one input.
    pub refusals: Vec<Refused>,
}

/// A live view of one terminal run. Dropping it closes the connection;
/// the shim and its child keep running.
///
/// Dropping it also drops the `wake` callback, on the dropping thread and
/// after any call in progress returns: once the drop is done, no other
/// thread runs or holds it. So `wake` must neither drop the viewer nor wait
/// for the thread that does.
pub struct Viewer {
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    /// Signalled on every change, for [`Viewer::wait`].
    consumer: Condvar,
    /// Signalled when there may be something to write, or to stop.
    writer: Condvar,
    /// Taken when the viewer closes, so that what the callback owns is
    /// never dropped on the viewer's own thread. Held while it runs.
    wake: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// The current socket, shut down to stop the reader when the viewer
    /// closes.
    socket: Mutex<Option<IpcStream>>,
}

impl Viewer {
    /// Attaches to run `run` of `terminal` in `paths`' channel.
    pub fn open(
        paths: ChannelPaths,
        terminal: TerminalId,
        run: RunSeq,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let target = Target::new(&paths, terminal, run);
        Self::attach(target, ShimSocket(paths), wake)
    }

    /// Attaches again to run `run` of `terminal`, for trying again after
    /// this viewer failed. The new viewer keeps this one's size, theme and
    /// focus, and accepts only the child this one verified.
    pub fn reopen(
        &self,
        paths: ChannelPaths,
        terminal: TerminalId,
        run: RunSeq,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let target = Target::new(&paths, terminal, run);
        self.reattach(target, ShimSocket(paths), wake)
    }

    /// Attaches again to `target` through `connector`, preserving the
    /// verified child identity, size, theme, focus, and parked state from
    /// this viewer. The new viewer takes over the input the shim may not
    /// have; this one is done.
    pub fn reattach(
        &self,
        target: Target,
        connector: impl ShimConnector,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let state = self.shared.lock().successor();
        Self::start(state, target, connector, HEALTHY, OUTAGE_LIMIT, wake)
    }

    /// Attaches to `target` through `connector`. Returns at once; the
    /// status says how attaching goes.
    pub fn attach(
        target: Target,
        connector: impl ShimConnector,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::start(State::new(), target, connector, HEALTHY, OUTAGE_LIMIT, wake)
    }

    /// Like [`Self::attach`], resetting the backoff and the outage clock
    /// only after a connection served frames for `healthy`, and giving up
    /// after an outage of `outage`.
    pub fn attach_with_timing(
        target: Target,
        connector: impl ShimConnector,
        healthy: Duration,
        outage: Duration,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::start(State::new(), target, connector, healthy, outage, wake)
    }

    fn start(
        state: State,
        target: Target,
        connector: impl ShimConnector,
        healthy: Duration,
        outage: Duration,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            consumer: Condvar::new(),
            writer: Condvar::new(),
            wake: Mutex::new(Some(Box::new(wake))),
            socket: Mutex::new(None),
        });
        let run = shared.clone();
        thread::Builder::new()
            .name("chasm-terminal-viewer".into())
            .spawn(move || run.supervise(&target, connector, healthy, outage))
            .expect("spawn the terminal viewer thread");
        Self { shared }
    }

    /// Closes the active stream and stops supervision while preserving the
    /// viewer's verified child identity, screen, size, theme, and focus for a
    /// later [`Self::reattach`].
    pub fn disconnect(&self) {
        self.shared.lock().closed = true;
        self.shared.writer.notify_all();
        self.shared.consumer.notify_all();
        let socket = self.shared.socket.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(socket) = socket.as_ref() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    pub fn status(&self) -> Status {
        self.shared.lock().status.clone()
    }

    /// Runs `f` on the screen, `None` before the first full frame. Holds
    /// the viewer's lock, so frames wait meanwhile.
    pub fn with_screen<R>(&self, f: impl FnOnce(Option<&Screen>) -> R) -> R {
        f(self.shared.lock().screen.as_ref())
    }

    /// A copy of the screen.
    pub fn screen(&self) -> Option<Screen> {
        self.with_screen(|s| s.cloned())
    }

    /// Takes what changed, and arms the next wake.
    pub fn take_updates(&self) -> Updates {
        self.shared.lock().take_updates()
    }

    /// Takes what changed, like [`take_updates`](Self::take_updates), and
    /// brings `screen` up to date with the viewer's screen, copying only
    /// the rows that changed. A `screen` this call didn't bring up to date
    /// last is replaced whole, and the damage returned is then
    /// [`Damage::All`].
    pub fn take_updates_into(&self, screen: &mut Option<Screen>) -> Updates {
        self.shared.lock().take_updates_into(screen)
    }

    /// Waits up to `timeout` for a change not yet taken. Returns whether
    /// there is one.
    pub fn wait(&self, timeout: Duration) -> bool {
        let st = self.shared.lock();
        let (st, _) = self
            .shared
            .consumer
            .wait_timeout_while(st, timeout, |s| !s.dirty)
            .unwrap_or_else(|e| e.into_inner());
        st.dirty
    }

    /// Queues input for the program. Without a connection it waits for the
    /// next while [`Self::takes_input`] says so; mouse events don't wait
    /// and are dropped.
    pub fn input(&self, event: InputEvent) -> Result<(), SendError> {
        self.shared.request(|s| s.input(event))
    }

    /// Whether what is typed reaches the program, now or after connecting
    /// again. False once the run ended or can't be reached for good, and
    /// between connections to a shim that can't tell what input it has.
    pub fn takes_input(&self) -> bool {
        self.shared.lock().takes_input()
    }

    /// Whether some input isn't known to have reached the shim.
    pub fn input_waiting(&self) -> bool {
        self.shared.lock().input_waiting()
    }

    /// Sets the terminal size, now and on every later connection. Queued
    /// even while not attached, though the error says it wasn't sent yet.
    /// It applies while this viewer owns the terminal, or, unfocused, when
    /// the shim acknowledged `Features::CLAIM_GEOMETRY` and this is the
    /// only display attached and nobody owns it.
    pub fn resize(
        &self,
        cols: u16,
        rows: u16,
        cell_width: u16,
        cell_height: u16,
    ) -> Result<(), SendError> {
        self.shared.request(|s| {
            s.resize(Request::Resize {
                cols,
                rows,
                cell_width,
                cell_height,
            })
        })
    }

    /// Sets the colours the shim answers colour queries with, now and on
    /// every later connection. Like a size, it applies while this viewer
    /// owns the terminal, or nobody does.
    pub fn set_theme(
        &self,
        fg: Rgb,
        bg: Rgb,
        cursor: Rgb,
        ansi: Option<[Rgb; 16]>,
    ) -> Result<(), SendError> {
        let theme = InputEvent::Theme {
            fg,
            bg,
            cursor,
            ansi,
        };
        self.shared.request(|s| s.set_theme(theme))
    }

    /// Says whether the view has focus. Gaining it takes ownership of the
    /// terminal's size and theme, again on every later connection while
    /// it lasts; the program sees focus reports if it asked for them.
    /// Reported in order with input, even when the input queue is full.
    pub fn set_focus(&self, focused: bool) -> Result<(), SendError> {
        self.shared.request(|s| s.set_focus(focused))
    }

    /// Stops frames (`false`) or starts them again (`true`), for a view
    /// not on screen: the screen stays as it is until the program exits,
    /// whose last frame still comes, and events still arrive. Remembered
    /// for later connections; refused if the shim predates it, which
    /// keeps sending frames.
    pub fn set_frames(&self, on: bool) -> Result<(), SendError> {
        self.shared.request(|s| s.set_frames(on))
    }

    /// Asks for `count` scrollback rows from line `from_abs_line`. The
    /// reply arrives in [`Updates::pages`], unless the history changed
    /// meanwhile.
    pub fn get_rows(&self, from_abs_line: u64, count: u32) -> Result<(), SendError> {
        self.shared.request(|s| s.get_rows(from_abs_line, count))
    }

    /// Asks the shim for `query`'s matches in its scrollback and screen,
    /// replacing a query not yet sent. The answer arrives in
    /// [`Updates::found`]; one that the connection's end loses isn't
    /// asked for again.
    pub fn find(&self, query: FindQuery) -> Result<(), SendError> {
        self.shared.request(|s| s.find(query))
    }

    /// Asks the shim to drop the scrollback and the rows above the cursor,
    /// leaving the cursor's row at the top; the alternate screen stays.
    /// Refused if the shim predates it.
    pub fn clear(&self) -> Result<(), SendError> {
        self.shared.request(State::clear)
    }

    /// Types `command` and Enter at the shell's prompt, once at most, and
    /// only while the shell surely waits there with nothing typed: now, or
    /// within `wait`. [`Updates::ran`] says whether it did. One at a time.
    pub fn run(&self, command: String, wait: Duration) -> Result<(), SendError> {
        self.shared.request(|s| s.run(command, wait))
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.disconnect();
        let wake = self.shared.wake().take();
        drop(wake);
    }
}

/// How a connection ended.
enum Served {
    /// Nothing more to do: the child exited, the viewer failed or closed.
    Done,
    /// The connection dropped or never got going; try again. `synced`: how
    /// long it served frames, if it got as far as one.
    Dropped {
        synced: Option<Duration>,
        error: String,
    },
}

/// The current socket, registered for [`Viewer`]'s drop to shut down, and
/// shut down and unregistered when the connection ends.
struct Registered<'a> {
    shared: &'a Shared,
    stream: IpcStream,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        self.shared
            .socket
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A consumer's closure panicking in `with_screen` leaves the state
        // as it was.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) -> MutexGuard<'_, Option<Box<dyn Fn() + Send + Sync>>> {
        self.wake.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the state; `f` returns whether to wake the consumer, which
    /// a closed viewer never is.
    fn update(&self, f: impl FnOnce(&mut State) -> bool) {
        let wake = {
            let mut st = self.lock();
            f(&mut st) && !st.closed
        };
        self.writer.notify_all();
        self.consumer.notify_all();
        if wake && let Some(wake) = self.wake().as_ref() {
            wake();
        }
    }

    fn request(
        &self,
        f: impl FnOnce(&mut State) -> Result<(), SendError>,
    ) -> Result<(), SendError> {
        let result = f(&mut self.lock());
        self.writer.notify_all();
        result
    }

    /// Connects, serves and reconnects until the run exits, the viewer
    /// fails or it closes.
    fn supervise(
        &self,
        target: &Target,
        mut connector: impl ShimConnector,
        healthy: Duration,
        outage: Duration,
    ) {
        let mut backoff = BACKOFF_MIN;
        let mut deadline = Instant::now() + outage;
        loop {
            if self.lock().finished() {
                return;
            }
            let error = match connector.connect(target) {
                Ok(stream) => match self.serve(target, stream) {
                    Served::Done => return,
                    Served::Dropped { synced, error } => {
                        if synced.is_some_and(|uptime| uptime >= healthy) {
                            deadline = Instant::now() + outage;
                            backoff = BACKOFF_MIN;
                        }
                        error
                    }
                },
                Err(e) => {
                    // A shim that recorded its child's exit and takes no
                    // viewer is gone, or about to be: nothing more comes
                    // from it but the screen it saved. One still draining
                    // is served its last frame.
                    if let Some((status, signal)) = connector.exited(target) {
                        let last = connector.last_frame(target);
                        self.update(|s| {
                            if let Some(frame) = last {
                                s.last_frame(frame);
                            }
                            s.exited(status, signal)
                        });
                        return;
                    }
                    if !connector.should_retry(&e) {
                        let detail = e.to_string();
                        let failure = if e.kind() == io::ErrorKind::PermissionDenied {
                            Failure::Mismatch(detail)
                        } else {
                            Failure::Unreachable(detail)
                        };
                        self.update(|s| s.fail(failure));
                        return;
                    }
                    e.to_string()
                }
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.update(|s| s.fail(Failure::Unreachable(error)));
                return;
            }
            let st = self.lock();
            drop(
                self.writer
                    .wait_timeout_while(st, backoff.min(left), |s| !s.closed)
                    .unwrap_or_else(|e| e.into_inner()),
            );
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }

    /// Runs one connection: the handshake, then reading until it ends.
    fn serve(&self, target: &Target, stream: IpcStream) -> Served {
        let dropped = |synced: Option<Duration>, error: String| Served::Dropped { synced, error };
        let setup = (|| {
            stream.set_read_timeout(Some(IO_TIMEOUT))?;
            stream.set_write_timeout(Some(IO_TIMEOUT))?;
            let halves = (BufReader::new(stream.try_clone()?), stream.try_clone()?);
            *self.socket.lock().unwrap_or_else(|e| e.into_inner()) = Some(stream.try_clone()?);
            Ok::<_, io::Error>(halves)
        })();
        let stream = Registered {
            shared: self,
            stream,
        };
        let (mut reader, mut writer) = match setup {
            Ok(halves) => halves,
            Err(e) => return dropped(None, e.to_string()),
        };
        // Closed before the socket was registered for shutdown.
        if self.lock().closed {
            return Served::Done;
        }
        if let Err(e) = write_gated(&mut writer, Features::EMPTY, &state::hello(target)) {
            return dropped(None, format!("sending Hello: {e}"));
        }
        let first = match read_msg::<Event>(&mut reader) {
            Ok(Some(event)) => event,
            Ok(None) => return dropped(None, "closed before HelloAck".into()),
            Err(e) => return dropped(None, format!("reading HelloAck: {e}")),
        };
        let (child_pid, build_id, features) = match state::check_ack(target, first) {
            Handshake::Verified {
                child_pid,
                build_id,
                features,
            } => (child_pid, build_id, features),
            Handshake::Failed(failure) => {
                self.update(|s| s.fail(failure));
                return Served::Done;
            }
        };
        if let Err(e) = stream.stream.set_read_timeout(None) {
            return dropped(None, e.to_string());
        }
        let mut conn = 0;
        self.update(|s| {
            if s.closed {
                return false;
            }
            match s.connected(child_pid, build_id, features) {
                Ok((c, wake)) => {
                    conn = c;
                    wake
                }
                Err(failure) => s.fail(failure),
            }
        });
        if conn == 0 {
            return Served::Done;
        }

        thread::scope(|scope| {
            scope.spawn(|| self.write(conn, writer, features));
            let mut synced: Option<Instant> = None;
            let outcome = loop {
                match read_msg::<Event>(&mut reader) {
                    Ok(Some(event)) => {
                        let exited = matches!(event, Event::Exited { .. });
                        if matches!(event, Event::Frame(_)) {
                            synced.get_or_insert_with(Instant::now);
                        }
                        self.update(|s| s.apply(conn, event));
                        if exited {
                            break Served::Done;
                        }
                    }
                    Ok(None) => {
                        break dropped(
                            synced.map(|at| at.elapsed()),
                            "the shim closed the connection".into(),
                        );
                    }
                    Err(e) if !e.is_fatal() => {}
                    Err(e) => break dropped(synced.map(|at| at.elapsed()), e.to_string()),
                }
            };
            self.update(|s| s.disconnected(conn));
            // Stops the writer if it is blocked writing.
            let _ = stream.stream.shutdown(Shutdown::Both);
            if self.lock().closed {
                Served::Done
            } else {
                outcome
            }
        })
    }

    /// Writes connection `conn`'s requests until it ends.
    fn write(&self, conn: u64, mut stream: IpcStream, features: Features) {
        loop {
            let request = {
                let mut st = self.lock();
                loop {
                    if st.conn != conn || st.closed {
                        return;
                    }
                    if let Some(request) = st.next_request(conn) {
                        break request;
                    }
                    st = self.writer.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };
            if let Err(e) = write_gated(&mut stream, features, &request)
                && e.is_fatal()
            {
                // Wakes the reader, which ends the connection.
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
        }
    }
}
