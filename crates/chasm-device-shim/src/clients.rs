//! What each connection still has to be told.
//!
//! Answers wait in a bounded queue. The state isn't queued: a connection
//! gets the current one when it is ready for it, so a slow client skips
//! states. The journal isn't queued either: each connection reads it from
//! the files at its own pace. A client that doesn't read costs the shim its
//! queue at most, and is cut off when that is full.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::net::Shutdown;
use std::path::Path;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use chasm_core::ipc::IpcStream;
use chasm_device_protocol::journal::{Cursor, EndReason, JournalReader, Kinds};
use chasm_device_protocol::{DeviceState, Event, Features, FrameService, Refusal, write_gated};

use crate::clock::lock;
use crate::journal::Position;

/// Answers a connection may have waiting, and their size.
const MAX_QUEUED: usize = 4096;
const MAX_QUEUED_BYTES: usize = 16 << 20;
/// About how much of the journal one message carries.
const CHUNK_BYTES: usize = 256 << 10;

pub(crate) struct Clients {
    inner: Mutex<Inner>,
    /// Signalled on every change to `inner`.
    changed: Condvar,
}

struct Inner {
    state: DeviceState,
    frames: Option<FrameService>,
    clients: BTreeMap<u64, Client>,
    ended: Option<EndReason>,
}

struct Client {
    socket: IpcStream,
    features: Features,
    queue: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    welcomed: bool,
    state_changed: bool,
    frames_changed: bool,
    /// Where to start following the journal, until its writer takes it.
    tail: Option<(Cursor, Kinds)>,
    journal_grew: bool,
    shows: bool,
    /// Send what is queued, then close.
    closing: bool,
}

enum Next {
    Bytes(Vec<u8>),
    Event(Box<Event>),
    Follow(Cursor, Kinds),
    ReadOn,
}

impl Clients {
    pub fn new(at: &Position, locked: bool) -> Self {
        let mut state = DeviceState {
            control: at.control.clone(),
            paused: at.paused,
            locked,
            ..DeviceState::default()
        };
        state.set_device(&at.device);
        Self {
            inner: Mutex::new(Inner {
                state,
                frames: None,
                clients: BTreeMap::new(),
                ended: None,
            }),
            changed: Condvar::new(),
        }
    }

    /// Adds a connection. `welcome` makes its first message from the state,
    /// of which it then gets every change.
    pub fn add(
        &self,
        id: u64,
        socket: IpcStream,
        features: Features,
        welcome: impl FnOnce(DeviceState) -> Event,
    ) {
        let mut inner = lock(&self.inner);
        let mut client = Client {
            socket,
            features,
            queue: VecDeque::new(),
            queued_bytes: 0,
            welcomed: false,
            state_changed: false,
            frames_changed: features.contains(Features::FRAMES),
            tail: None,
            journal_grew: false,
            shows: false,
            closing: false,
        };
        client.push(&welcome(inner.state.clone()));
        inner.clients.insert(id, client);
        self.changed.notify_all();
    }

    pub fn remove(&self, id: u64) {
        if let Some(client) = lock(&self.inner).clients.remove(&id) {
            let _ = client.socket.shutdown(Shutdown::Both);
        }
        self.changed.notify_all();
    }

    pub fn send(&self, id: u64, event: &Event) {
        if let Some(client) = lock(&self.inner).clients.get_mut(&id) {
            client.push(event);
        }
        self.changed.notify_all();
    }

    /// Tells `id` why, and closes it.
    pub fn close(&self, id: u64, event: &Event) {
        if let Some(client) = lock(&self.inner).clients.get_mut(&id) {
            client.push(event);
            client.closing = true;
        }
        self.changed.notify_all();
    }

    /// Waits until `id` has read most of what waits for it. Whether it is
    /// still there.
    pub fn wait_room(&self, id: u64) -> bool {
        let inner = self
            .changed
            .wait_while(lock(&self.inner), |inner| {
                inner
                    .clients
                    .get(&id)
                    .is_some_and(|c| c.queued_bytes > MAX_QUEUED_BYTES / 4)
            })
            .unwrap_or_else(PoisonError::into_inner);
        inner.clients.contains_key(&id)
    }

