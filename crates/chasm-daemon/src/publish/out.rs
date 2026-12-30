//! A client connection's outbound side: its [`OutQueue`] behind a mutex,
//! and the writer thread that drains it onto the socket.
//!
//! Publishers (the global actor, session actors, request threads) only
//! push into the queue, which takes no I/O, so none of them ever waits for
//! a client. The writer pops, releases the lock, then encodes and writes.
//! A queue overflow, a write error or a closed peer closes the connection:
//! the socket is shut down both ways, which also ends its reader.

use chasm_core::ipc::IpcStream;
use std::io::BufReader;
use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chasm_protocol::queue::{
    EncodedGlobal, EncodedPage, EncodedSnapshot, Limits, OutFrame, OutQueue, Overflow, PopWire,
    Pushed,
};
use chasm_protocol::{
    Op, PageCursor, ResetReason, ServerMsg, SubId, TimelineRow, TopicSnapshot, wire,
};

/// Identifies a connection for the life of the process.
pub type ConnId = u64;

/// How long one frame may take to write before the peer counts as stuck.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub struct Conn {
    pub id: ConnId,
    limits: Limits,
    state: Mutex<OutState>,
    wake: Condvar,
    stream: IpcStream,
    /// Whether the app is at the other end, not a `Ctl` client.
    app: AtomicBool,
    /// Set for good once it is closed or closing.
    gone: Arc<AtomicBool>,
}

struct OutState {
    queue: OutQueue,
    closed: bool,
    /// Close once everything queued is written.
    close_when_drained: bool,
}

impl Conn {
    /// The reader, writer and [`Conn::close`] share one socket descriptor.
    pub fn new(stream: IpcStream, limits: Limits) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            limits,
            state: Mutex::new(OutState {
                queue: OutQueue::new(limits),
                closed: false,
                close_when_drained: false,
            }),
            wake: Condvar::new(),
            stream,
            app: AtomicBool::new(false),
            gone: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn reader(&self) -> BufReader<&IpcStream> {
        BufReader::new(&self.stream)
    }

    /// Marks the connection the app's.
    pub fn set_app(&self) {
        self.app.store(true, Ordering::Relaxed);
    }

    /// The command at the other end, by pid and start time; `None` for the
    /// app, and where the system doesn't say.
    pub(crate) fn caller(&self) -> Option<crate::removal::Caller> {
        if self.is_app() {
            return None;
        }
        let pid = chasm_core::ipc::peer_pid(&self.stream)?;
        Some((pid, chasm_run::sample::start_us(pid)?))
    }

