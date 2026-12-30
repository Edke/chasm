//! [`Client`]: drives a [`ClientCore`] over a Unix socket.
//!
//! One connection thread connects, reads and decodes frames, and reconnects
//! with backoff; a writer thread per connection writes what the core asks
//! to send, and a timer thread sends the resubscribes the core delays.
//! Every event, whether caused by the socket or by a consumer call, joins
//! one queue in the order the core produced it, and the consumer takes them
//! from [`Events`]. The connection thread stops reading the socket while
//! [`EVENT_CAPACITY`] events wait; consumer calls never wait.
//!
//! What waits for the writer is bounded by [`WRITE_FRAMES`] and
//! [`WRITE_BYTES`], checked before each batch the core asks to send, so
//! one batch, such as the resends and subscribes a connection starts with,
//! always goes. A write that makes no progress for [`WRITE_TIMEOUT`] also
//! counts: past either, the connection closes, and the next one resends
//! the pending actions and subscribes again.

use chasm_core::ipc::IpcStream;
use std::collections::VecDeque;
use std::io::{self, BufReader};
use std::net::Shutdown;
use std::process::Child;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use chasm_core::channel::ChannelPaths;
use chasm_core::daemon;
use chasm_model::ActionId;
use chasm_protocol::{
    Action, ClientMsg, DaemonPhase, FetchId, FetchReq, PageCursor, Refusal, ServerMsg, SubId,
    Topic, wire,
};

use crate::core::{
    ClientCore, Config, ConnState, Effects, Event, IdentityMismatch, Incompatible, RESYNC_HEALTHY,
    TopicHandle,
};

/// Events waiting for the consumer before the socket waits.
pub const EVENT_CAPACITY: usize = 256;
pub const BACKOFF_MIN: Duration = Duration::from_millis(50);
pub const BACKOFF_MAX: Duration = Duration::from_secs(2);
/// The steady wait between attempts while chasmd starts, so its socket is
/// found soon after it opens. Never longer than the first backoff.
pub const STARTING_RETRY: Duration = Duration::from_millis(5);
/// How long after asking launchd for chasmd [`ChannelConnector`] waits
/// before it asks again.
const KICKSTART_AGAIN: Duration = Duration::from_secs(1);
/// chasmd exiting this often within [`CRASH_WINDOW`] stops
/// [`ChannelConnector`] from starting it again.
pub const CRASH_LIMIT: usize = 3;
pub const CRASH_WINDOW: Duration = Duration::from_secs(10);
/// Frames waiting for the writer past which the connection closes.
pub const WRITE_FRAMES: usize = 4096;
/// Bytes waiting for the writer past which the connection closes.
pub const WRITE_BYTES: usize = 32 << 20;
/// How long a write may make no progress before the connection closes.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Opens the socket to chasmd.
pub trait Connector: Send + 'static {
    /// A [`io::ErrorKind::WouldBlock`] error means the daemon is starting:
    /// the attempt is retried every [`STARTING_RETRY`], without reporting
    /// [`Event::ConnectFailed`].
    fn connect(&mut self) -> io::Result<IpcStream>;

    /// The user asked to try again ([`Client::retry`]): forget past
    /// failures.
    fn reset(&mut self) {}

    /// Whether the connector stopped starting chasmd after repeated exits,
    /// until [`Self::reset`].
    fn is_crash_loop(&self) -> bool {
        false
    }

    /// When a remote connector failed closed because the host's identity
    /// changed, returns the mismatch so [`Client`] stops retrying and holds
    /// pending actions until explicit re-pairing.
    fn identity_mismatch(&self) -> Option<IdentityMismatch> {
        None
    }

    /// Bounded window during which `Refusal::UiLocked` is retried with backoff
    /// (for example while a stale remote bridge expires its heartbeat and
    /// releases `ui.lock`). `None` reports `UiLocked` immediately as an
    /// explicit second-app conflict.
    fn ui_lock_retry_window(&self) -> Option<Duration> {
        None
    }

    /// chasmd refused `hello` for its protocol with `refusal`: replaces it,
    /// if this connector may, so connecting again reaches a chasmd that
    /// speaks the client's protocol. Returns whether chasmd was asked to
    /// exit.
    fn upgrade(&mut self, hello: &ClientMsg, refusal: &Refusal) -> bool {
        let _ = (hello, refusal);
        false
    }
}

/// How long [`shutdown_older`] waits for chasmd's answers.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a connector that asked chasmd to exit waits for its lock.
const UPGRADE_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// What [`shutdown_older`] came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Upgrade {
    /// chasmd speaks the protocol: nothing to replace.
    Welcomed,
    /// chasmd refused the protocol and accepted `ShutdownForUpgrade`; it
    /// exits once it has stopped.
    Asked,
    /// chasmd refused the `Hello` for another reason, or refused to exit
    /// for this build ([`Refusal::OlderBuild`]).
    Refused(Refusal),
}

/// Says `hello` to the channel's chasmd and, if chasmd refuses its protocol,
/// asks it on the same connection to exit for this build
/// (`ShutdownForUpgrade`): chasmd takes only that request after refusing a
/// `Hello`, and only on that connection. chasmd refuses a build older than
/// its own.
pub fn shutdown_older(paths: &ChannelPaths, hello: &ClientMsg) -> io::Result<Upgrade> {
    let build_seq = hello_build_seq(hello)?;
    let (mut reader, mut writer) = say_hello(paths, hello)?;
    match answer(&mut reader)? {
        ServerMsg::Welcome { .. } => Ok(Upgrade::Welcomed),
        ServerMsg::Refused {
            reason: Refusal::Protocol { .. },
        } => Ok(match ask_to_exit(&mut reader, &mut writer, build_seq)? {
            None => Upgrade::Asked,
            Some(reason) => Upgrade::Refused(reason),
        }),
        ServerMsg::Refused { reason } => Ok(Upgrade::Refused(reason)),
        _ => unreachable!("answer returns a Welcome or a refusal"),
    }
}

/// What [`replace_older_build`] came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replace {
    /// chasmd is this build or a newer one, and stays. `phase` is where it
    /// stands if it welcomed the `Hello`, `None` if it refused the
    /// protocol.
    Current {
        build_id: String,
        build_seq: u64,
        phase: Option<DaemonPhase>,
    },
    /// chasmd, of the older build `build_id`, accepted `ShutdownForUpgrade`;
    /// it exits once it has stopped.
    Asked { build_id: String },
    /// chasmd refused the `Hello` for another reason than its protocol, or
    /// refused to exit for this build ([`Refusal::OlderBuild`]).
    Refused(Refusal),
}