    pub fn update(&self, change: impl FnOnce(&mut DeviceState)) {
        let mut inner = lock(&self.inner);
        let before = inner.state.clone();
        change(&mut inner.state);
        if inner.state != before {
            inner
                .clients
                .values_mut()
                .for_each(|c| c.state_changed = true);
            self.changed.notify_all();
        }
    }

    pub fn set_frames(&self, frames: Option<FrameService>) {
        let mut inner = lock(&self.inner);
        inner.frames = frames;
        for client in inner.clients.values_mut() {
            client.frames_changed = client.features.contains(Features::FRAMES);
        }
        self.changed.notify_all();
    }

    pub fn journal_grew(&self) {
        let mut inner = lock(&self.inner);
        inner
            .clients
            .values_mut()
            .for_each(|c| c.journal_grew = true);
        self.changed.notify_all();
    }

    pub fn follow(&self, id: u64, from: Cursor, kinds: Kinds) {
        if let Some(client) = lock(&self.inner).clients.get_mut(&id) {
            client.tail = Some((from, kinds));
        }
        self.changed.notify_all();
    }

    pub fn show(&self, id: u64, visible: bool) {
        if let Some(client) = lock(&self.inner).clients.get_mut(&id) {
            client.shows = visible;
        }
    }

    pub fn watched(&self) -> bool {
        lock(&self.inner).clients.values().any(|c| c.shows)
    }

    /// The run is over: wakes [`Self::wait_ended`].
    pub fn ending(&self, reason: EndReason) {
        lock(&self.inner).ended = Some(reason);
        self.changed.notify_all();
    }