    /// Whether the app is at the other end.
    pub fn is_app(&self) -> bool {
        self.app.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, OutState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the queue unless the connection is closed or closing,
    /// closing it if `f` overflows. Returns `None` once closed or closing.
    fn with<T>(&self, f: impl FnOnce(&mut OutQueue) -> Result<T, Overflow>) -> Option<T> {
        let mut st = self.lock();
        if st.closed || st.close_when_drained {
            return None;
        }
        match f(&mut st.queue) {
            Ok(t) => {
                self.wake.notify_all();
                Some(t)
            }
            Err(Overflow) => {
                self.close_locked(&mut st);
                None
            }
        }
    }

    pub fn subscribe(&self, sub: SubId, snapshot: TopicSnapshot) -> bool {
        let encoded = EncodedSnapshot::encode(&snapshot);
        self.subscribe_encoded(sub, encoded)
    }

    pub fn subscribe_encoded(&self, sub: SubId, snapshot: EncodedSnapshot) -> bool {
        self.with(|q| q.subscribe_encoded(sub, snapshot)).is_some()
    }

    /// Queues a further snapshot of `sub`; see [`OutQueue::push_snapshot`].
    pub fn push_snapshot(&self, sub: SubId, snapshot: TopicSnapshot) -> bool {
        let encoded = EncodedSnapshot::encode(&snapshot);
        self.push_snapshot_encoded(sub, encoded)
    }

    /// Queues a pre-encoded snapshot of `sub`, sharing the serialized bytes
    /// across subscribers without re-encoding under the queue mutex.
    pub fn push_snapshot_encoded(&self, sub: SubId, snapshot: EncodedSnapshot) -> bool {
        self.with(|q| q.push_snapshot_encoded(sub, snapshot))
            .is_some()
    }

    pub fn unsubscribe(&self, sub: SubId) {
        self.with(|q| {
            q.unsubscribe(sub);
            Ok(())
        });
    }

    /// Queues `ops`; see [`OutQueue::push_ops`]. `None` if the connection
    /// is closed. `snapshot` runs with the queue locked, and must not use
    /// this connection.
    pub fn push_ops(
        &self,
        sub: SubId,
        ops: Vec<Op>,
        snapshot: impl FnOnce() -> TopicSnapshot,
    ) -> Option<Pushed> {
        self.with(|q| q.push_ops(sub, ops, Instant::now(), snapshot))
    }

    pub fn push_page(&self, sub: SubId, rows: Vec<TimelineRow>, older: Option<PageCursor>) -> bool {
        let encoded = EncodedPage::encode(&rows, &older);
        self.with(|q| q.push_page_encoded(sub, encoded)).is_some()
    }

    pub fn reset(&self, sub: SubId, reason: ResetReason, snapshot: TopicSnapshot) -> bool {
        let encoded = EncodedSnapshot::encode(&snapshot);
        self.with(|q| q.reset_encoded(sub, reason, encoded))
            .is_some()
    }

    pub fn push_global(&self, msg: ServerMsg) -> bool {
        let encoded = EncodedGlobal::encode(&msg);
        self.push_global_encoded(encoded)
    }

    /// Queues a pre-encoded global message frame without re-encoding under
    /// the queue mutex.
    pub fn push_global_encoded(&self, msg: EncodedGlobal) -> bool {
        self.with(|q| q.push_global_encoded(msg)).is_some()
    }

    /// Whether the connection is closed or closing.
    pub fn is_closed(&self) -> bool {
        let st = self.lock();
        st.closed || st.close_when_drained
    }

    /// What is set once [`Self::is_closed`], for work that polls a flag to
    /// stop.
    pub fn gone(&self) -> &AtomicBool {
        &self.gone
    }

    /// A shared handle to [`Self::gone`], for work running on another thread.
    pub fn gone_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.gone)
    }

    /// Closes the connection now, dropping what is queued.
    pub fn close(&self) {
        let mut st = self.lock();
        self.close_locked(&mut st);
    }

    fn close_locked(&self, st: &mut OutState) {
        if !st.closed {
            st.closed = true;
            self.gone.store(true, Ordering::Release);
            st.queue = OutQueue::new(self.limits);
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        self.wake.notify_all();
    }

    /// Closes the connection once everything queued so far is written;
    /// nothing more is queued.
    pub fn close_when_drained(&self) {
        let mut st = self.lock();
        st.close_when_drained = true;
        self.gone.store(true, Ordering::Release);
        self.wake.notify_all();
    }

    /// Waits up to `timeout` for the connection to close.
    pub fn wait_closed(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut st = self.lock();
        while !st.closed {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = self
                .wake
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// The next message to write, waiting for one; `None` once closed.
    fn next(&self) -> Option<OutFrame> {
        let mut st = self.lock();
        loop {
            if st.closed {
                return None;
            }
            match st.queue.pop_wire(Instant::now()) {
                PopWire::Frame(frame) => return Some(frame),
                PopWire::WaitUntil(at) => {
                    let wait = at.saturating_duration_since(Instant::now());
                    st = self
                        .wake
                        .wait_timeout(st, wait)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                PopWire::Idle if st.close_when_drained => {
                    self.close_locked(&mut st);
                    return None;
                }
                PopWire::Idle => st = self.wake.wait(st).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// Writes queued messages until the connection closes.
    pub fn run_writer(&self) {
        let mut out = &self.stream;
        let _ = out.set_write_timeout(Some(WRITE_TIMEOUT));
        let mut frame = Vec::new();
        while let Some(msg) = self.next() {
            // One `write_all` of the whole frame: nothing to buffer.
            let written = wire::write_out_frame(&mut out, &mut frame, &msg).is_ok();
            if !written {
                break;
            }
            // Wakes `wait_closed` callers watching the queue drain.
            self.wake.notify_all();
        }
        self.close();
    }
}