/// Asks the channel's chasmd to exit for this build if it is an older one,
/// whether it speaks this build's protocol or not: by `ShutdownForUpgrade`
/// on the welcomed connection, or after chasmd refused the protocol. A
/// chasmd of this build or a newer one stays. Shims keep running either
/// way; only chasmd exits.
pub fn replace_older_build(paths: &ChannelPaths, hello: &ClientMsg) -> io::Result<Replace> {
    let ours = hello_build_seq(hello)?;
    let (mut reader, mut writer) = say_hello(paths, hello)?;
    let build_id = match answer(&mut reader)? {
        ServerMsg::Welcome {
            build_id,
            build_seq,
            phase,
            ..
        } if build_seq >= ours => {
            return Ok(Replace::Current {
                build_id,
                build_seq,
                phase: Some(phase),
            });
        }
        ServerMsg::Refused {
            reason:
                Refusal::Protocol {
                    build_id,
                    build_seq,
                    ..
                },
        } if build_seq >= ours => {
            return Ok(Replace::Current {
                build_id,
                build_seq,
                phase: None,
            });
        }
        ServerMsg::Welcome { build_id, .. }
        | ServerMsg::Refused {
            reason: Refusal::Protocol { build_id, .. },
        } => build_id,
        ServerMsg::Refused { reason } => return Ok(Replace::Refused(reason)),
        _ => unreachable!("answer returns a Welcome or a refusal"),
    };
    Ok(match ask_to_exit(&mut reader, &mut writer, ours)? {
        None => Replace::Asked { build_id },
        Some(reason) => Replace::Refused(reason),
    })
}

/// chasmd's answer to `hello`: a `Welcome` or a `Refused`. Asks nothing
/// more, so chasmd only sees a client come and go.
pub fn greet(paths: &ChannelPaths, hello: &ClientMsg) -> io::Result<ServerMsg> {
    let (mut reader, _writer) = say_hello(paths, hello)?;
    answer(&mut reader)
}

fn hello_build_seq(hello: &ClientMsg) -> io::Result<u64> {
    match hello {
        ClientMsg::Hello { build_seq, .. } => Ok(*build_seq),
        _ => Err(io::Error::other("not a Hello")),
    }
}

/// Connects to the channel's chasmd and sends `hello`.
fn say_hello(
    paths: &ChannelPaths,
    hello: &ClientMsg,
) -> io::Result<(BufReader<IpcStream>, IpcStream)> {
    let stream = IpcStream::connect(
        paths
            .connection_paths()?
            .socket_path(daemon::SOCKET)
            .map_err(io::Error::other)?,
    )?;
    stream.set_read_timeout(Some(UPGRADE_TIMEOUT))?;
    stream.set_write_timeout(Some(UPGRADE_TIMEOUT))?;
    let mut writer = stream.try_clone()?;
    wire::write(&mut writer, hello).map_err(wire::io_error)?;
    Ok((BufReader::new(stream), writer))
}

/// chasmd's answer to a `Hello`: a `Welcome` or a `Refused`.
fn answer(reader: &mut BufReader<IpcStream>) -> io::Result<ServerMsg> {
    loop {
        match wire::read::<ServerMsg>(reader).map_err(wire::io_error)? {
            Some(msg @ (ServerMsg::Welcome { .. } | ServerMsg::Refused { .. })) => return Ok(msg),
            Some(_) => {}
            None => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

/// Sends `ShutdownForUpgrade` for `build_seq` and waits until chasmd closes
/// the connection as it starts to stop (`None`), or refuses.
fn ask_to_exit(
    reader: &mut BufReader<IpcStream>,
    writer: &mut IpcStream,
    build_seq: u64,
) -> io::Result<Option<Refusal>> {
    wire::write(writer, &ClientMsg::ShutdownForUpgrade { build_seq }).map_err(wire::io_error)?;
    loop {
        match wire::read::<ServerMsg>(reader) {
            Ok(Some(ServerMsg::Refused { reason })) => return Ok(Some(reason)),
            // A welcomed connection may still carry what chasmd published
            // before it read the request.
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(wire::Error::Io(e)) if e.kind() == io::ErrorKind::ConnectionReset => {
                return Ok(None);
            }
            Err(e) => return Err(wire::io_error(e)),
        }
    }
}

impl<F: FnMut() -> io::Result<IpcStream> + Send + 'static> Connector for F {
    fn connect(&mut self) -> io::Result<IpcStream> {
        self()
    }
}

/// Connects to a channel's `chasmd.sock`, starting chasmd when nobody
/// listens and `chasmd.lock` is free: through the channel's LaunchAgent if
/// one is loaded, else as its own detached child. Once chasmd has exited [`CRASH_LIMIT`]
/// times within [`CRASH_WINDOW`] it stops starting chasmd until
/// [`Connector::reset`], and its connect error ends with the tail of
/// chasmd's log. It still connects to a chasmd started by someone else. The
/// runtime directory must be private to the user, as chasmd checks before it
/// listens.
pub struct ChannelConnector {
    paths: ChannelPaths,
    spawn: bool,
    started: Arc<Mutex<Started>>,
}

/// The chasmds this connector started.
#[derive(Default)]
struct Started {
    running: bool,
    /// When launchd was last asked for chasmd, which until then holds no
    /// lock that tells it is starting.
    kicked: Option<Instant>,
    /// When they exited, other than for losing the lock, within
    /// [`CRASH_WINDOW`].
    exits: VecDeque<Instant>,
    /// [`CRASH_LIMIT`] was reached: no more starts until reset.
    tripped: bool,
    /// An older chasmd was asked to exit; no other is until reset, so a
    /// [`daemon::chasmd_bin`] that is itself older isn't replaced in a loop.
    upgraded: bool,
}

impl Started {
    /// Whether chasmd may be started: not once [`CRASH_LIMIT`] exits fell
    /// within [`CRASH_WINDOW`], until [`Self::reset`].
    fn may_start(&self) -> bool {
        !self.tripped
    }

    /// Records an exit at `at`, tripping the cutoff if it is the
    /// [`CRASH_LIMIT`]th within [`CRASH_WINDOW`].
    fn exited(&mut self, at: Instant) {
        self.running = false;
        while self
            .exits
            .front()
            .is_some_and(|&t| at.duration_since(t) > CRASH_WINDOW)
        {
            self.exits.pop_front();
        }
        self.exits.push_back(at);
        self.tripped |= self.exits.len() >= CRASH_LIMIT;
    }

    fn reset(&mut self) {
        self.exits.clear();
        self.kicked = None;
        self.tripped = false;
        self.upgraded = false;
    }
}

fn crash_loop_lead() -> String {
    format!("chasmd exited {CRASH_LIMIT} times")
}

/// Bytes of chasmd's log a crash-loop error quotes.
const LOG_TAIL: u64 = 2048;

/// The last lines of `path`, up to [`LOG_TAIL`] bytes; empty if unreadable.
fn log_tail(path: &std::path::Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let start = len.saturating_sub(LOG_TAIL);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(LOG_TAIL).read_to_end(&mut bytes).is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    // A cut first line is dropped, unless it is all there is.
    let text = match text.split_once('\n') {
        Some((_, rest)) if start > 0 && !rest.trim().is_empty() => rest,
        _ => &text,
    };
    text.trim_end().to_owned()
}

impl ChannelConnector {
    pub fn new(paths: ChannelPaths, spawn: bool) -> Self {
        Self {
            paths,
            spawn,
            started: Arc::default(),
        }
    }

    fn ensure_started(&mut self) -> io::Result<()> {
        let mut started = self.started.lock().unwrap_or_else(|e| e.into_inner());
        if !started.may_start() {
            let log = self.paths.data_dir.join(daemon::LOG_FILE);
            let mut message = format!(
                "{} within {} s; see {}",
                crash_loop_lead(),
                CRASH_WINDOW.as_secs(),
                log.display()
            );
            let tail = log_tail(&log);
            if !tail.is_empty() {
                message.push('\n');
                message.push_str(&tail);
            }
            return Err(io::Error::other(message));
        }
        if started.running
            || (started.kicked).is_some_and(|at| at.elapsed() < KICKSTART_AGAIN)
            || !daemon::lock_free(&self.paths)?
        {
            return Ok(());
        }
        // launchd supervises the chasmd it starts, and restarts it itself.
        if daemon::kickstart_launch_agent(&self.paths)? {
            started.kicked = Some(Instant::now());
            return Ok(());
        }
        let child = daemon::spawn_chasmd(&self.paths)?;
        started.running = true;
        // Waits for the exit as it happens, and outlives the connector so
        // a chasmd outliving the client is still reaped.
        let started = self.started.clone();
        thread::spawn(move || wait_child(child, &started));
        Ok(())
    }
}

fn wait_child(mut child: Child, started: &Mutex<Started>) {
    let status = child.wait();
    let mut started = started.lock().unwrap_or_else(|e| e.into_inner());
    // Losing the race for the lock is no crash.
    if status.is_ok_and(|s| s.code() == Some(daemon::ALREADY_RUNNING)) {
        started.running = false;
    } else {
        started.exited(Instant::now());
    }
}

impl Connector for ChannelConnector {
    fn connect(&mut self) -> io::Result<IpcStream> {
        let paths = self.paths.connection_paths()?;
        // Without the runtime directory no chasmd listens, and one that
        // won't start chasmd has no reason to make it.
        if !self.spawn && !paths.runtime_dir.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no runtime directory {}", paths.runtime_dir.display()),
            ));
        }
        paths.ensure_runtime_dir()?;
        let path = paths
            .socket_path(daemon::SOCKET)
            .map_err(io::Error::other)?;
        match IpcStream::connect(&path) {
            Err(e)
                if self.spawn
                    && matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
            {
                self.ensure_started()?;
                // chasmd is starting: no failure to report yet.
                Err(io::Error::new(io::ErrorKind::WouldBlock, e))
            }
            other => other,
        }
    }

    fn reset(&mut self) {
        self.started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
    }

    fn is_crash_loop(&self) -> bool {
        !self
            .started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .may_start()
    }

    /// A connector that starts chasmd replaces one that refuses its protocol
    /// and is no newer, as the skew policy has a newer client do: it asks
    /// it to exit and waits for its lock, and connecting again starts this
    /// build's chasmd.
    fn upgrade(&mut self, hello: &ClientMsg, refusal: &Refusal) -> bool {
        let (
            ClientMsg::Hello {
                build_seq: ours, ..
            },
            Refusal::Protocol { build_seq, .. },
        ) = (hello, refusal)
        else {
            return false;
        };
        if !self.spawn || ours < build_seq {
            return false;
        }
        {
            let mut started = self.started.lock().unwrap_or_else(|e| e.into_inner());
            if started.upgraded {
                return false;
            }
            started.upgraded = true;
        }
        match shutdown_older(&self.paths, hello) {
            Ok(Upgrade::Asked) => {}
            // Someone else replaced it, or it is gone: connect again.
            Ok(Upgrade::Welcomed) => return true,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return true;
            }
            Ok(Upgrade::Refused(_)) | Err(_) => return false,
        }
        // Connecting again after the wait either way: to the chasmd that
        // replaced it, or to the same one, which `upgraded` doesn't ask
        // again.
        let deadline = Instant::now() + UPGRADE_EXIT_TIMEOUT;
        while Instant::now() < deadline && !daemon::lock_free(&self.paths).unwrap_or(false) {
            thread::sleep(Duration::from_millis(50));
        }
        true
    }
}