    pub fn wait_ended(&self) -> EndReason {
        let inner = self
            .changed
            .wait_while(lock(&self.inner), |inner| inner.ended.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        inner.ended.expect("waited for it")
    }

    /// Tells every connection that the run ended, and gives them `grace` to
    /// take what waits for them.
    pub fn finish(&self, reason: EndReason, grace: Duration) {
        let mut inner = lock(&self.inner);
        for client in inner.clients.values_mut() {
            client.push(&Event::Ended { reason });
            client.closing = true;
        }
        self.changed.notify_all();
        let _ = self
            .changed
            .wait_timeout_while(inner, grace, |inner| !inner.clients.is_empty());
    }

    /// Writes to connection `id` until it closes.
    pub fn serve(&self, id: u64, mut socket: IpcStream, journal: &Path) {
        let mut tail: Option<(JournalReader, Kinds)> = None;
        while let Some((features, next)) = self.next(id, tail.is_some()) {
            let event = match next {
                Next::Bytes(bytes) => {
                    if socket.write_all(&bytes).is_err() {
                        return;
                    }
                    self.wrote(id, bytes.len());
                    continue;
                }
                Next::Event(event) => event,
                Next::Follow(from, kinds) => match JournalReader::open(journal, from) {
                    Ok(reader) => {
                        tail = Some((reader, kinds));
                        continue;
                    }
                    Err(e) => cannot_read(&e),
                },
                Next::ReadOn => {
                    let Some((reader, kinds)) = &mut tail else {
                        continue;
                    };
                    match reader.read(*kinds, CHUNK_BYTES) {
                        Ok(chunk) => {
                            if !chunk.end {
                                self.more(id);
                            }
                            if chunk.frames.is_empty() && chunk.gap.is_none() {
                                continue;
                            }
                            Box::new(Event::Tailed(chunk))
                        }
                        Err(e) => {
                            tail = None;
                            cannot_read(&e)
                        }
                    }
                }
            };
            if let Err(e) = write_gated(&mut socket, features, &*event) {
                if e.is_fatal() {
                    return;
                }
                log!("cannot tell connection {id}: {e}");
            }
        }
    }

    fn more(&self, id: u64) {
        if let Some(client) = lock(&self.inner).clients.get_mut(&id) {
            client.journal_grew = true;
        }
    }

    fn wrote(&self, id: u64, len: usize) {
        if let Some(client) = lock(&self.inner).clients.get_mut(&id) {
            client.queued_bytes = client.queued_bytes.saturating_sub(len);
        }
        self.changed.notify_all();
    }

    /// Waits for what to send `id` next. `None` once it is to be closed.
    fn next(&self, id: u64, following: bool) -> Option<(Features, Next)> {
        let mut inner = lock(&self.inner);
        loop {
            let Inner {
                state,
                frames,
                clients,
                ..
            } = &mut *inner;
            let client = clients.get_mut(&id)?;
            // `Welcome` is always first. After it, a pending state change goes
            // before queued answers so a caller reading state on `ActDone`
            // sees what the action changed. `Ended` is queued last and the
            // journal ends just before it, so a closing connection gets the
            // rest of the journal first.
            let next = if !client.welcomed
                && let Some(bytes) = client.queue.pop_front()
            {
                client.welcomed = true;
                Some(Next::Bytes(bytes))
            } else if let Some((from, kinds)) = client.tail.take() {
                client.journal_grew = true;
                Some(Next::Follow(from, kinds))
            } else if client.closing && following && std::mem::take(&mut client.journal_grew) {
                Some(Next::ReadOn)
            } else if !client.closing && std::mem::take(&mut client.state_changed) {
                Some(Next::Event(Box::new(Event::State(Box::new(state.clone())))))
            } else if let Some(bytes) = client.queue.pop_front() {
                Some(Next::Bytes(bytes))
            } else if client.closing {
                return None;
            } else if std::mem::take(&mut client.frames_changed) {
                let service = frames.clone();
                Some(Next::Event(Box::new(Event::Frames { service })))
            } else if following && std::mem::take(&mut client.journal_grew) {
                Some(Next::ReadOn)
            } else {
                None
            };
            if let Some(next) = next {
                return Some((client.features, next));
            }
            inner = self
                .changed
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn cannot_read(e: &std::io::Error) -> Box<Event> {
    Box::new(Event::Refused {
        reason: Refusal::Unavailable,
        request: None,
        detail: format!("cannot read the journal: {e}"),
    })
}

impl Client {
    fn push(&mut self, event: &Event) {
        if self.closing {
            return;
        }
        let mut bytes = Vec::new();
        if let Err(e) = write_gated(&mut bytes, self.features, event) {
            log!("cannot send a message: {e}");
            return;
        }
        self.queued_bytes += bytes.len();
        self.queue.push_back(bytes);
        if self.queue.len() > MAX_QUEUED || self.queued_bytes > MAX_QUEUED_BYTES {
            log!("a connection fell behind; closing it");
            self.closing = true;
            self.queue.clear();
            // Ends a write that is stuck, and the connection's reader.
            let _ = self.socket.shutdown(Shutdown::Both);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Cursor as IoCursor;

    use chasm_device_protocol::{ActionResult, Welcome, read_msg};

    use super::*;

    fn decode(next: Next) -> Event {
        match next {
            Next::Bytes(bytes) => read_msg(&mut IoCursor::new(bytes))
                .unwrap()
                .expect("a message"),
            Next::Event(event) => *event,
            Next::Follow(..) | Next::ReadOn => panic!("unexpected journal step"),
        }
    }

    #[test]
    fn state_precedes_queued_answers_after_welcome() {
        let clients = Clients::new(&Position::default(), false);
        let (a, _b) = IpcStream::pair().unwrap();
        clients.add(1, a, Features::EMPTY, |state| {
            Event::Welcome(Box::new(Welcome {
                protocol: chasm_device_protocol::PROTOCOL,
                build_id: "test".into(),
                device_id: "dev".into(),
                run_id: "run".into(),
                instance: 1,
                features: Features::EMPTY,
                next_seq: 0,
                state,
            }))
        });
        clients.update(|state| state.acting = true);
        clients.send(
            1,
            &Event::ActDone {
                id: 7,
                result: Box::new(ActionResult::stopped(
                    chasm_device_protocol::Stop::Settled,
                    chasm_device_protocol::Delivered::All,
                )),
            },
        );

        let first = decode(clients.next(1, false).unwrap().1);
        let second = decode(clients.next(1, false).unwrap().1);
        let third = decode(clients.next(1, false).unwrap().1);
        assert!(matches!(first, Event::Welcome(_)), "got {first:?}");
        assert!(
            matches!(second, Event::State(ref s) if s.acting),
            "got {second:?}"
        );
        assert!(
            matches!(third, Event::ActDone { id: 7, .. }),
            "got {third:?}"
        );
    }
}