/// A client of chasmd. Dropping it stops the connection; the connection
/// thread ends on its own once a connection attempt in progress returns.
pub struct Client {
    inner: Arc<Inner>,
}

/// The client's events, in order. Dropping it stops the connection.
/// Events caused after the client stopped are dropped, so once
/// [`Events::recv`] returns `None` it always does.
pub struct Events {
    inner: Arc<Inner>,
}

struct Inner {
    shared: Mutex<Shared>,
    /// The connection thread: stop, retry.
    wake: Condvar,
    /// The connection thread: the consumer took events.
    room: Condvar,
    /// The consumer: events arrived, or the client stopped.
    ready: Condvar,
    /// The timer thread: a resubscribe was delayed, or the client stopped.
    timer: Condvar,
}

struct Shared {
    core: ClientCore,
    events: VecDeque<Event>,
    writer: Option<Outgoing>,
    stream: Option<IpcStream>,
    /// The client or the consumer is gone, or the connection thread ended.
    stopped: bool,
    /// [`Client::retry`] was called while waiting to connect.
    retry: bool,
    /// [`Client::pause`]: no connection until [`Client::resume`].
    paused: bool,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands the core's messages to the writer, queues its events and
    /// closes the connection if asked to. Returns whether it closed.
    fn apply(&self, shared: &mut Shared, fx: Effects) -> bool {
        if shared.stopped {
            return true;
        }
        let mut closed = fx.disconnect;
        if let Some(writer) = &shared.writer
            && !fx.send.is_empty()
            && !writer.send(fx.send)
        {
            // Too far behind: the connection closes and the next sends
            // what is still wanted.
            shared.writer = None;
            closed = true;
        }
        if fx.resync_later {
            self.timer.notify_all();
        }
        if closed && let Some(stream) = &shared.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if !fx.events.is_empty() {
            shared.events.extend(fx.events);
            self.ready.notify_all();
        }
        closed
    }

    fn push(&self, shared: &mut Shared, event: Event) {
        if !shared.stopped {
            shared.events.push_back(event);
            self.ready.notify_all();
        }
    }

    /// Waits for the consumer to make room. `None` once stopped.
    fn wait_room<'a>(
        &'a self,
        mut shared: MutexGuard<'a, Shared>,
    ) -> Option<MutexGuard<'a, Shared>> {
        while !shared.stopped && shared.events.len() >= EVENT_CAPACITY {
            shared = self.room.wait(shared).unwrap_or_else(|e| e.into_inner());
        }
        (!shared.stopped).then_some(shared)
    }

    fn stop(&self) {
        let mut shared = self.lock();
        shared.stopped = true;
        if let Some(stream) = &shared.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
        drop(shared);
        self.wake.notify_all();
        self.room.notify_all();
        self.ready.notify_all();
        self.timer.notify_all();
    }
}

impl Client {
    /// Starts connecting in the background.
    pub fn start(config: Config, connector: impl Connector) -> (Self, Events) {
        Self::with_backoff(config, connector, BACKOFF_MIN, BACKOFF_MAX)
    }

    /// Starts paused without attempting a connection until [`Self::resume`].
    /// Used for explicitly disconnected remote hosts so startup never opens
    /// an SSH session before the user reconnects.
    pub fn start_paused(config: Config, connector: impl Connector) -> (Self, Events) {
        Self::with_timing_paused(
            config,
            connector,
            BACKOFF_MIN,
            BACKOFF_MAX,
            RESYNC_HEALTHY,
            true,
        )
    }

    /// Reported when chasmd closes a welcomed connection before it has been
    /// healthy for [`RESYNC_HEALTHY`] and no read error says why.
    pub const EARLY_CLOSE: &'static str = "chasmd closed the connection right after welcoming";

    /// Like [`Self::start`], waiting from `min` to `max` between attempts.
    pub fn with_backoff(
        config: Config,
        connector: impl Connector,
        min: Duration,
        max: Duration,
    ) -> (Self, Events) {
        Self::with_timing(config, connector, min, max, RESYNC_HEALTHY)
    }

    /// Like [`Self::with_backoff`]; the wait returns to `min` only after a
    /// connection stayed welcomed for `healthy`.
    pub fn with_timing(
        config: Config,
        connector: impl Connector,
        min: Duration,
        max: Duration,
        healthy: Duration,
    ) -> (Self, Events) {
        Self::with_timing_paused(config, connector, min, max, healthy, false)
    }

    fn with_timing_paused(
        config: Config,
        connector: impl Connector,
        min: Duration,
        max: Duration,
        healthy: Duration,
        paused: bool,
    ) -> (Self, Events) {
        let max = max.min(Duration::from_secs(3600));
        let min = min.min(max);
        let inner = Arc::new(Inner {
            shared: Mutex::new(Shared {
                core: ClientCore::new(config),
                events: VecDeque::new(),
                writer: None,
                stream: None,
                stopped: false,
                retry: false,
                paused,
            }),
            wake: Condvar::new(),
            room: Condvar::new(),
            ready: Condvar::new(),
            timer: Condvar::new(),
        });
        thread::spawn({
            let inner = inner.clone();
            move || {
                // However the thread ends, the consumer hears of it.
                let _stop = StopOnDrop(&inner);
                run(&inner, connector, min, max, healthy);
            }
        });
        thread::spawn({
            let inner = inner.clone();
            move || resync_timer(&inner)
        });
        let events = Events {
            inner: inner.clone(),
        };
        (Self { inner }, events)
    }

    /// Subscribes `topic` on every connection until unsubscribed. Track the
    /// handle in the store before applying further events.
    pub fn subscribe(&self, topic: Topic) -> TopicHandle {
        let mut handle = None;
        self.call(|core| {
            let (h, fx) = core.subscribe(topic);
            handle = Some(h);
            fx
        });
        handle.expect("subscribe returns a handle")
    }

    pub fn unsubscribe(&self, handle: TopicHandle) {
        self.call(|core| core.unsubscribe(handle));
    }

    /// Resubscribes a handle whose view of subscription `sub` desynced: at
    /// once, or later after desyncs in a row (see [`ClientCore::resync`]).
    pub fn resync(&self, handle: TopicHandle, sub: SubId) {
        self.call(|core| core.resync(handle, sub, Instant::now()));
    }

    /// Sends what [`Store::begin_load_older`](crate::Store::begin_load_older)
    /// returned.
    pub fn load_older(
        &self,
        handle: TopicHandle,
        sub: SubId,
        cursor: PageCursor,
        until: Option<chasm_protocol::TimelinePos>,
    ) {
        self.call(|core| core.load_older(handle, sub, cursor, until));
    }

    /// Submits an action under a new ID; its `Ack` carries the ID.
    pub fn act(&self, action: Action) -> ActionId {
        let id = crate::new_action_id();
        self.act_with_id(id, action);
        id
    }

    /// Submits an action under `id`, such as a resend of a pending one.
    pub fn act_with_id(&self, id: ActionId, action: Action) {
        self.call(|core| core.act(id, action));
    }

    /// Stops resending a pending action; see [`ClientCore::discard`].
    pub fn discard(&self, id: ActionId) -> bool {
        self.inner.lock().core.discard(id)
    }

    /// See [`ClientCore::focused`].
    pub fn focused(&self) {
        self.call(ClientCore::focused);
    }

    /// See [`ClientCore::machine_reply`].
    pub fn machine_reply(
        &self,
        id: ActionId,
        result: Result<chasm_protocol::MachineAnswer, String>,
    ) {
        self.call(|core| core.machine_reply(id, result));
    }

    /// See [`ClientCore::browser_reply`].
    pub fn browser_reply(&self, call: u64, result: Result<chasm_protocol::BrowserReply, String>) {
        self.call(|core| core.browser_reply(call, result));
    }

    /// See [`ClientCore::showing`].
    pub fn showing(&self, showing: crate::core::Showing) {
        self.call(|core| core.showing(showing));
    }

    /// See [`ClientCore::status_focus`].
    pub fn status_focus(&self, focus: chasm_model::status_bar::Focus) {
        self.call(|core| core.status_focus(focus));
    }

    /// See [`ClientCore::watch_jobs`].
    pub fn watch_jobs(&self, watch: crate::JobsWatch) {
        self.call(|core| core.watch_jobs(watch));
    }

    pub fn fetch(&self, what: FetchReq) -> FetchId {
        let mut req = None;
        self.call(|core| {
            let (r, fx) = core.fetch(what);
            req = Some(r);
            fx
        });
        req.expect("fetch returns an ID")
    }

    /// Actions not acknowledged yet, oldest first.
    pub fn pending(&self) -> Vec<(ActionId, Action)> {
        self.inner.lock().core.pending().to_vec()
    }

    /// The active identity mismatch holding automatic reconnects, if any.
    pub fn identity_mismatch(&self) -> Option<IdentityMismatch> {
        self.inner.lock().core.identity_mismatch().cloned()
    }

    /// Connects again now while waiting to: after chasmd refused the
    /// client, or during the backoff, which also clears the connector's
    /// failures and reports the next failure even if it repeats the last.
    /// While connecting, that is once the attempt ends. Does nothing while
    /// connected.
    pub fn retry(&self) {
        let mut shared = self.inner.lock();
        if !matches!(
            shared.core.state(),
            ConnState::Disconnected
                | ConnState::CrashLoop { .. }
                | ConnState::Incompatible(_)
                | ConnState::Connecting
        ) {
            return;
        }
        let fx = shared.core.retry();
        shared.retry = true;
        self.inner.apply(&mut shared, fx);
        drop(shared);
        self.inner.wake.notify_all();
    }

    /// Closes the connection and connects again only after
    /// [`Self::resume`]: chasmd is neither reached nor started meanwhile,
    /// and it sees the client gone, as the app restarting needs. What the
    /// client asks while paused waits for the next connection.
    pub fn pause(&self) {
        let mut shared = self.inner.lock();
        shared.paused = true;
        if let Some(stream) = &shared.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
        drop(shared);
        self.inner.wake.notify_all();
    }

    /// Connects again after [`Self::pause`], at once.
    pub fn resume(&self) {
        let mut shared = self.inner.lock();
        if !std::mem::take(&mut shared.paused) {
            return;
        }
        shared.retry = true;
        drop(shared);
        self.inner.wake.notify_all();
    }

    fn call(&self, f: impl FnOnce(&mut ClientCore) -> Effects) {
        let mut shared = self.inner.lock();
        let fx = f(&mut shared.core);
        self.inner.apply(&mut shared, fx);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.inner.stop();
    }
}

struct StopOnDrop<'a>(&'a Inner);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl Events {
    /// The next event; `None` once the client stopped and every event was
    /// taken.
    pub fn recv(&self) -> Option<Event> {
        let mut shared = self.inner.lock();
        loop {
            if let Some(event) = self.take(&mut shared) {
                return Some(event);
            }
            if shared.stopped {
                return None;
            }
            shared = self
                .inner
                .ready
                .wait(shared)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Event, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut shared = self.inner.lock();
        loop {
            if let Some(event) = self.take(&mut shared) {
                return Ok(event);
            }
            if shared.stopped {
                return Err(RecvTimeoutError::Disconnected);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(RecvTimeoutError::Timeout);
            }
            shared = self
                .inner
                .ready
                .wait_timeout(shared, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// The next event if one is waiting.
    pub fn try_recv(&self) -> Option<Event> {
        self.take(&mut self.inner.lock())
    }

    fn take(&self, shared: &mut Shared) -> Option<Event> {
        let event = shared.events.pop_front()?;
        self.inner.room.notify_all();
        Some(event)
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.inner.stop();
    }
}

/// Outcome of a single connection attempt driven by [`run`].
enum AttemptOutcome {
    /// The client or consumer stopped while serving the connection.
    Stopped,
    /// `Welcome` was received and the connection later closed.
    Welcomed {
        healthy: bool,
        failure: Option<String>,
        identity_mismatch: Option<IdentityMismatch>,
    },
    /// `chasmd` refused with `Refusal::UiLocked` inside the retry window.
    UiLocked,
    /// Transient or non-fatal failure before `Welcome`.
    Retryable { failure: Option<String> },
    /// The connector stopped starting `chasmd` after repeated exits.
    CrashLoop { failure: Option<String> },
    /// Remote host or store identity changed; hold pending actions.
    IdentityMismatch {
        mismatch: IdentityMismatch,
        failure: Option<String>,
    },
}

/// Tracks reconnect backoff and the bounded `Refusal::UiLocked` retry window
/// across connection attempts.
struct RetryPolicy {
    min: Duration,
    max: Duration,
    healthy_after: Duration,
    ui_lock_window: Option<Duration>,
    delay: Duration,
    ui_lock_since: Option<Instant>,
    /// The last attempt found chasmd starting.
    starting: bool,
}

impl RetryPolicy {
    fn new(
        min: Duration,
        max: Duration,
        healthy_after: Duration,
        ui_lock_window: Option<Duration>,
    ) -> Self {
        Self {
            min,
            max,
            healthy_after,
            ui_lock_window,
            delay: min,
            ui_lock_since: None,
            starting: false,
        }
    }

    fn reset(&mut self) {
        self.delay = self.min;
        self.ui_lock_since = None;
    }

    fn clear_ui_lock(&mut self) {
        self.ui_lock_since = None;
    }

    fn classify(&mut self, inner: &Inner, connector: &mut impl Connector) -> AttemptOutcome {
        self.starting = false;
        match connector.connect() {
            Ok(stream) => match serve(inner, stream, self.ui_lock_window, self.ui_lock_since) {
                Some(Served::Welcomed { uptime, error }) => {
                    self.clear_ui_lock();
                    let healthy = uptime >= self.healthy_after;
                    let failure = (!healthy).then(|| error.unwrap_or(Client::EARLY_CLOSE.into()));
                    AttemptOutcome::Welcomed {
                        healthy,
                        failure,
                        identity_mismatch: connector.identity_mismatch(),
                    }
                }
                Some(Served::UiLocked) => {
                    self.ui_lock_since.get_or_insert_with(Instant::now);
                    AttemptOutcome::UiLocked
                }
                Some(Served::NotWelcomed) => self.non_welcomed(None, connector.identity_mismatch()),
                Some(Served::Unreadable(error)) => {
                    self.non_welcomed(Some(error), connector.identity_mismatch())
                }
                None => AttemptOutcome::Stopped,
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                self.starting = true;
                AttemptOutcome::Retryable { failure: None }
            }
            Err(e) => {
                let failure = Some(e.to_string());
                if let Some(mismatch) = connector.identity_mismatch() {
                    AttemptOutcome::IdentityMismatch { mismatch, failure }
                } else if connector.is_crash_loop() {
                    AttemptOutcome::CrashLoop { failure }
                } else {
                    AttemptOutcome::Retryable { failure }
                }
            }
        }
    }

    fn non_welcomed(
        &self,
        failure: Option<String>,
        mismatch: Option<IdentityMismatch>,
    ) -> AttemptOutcome {
        match mismatch {
            Some(mismatch) => AttemptOutcome::IdentityMismatch { mismatch, failure },
            None => AttemptOutcome::Retryable { failure },
        }
    }

    fn wait_duration(&self, is_ui_lock: bool) -> Duration {
        if self.starting {
            STARTING_RETRY.min(self.min)
        } else if is_ui_lock
            && let (Some(window), Some(since)) = (self.ui_lock_window, self.ui_lock_since)
        {
            let left = window.saturating_sub(since.elapsed());
            self.delay.min(left)
        } else {
            self.delay
        }
    }

    fn advance(&mut self) {
        if !self.starting {
            self.delay = (self.delay * 2).min(self.max);
        }
    }
}

fn run(
    inner: &Inner,
    mut connector: impl Connector,
    min: Duration,
    max: Duration,
    healthy_after: Duration,
) {
    let mut policy = RetryPolicy::new(min, max, healthy_after, connector.ui_lock_retry_window());
    let mut last_error: Option<String> = None;
    let mut was_paused = false;
    loop {
        let mut shared = inner.lock();
        while !shared.stopped && (shared.paused || (!shared.retry && shared.core.is_blocked())) {
            if shared.paused {
                was_paused = true;
            }
            shared = inner.wake.wait(shared).unwrap_or_else(|e| e.into_inner());
        }
        if std::mem::take(&mut was_paused) {
            policy.clear_ui_lock();
        }
        let retried = std::mem::take(&mut shared.retry);
        if retried {
            drop(shared);
            connector.reset();
            policy.reset();
            last_error = None;
            shared = inner.lock();
        }
        // Each attempt adds events: wait for the consumer like the socket
        // does.
        let Some(mut shared) = inner.wait_room(shared) else {
            return;
        };
        if retried || !matches!(shared.core.state(), ConnState::CrashLoop { .. }) {
            let fx = shared.core.connecting();
            inner.apply(&mut shared, fx);
        }
        drop(shared);

        // A welcome that does not last is a failure: backing off must not
        // restart from the minimum each time.
        let was_starting = policy.starting;
        let outcome = policy.classify(inner, &mut connector);
        let starting = policy.starting;
        let (welcomed, healthy, is_ui_lock, failure, crash_loop, identity_mismatch) = match outcome
        {
            AttemptOutcome::Stopped => return,
            AttemptOutcome::Welcomed {
                healthy,
                failure,
                identity_mismatch,
            } => (true, healthy, false, failure, false, identity_mismatch),
            AttemptOutcome::UiLocked => (false, false, true, None, false, None),
            AttemptOutcome::Retryable { failure } => (false, false, false, failure, false, None),
            AttemptOutcome::CrashLoop { failure } => (false, false, false, failure, true, None),
            AttemptOutcome::IdentityMismatch { mismatch, failure } => {
                (false, false, false, failure, false, Some(mismatch))
            }
        };
        let failure = failure.or_else(|| identity_mismatch.as_ref().map(ToString::to_string));
        if let Some(error) = &failure
            && last_error.as_ref() != Some(error)
        {
            inner.push(&mut inner.lock(), Event::ConnectFailed(error.clone()));
            last_error = Some(error.clone());
        }
        let mut shared = inner.lock();
        if is_ui_lock {
            inner.push(&mut shared, Event::Locked);
            last_error = None;
        }
        // While chasmd starts the client stays `Connecting`: a consumer
        // isn't woken for each attempt.
        if starting && !was_starting {
            inner.push(&mut shared, Event::DaemonStarting);
        } else if !starting {
            let fx = if let Some(mismatch) = identity_mismatch {
                shared.core.identity_changed(mismatch)
            } else if crash_loop {
                shared.core.crash_loop(failure.unwrap_or_default())
            } else {
                shared.core.disconnected()
            };
            inner.apply(&mut shared, fx);
        }
        if healthy {
            policy.delay = policy.min;
        }
        if welcomed {
            // A retry asked for while connecting is moot once welcomed.
            shared.retry = false;
        }
        // A welcome, refusal, or identity change ends the failure: the next one is new.
        if healthy || shared.core.is_blocked() {
            last_error = None;
            policy.clear_ui_lock();
        }
        if let ConnState::Incompatible(Incompatible::Refused(refusal @ Refusal::Protocol { .. })) =
            shared.core.state()
        {
            let (refusal, hello) = (refusal.clone(), shared.core.config().hello());
            inner.push(&mut shared, Event::Replacing(true));
            drop(shared);
            let upgraded = connector.upgrade(&hello, &refusal);
            shared = inner.lock();
            if upgraded {
                let fx = shared.core.retry();
                inner.apply(&mut shared, fx);
                policy.delay = policy.min;
            }
            // After the refusal it answers is over, if it is.
            inner.push(&mut shared, Event::Replacing(false));
        }
        let wait = policy.wait_duration(is_ui_lock);
        let deadline = Instant::now() + wait;
        while !shared.stopped && !shared.retry && !shared.paused {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            shared = inner
                .wake
                .wait_timeout(shared, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if shared.stopped {
            return;
        }
        policy.advance();
    }
}

/// Sends the core's delayed resubscribes when they are due, until the
/// client stops.
fn resync_timer(inner: &Inner) {
    let mut shared = inner.lock();
    while !shared.stopped {
        let now = Instant::now();
        shared = match shared.core.next_resync() {
            Some(due) if due <= now => {
                let fx = shared.core.resync_due(now);
                inner.apply(&mut shared, fx);
                shared
            }
            Some(due) => {
                let waited = inner.timer.wait_timeout(shared, due - now);
                waited.unwrap_or_else(|e| e.into_inner()).0
            }
            None => inner.timer.wait(shared).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

/// How a connection ended.
enum Served {
    Welcomed {
        /// How long the connection stayed welcomed.
        uptime: Duration,
        /// The read error that ended it, if it was not a clean close.
        error: Option<String>,
    },
    /// chasmd refused `Hello` with `Refusal::UiLocked` while within the
    /// connector's bounded stale-lock retry window.
    UiLocked,
    NotWelcomed,
    /// chasmd answered before welcoming with a frame this build can't
    /// decode, such as one of a protocol it misreads: retrying alone won't
    /// help, so it is reported as a failure.
    Unreadable(String),
}

/// Runs one connection until it ends. Returns `None` once the client
/// stopped.
fn serve(
    inner: &Inner,
    stream: IpcStream,
    ui_lock_window: Option<Duration>,
    ui_lock_since: Option<Instant>,
) -> Option<Served> {
    let (Ok(write_half), Ok(control)) = (stream.try_clone(), stream.try_clone()) else {
        return Some(Served::NotWelcomed);
    };
    let (outgoing, frames) = Outgoing::new(WRITE_FRAMES, WRITE_BYTES);
    let writer = {
        let mut shared = inner.lock();
        if shared.stopped {
            return None;
        }
        // Paused while connecting: this connection never starts.
        if shared.paused {
            let _ = stream.shutdown(Shutdown::Both);
            return Some(Served::NotWelcomed);
        }
        let queued = outgoing.queued.clone();
        let writer = thread::spawn(move || write_loop(write_half, &frames, &queued, WRITE_TIMEOUT));
        shared.writer = Some(outgoing);
        shared.stream = Some(control);
        let fx = shared.core.connected();
        inner.apply(&mut shared, fx);
        writer
    };
    let mut alive = true;
    let mut welcomed = false;
    let mut welcomed_at = None;
    let mut unreadable = None;
    let mut read_error = None;
    let mut ui_locked = false;
    let mut reader = BufReader::new(stream);
    loop {
        let payload = match wire::read_payload(&mut reader) {
            Ok(Some(payload)) => payload,
            Ok(None) => break,
            Err(e) => {
                read_error = Some(e.to_string());
                break;
            }
        };
        // Decoded before taking the lock, which the consumer's calls wait
        // on.
        let msg = wire::decode::<ServerMsg>(&payload).map_err(|e| match welcomed {
            false => Err(e),
            true => Ok(wire::routing(&payload)),
        });
        if !welcomed
            && matches!(
                msg,
                Ok(ServerMsg::Refused {
                    reason: Refusal::UiLocked {}
                })
            )
            && ui_lock_window.is_some_and(|w| ui_lock_since.is_none_or(|s| s.elapsed() < w))
        {
            ui_locked = true;
            break;
        }
        let mut shared = inner.lock();
        let fx = match msg {
            Ok(msg) => shared.core.on_msg(msg),
            Err(Err(e)) => {
                unreadable = Some(format!("cannot read chasmd's handshake: {e}"));
                Effects {
                    disconnect: true,
                    ..Effects::default()
                }
            }
            Err(Ok(routing)) => shared.core.on_undecodable(routing, Instant::now()),
        };
        welcomed |= shared.core.is_welcomed();
        if welcomed {
            welcomed_at.get_or_insert_with(Instant::now);
        }
        // Frames already buffered behind a closing message belong to the
        // abandoned connection.
        let closed = inner.apply(&mut shared, fx);
        alive = inner.wait_room(shared).is_some();
        if !alive || closed {
            break;
        }
    }
    {
        let mut shared = inner.lock();
        shared.writer = None;
        if let Some(stream) = shared.stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
    let _ = writer.join();
    alive.then_some(match (welcomed, ui_locked, unreadable) {
        (true, _, _) => Served::Welcomed {
            uptime: welcomed_at.map_or(Duration::ZERO, |at| at.elapsed()),
            error: read_error,
        },
        (false, true, _) => Served::UiLocked,
        (false, false, Some(error)) => Served::Unreadable(error),
        (false, false, None) => Served::NotWelcomed,
    })
}

/// The encoded frames waiting for a connection's writer.
struct Outgoing {
    frames: Sender<Vec<u8>>,
    /// Their count and bytes; the writer subtracts what it wrote.
    queued: Arc<Queued>,
    max_frames: usize,
    max_bytes: usize,
}

#[derive(Default)]
struct Queued {
    frames: AtomicUsize,
    bytes: AtomicUsize,
}

impl Queued {
    fn add(&self, len: usize) {
        self.frames.fetch_add(1, Ordering::AcqRel);
        self.bytes.fetch_add(len, Ordering::AcqRel);
    }

    fn sub(&self, len: usize) {
        self.frames.fetch_sub(1, Ordering::AcqRel);
        self.bytes.fetch_sub(len, Ordering::AcqRel);
    }
}

impl Outgoing {
    fn new(max_frames: usize, max_bytes: usize) -> (Self, Receiver<Vec<u8>>) {
        let (frames, rx) = mpsc::channel();
        let outgoing = Self {
            frames,
            queued: Arc::default(),
            max_frames,
            max_bytes,
        };
        (outgoing, rx)
    }

    /// Queues `batch` for the writer, whole. `false` if what already
    /// waits is past a bound, a message doesn't encode, or the writer is
    /// gone.
    fn send(&self, batch: Vec<ClientMsg>) -> bool {
        if self.queued.frames.load(Ordering::Acquire) > self.max_frames
            || self.queued.bytes.load(Ordering::Acquire) > self.max_bytes
        {
            return false;
        }
        batch.iter().all(|msg| {
            let Ok(frame) = wire::encode(msg) else {
                return false;
            };
            let len = frame.len();
            self.queued.add(len);
            if self.frames.send(frame).is_err() {
                self.queued.sub(len);
                return false;
            }
            true
        })
    }
}

fn write_loop(mut stream: IpcStream, rx: &Receiver<Vec<u8>>, queued: &Queued, timeout: Duration) {
    if stream.set_write_timeout(Some(timeout)).is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    while let Ok(frame) = rx.recv() {
        let written = io::Write::write_all(&mut stream, &frame);
        queued.sub(frame.len());
        if written.is_err() {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn msg() -> ClientMsg {
        ClientMsg::Unsubscribe { sub: SubId(1) }
    }

    fn test_config() -> Config {
        Config {
            channel: "test".into(),
            kind: chasm_protocol::ClientKind::App,
            build_id: "b".into(),
            build_seq: 1,
        }
    }

    #[test]
    fn a_batch_goes_whole_but_none_after_the_writer_falls_behind() {
        let len = wire::encode(&msg()).unwrap().len();
        let (outgoing, rx) = Outgoing::new(2, 3 * len);
        // Past both bounds, one batch still goes.
        assert!(outgoing.send(vec![msg(); 5]));
        assert!(!outgoing.send(vec![msg()]), "five frames wait");
        // The writer took three: two frames, within bounds.
        for _ in 0..3 {
            outgoing.queued.sub(rx.recv().unwrap().len());
        }
        assert!(outgoing.send(vec![msg()]));
        assert!(!outgoing.send(vec![msg()]), "three frames wait");
        let (outgoing, _rx) = Outgoing::new(usize::MAX, 2 * len);
        assert!(outgoing.send(vec![msg(); 3]));
        assert!(!outgoing.send(vec![msg()]), "past the byte bound");
    }

    #[test]
    fn a_write_the_peer_never_reads_times_out_and_closes() {
        let (ours, theirs) = IpcStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let queued = Arc::new(Queued::default());
        let writer = thread::spawn({
            let queued = queued.clone();
            move || write_loop(ours, &rx, &queued, Duration::from_millis(200))
        });
        // Far more than a socket buffer holds, never read.
        queued.add(8 << 20);
        tx.send(vec![0; 8 << 20]).unwrap();
        let started = Instant::now();
        while !writer.is_finished() {
            assert!(started.elapsed() < Duration::from_secs(10), "still writing");
            thread::sleep(Duration::from_millis(10));
        }
        writer.join().unwrap();
        assert_eq!(queued.bytes.load(Ordering::Acquire), 0);
        // Shut, so the peer reads to its end.
        io::Read::read_to_end(&mut &theirs, &mut Vec::new()).unwrap();
        drop(tx);
    }

    #[test]
    fn crash_limit_latches_until_reset() {
        let t0 = Instant::now();
        let mut started = Started::default();
        for i in 0..CRASH_LIMIT - 1 {
            started.exited(t0 + Duration::from_secs(i as u64 * 4));
            assert!(started.may_start());
        }
        // The last exit falls inside the first's window; the cutoff holds
        // however late the next start is considered.
        started.exited(t0 + CRASH_WINDOW - Duration::from_secs(1));
        assert!(!started.may_start());
        started.reset();
        assert!(started.may_start());
    }

    #[test]
    fn exits_spread_out_never_trip() {
        let t0 = Instant::now();
        let mut started = Started::default();
        for i in 0..10u32 {
            started.exited(t0 + (CRASH_WINDOW / 2 + Duration::from_secs(1)) * i);
            assert!(started.may_start(), "exit {i}");
        }
    }

    /// A tripped connector refuses to start chasmd.
    #[test]
    fn a_tripped_connector_reports_crash_loop_state() {
        let tmp = tempfile::tempdir().unwrap();
        let channel = chasm_core::channel::Channel::parse("trip").unwrap();
        let paths = ChannelPaths::new(channel, tmp.path(), 0);
        let mut connector = ChannelConnector::new(paths, true);
        assert!(!connector.is_crash_loop());
        {
            let mut started = connector.started.lock().unwrap();
            let now = Instant::now();
            for _ in 0..CRASH_LIMIT {
                started.exited(now);
            }
        }
        assert!(connector.is_crash_loop());
        let error = connector.ensure_started().unwrap_err().to_string();
        assert!(error.starts_with(&crash_loop_lead()), "{error}");
    }

    #[test]
    fn a_retry_while_connecting_reports_the_failure_again() {
        let (entered_tx, entered) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let mut attempts = 0;
        let connector = move || {
            attempts += 1;
            if attempts == 2 {
                entered_tx.send(()).unwrap();
                go_rx.recv().unwrap();
            }
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "down"))
        };
        let (client, events) = Client::with_backoff(
            test_config(),
            connector,
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        let failed = |timeout| {
            let deadline = Instant::now() + timeout;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match events.recv_timeout(left) {
                    Ok(Event::ConnectFailed(error)) => break Some(error),
                    Ok(_) => continue,
                    Err(_) => break None,
                }
            }
        };
        assert_eq!(failed(Duration::from_secs(5)).as_deref(), Some("down"));
        entered.recv().unwrap();
        client.retry();
        go.send(()).unwrap();
        assert_eq!(
            failed(Duration::from_secs(2)).as_deref(),
            Some("down"),
            "the failure after the retry is reported"
        );
        drop(client);
    }

    #[test]
    fn a_paused_client_neither_connects_nor_retries_until_resumed() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counted = attempts.clone();
        let connector = move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "down"))
        };
        let (client, _events) = Client::with_backoff(
            test_config(),
            connector,
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        let reaches = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while attempts.load(Ordering::SeqCst) < n {
                assert!(Instant::now() < deadline, "stuck before attempt {n}");
                thread::sleep(Duration::from_millis(1));
            }
        };
        reaches(2);
        client.pause();
        // An attempt under way when it paused may still end.
        thread::sleep(Duration::from_millis(30));
        let paused = attempts.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            paused,
            "connected while paused"
        );
        client.resume();
        reaches(paused + 2);
        drop(client);
    }

    /// An answer before the welcome that doesn't decode ends the attempt,
    /// even with the peer still connected, and is reported once until the
    /// user retries.
    #[test]
    fn an_unreadable_handshake_is_a_failure() {
        let (held_tx, held) = mpsc::channel::<IpcStream>();
        // Each attempt waits for its turn, so none is under way unseen when
        // the test retries.
        let (turns, turn) = mpsc::channel::<()>();
        let connector = move || {
            turn.recv().map_err(io::Error::other)?;
            let (ours, theirs) = IpcStream::pair()?;
            let held_tx = held_tx.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(theirs.try_clone().unwrap());
                let _ = wire::read::<ClientMsg>(&mut reader);
                let mut theirs = theirs;
                // Routable as a delta, yet no message.
                let _ = chasm_shim_protocol::framing::write_frame(
                    &mut theirs,
                    br#"{"Delta":{"sub":0,"seq":"x"}}"#,
                );
                let _ = held_tx.send(theirs);
            });
            Ok(ours)
        };
        let (client, events) = Client::with_backoff(
            test_config(),
            connector,
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        // Failures reported over the next `attempts` connection attempts.
        let failures_over = |attempts: usize| {
            for _ in 0..attempts {
                turns.send(()).unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut seen, mut failures) = (0, Vec::new());
            while seen < attempts {
                assert!(Instant::now() < deadline, "stuck after {seen} attempts");
                let left = deadline.saturating_duration_since(Instant::now());
                match events.recv_timeout(left).expect("an event") {
                    Event::State(ConnState::Disconnected) => seen += 1,
                    Event::ConnectFailed(error) => failures.push(error),
                    Event::Welcome { .. } => panic!("welcomed"),
                    _ => {}
                }
            }
            failures
        };
        let failures = failures_over(4);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("handshake"), "{failures:?}");
        client.retry();
        // The first may have begun before the retry.
        assert_eq!(failures_over(3).len(), 1, "reported again after a retry");
        drop(client);
        drop(turns);
        drop(held);
    }

    #[test]
    fn retry_during_inflight_crash_loop_connect_transitions_to_connecting() {
        use std::sync::atomic::AtomicBool;

        struct CrashLoopConnector {
            crash_loop: Arc<AtomicBool>,
            attempts: usize,
            entered: mpsc::Sender<usize>,
            go: mpsc::Receiver<()>,
        }

        impl Connector for CrashLoopConnector {
            fn connect(&mut self) -> io::Result<IpcStream> {
                self.attempts += 1;
                let _ = self.entered.send(self.attempts);
                let _ = self.go.recv();
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, "crashed"))
            }

            fn is_crash_loop(&self) -> bool {
                self.crash_loop.load(Ordering::SeqCst)
            }

            fn reset(&mut self) {
                self.crash_loop.store(false, Ordering::SeqCst);
            }
        }

        let (entered_tx, entered) = mpsc::channel();
        let (go_tx, go) = mpsc::channel();
        let connector = CrashLoopConnector {
            crash_loop: Arc::new(AtomicBool::new(true)),
            attempts: 0,
            entered: entered_tx,
            go,
        };
        let (client, events) = Client::with_backoff(
            test_config(),
            connector,
            Duration::from_millis(1),
            Duration::from_millis(1),
        );

        // Wait for attempt 1 to be in-flight, then request a retry before it fails.
        assert_eq!(entered.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
        client.retry();
        go_tx.send(()).unwrap();

        // Attempt 1 fails while is_crash_loop() is still true, then the loop
        // consumes shared.retry, resets the connector, and starts attempt 2.
        assert_eq!(entered.recv_timeout(Duration::from_secs(5)).unwrap(), 2);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_crash_loop = false;
        let mut saw_connecting_after_crash_loop = false;
        while !saw_connecting_after_crash_loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "never transitioned from CrashLoop to Connecting"
            );
            match events.recv_timeout(left) {
                Ok(Event::State(ConnState::CrashLoop { .. })) => saw_crash_loop = true,
                Ok(Event::State(ConnState::Connecting)) if saw_crash_loop => {
                    saw_connecting_after_crash_loop = true;
                }
                Ok(_) => {}
                Err(_) => panic!("timed out waiting for Connecting after CrashLoop"),
            }
        }

        drop(go_tx);
        drop(client);
    }

    #[test]
    fn ui_lock_retry_reconnects_when_lock_clears_within_window() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicBool;

        struct UiLockConnector {
            attempts: Arc<AtomicUsize>,
            window: Duration,
        }

        impl Connector for UiLockConnector {
            fn connect(&mut self) -> io::Result<IpcStream> {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                let (client, mut server) = UnixStream::pair()?;
                thread::spawn(move || {
                    let mut reader = BufReader::new(server.try_clone().unwrap());
                    let _ = wire::read::<ClientMsg>(&mut reader);
                    let reply = if n < 3 {
                        ServerMsg::Refused {
                            reason: Refusal::UiLocked {},
                        }
                    } else {
                        ServerMsg::Welcome {
                            protocol: chasm_protocol::PROTOCOL,
                            instance: chasm_model::InstanceId(crate::new_action_id().0),
                            build_id: "b".into(),
                            build_seq: 1,
                            projection_epoch: 1,
                            phase: DaemonPhase::Ready {},
                            store_id: "store-1".into(),
                        }
                    };
                    let _ = wire::write(&mut server, &reply);
                    let _ = server.flush();
                    // Keep the welcomed stream open until client drops it.
                    let _ = wire::read::<ClientMsg>(&mut reader);
                });
                Ok(client)
            }

            fn ui_lock_retry_window(&self) -> Option<Duration> {
                Some(self.window)
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = UiLockConnector {
            attempts: attempts.clone(),
            window: Duration::from_secs(2),
        };
        let (client, events) = Client::with_backoff(
            test_config(),
            connector,
            Duration::from_millis(10),
            Duration::from_millis(20),
        );
        let mut locked = 0;
        let saw_incompatible = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timed out waiting for Ready after UiLocked"
            );
            match events.recv_timeout(left).unwrap() {
                Event::State(ConnState::Incompatible(_)) => {
                    saw_incompatible.store(true, Ordering::SeqCst);
                }
                Event::State(ConnState::Ready) => break,
                Event::Locked => locked += 1,
                Event::ConnectFailed(error) => panic!("a lock is no failure: {error}"),
                _ => {}
            }
        }
        assert!(!saw_incompatible.load(Ordering::SeqCst));
        assert_eq!(locked, 2);
        assert!(attempts.load(Ordering::SeqCst) >= 3);
        drop(client);
    }

    #[test]
    fn ui_lock_retry_window_does_not_reset_on_transient_eof() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        struct AlternatingConnector {
            attempts: Arc<AtomicUsize>,
            window: Duration,
        }

        impl Connector for AlternatingConnector {
            fn connect(&mut self) -> io::Result<IpcStream> {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                let (client, mut server) = UnixStream::pair()?;
                thread::spawn(move || {
                    let mut reader = BufReader::new(server.try_clone().unwrap());
                    let _ = wire::read::<ClientMsg>(&mut reader);
                    if n.is_multiple_of(2) {
                        let _ = wire::write(
                            &mut server,
                            &ServerMsg::Refused {
                                reason: Refusal::UiLocked {},
                            },
                        );
                        let _ = server.flush();
                    }
                    // On odd attempts, close immediately (EOF / Served::NotWelcomed).
                });
                Ok(client)
            }

            fn ui_lock_retry_window(&self) -> Option<Duration> {
                Some(self.window)
            }
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = AlternatingConnector {
            attempts: attempts.clone(),
            window: Duration::from_millis(80),
        };
        let (client, events) = Client::with_backoff(
            test_config(),
            connector,
            Duration::from_millis(10),
            Duration::from_millis(20),
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "ui_lock window reset on transient EOF instead of expiring"
            );
            if matches!(
                events.recv_timeout(left).unwrap(),
                Event::State(ConnState::Incompatible(Incompatible::Refused(
                    Refusal::UiLocked {}
                )))
            ) {
                break;
            }
        }
        assert!(attempts.load(Ordering::SeqCst) >= 3);
        drop(client);
    }
}
