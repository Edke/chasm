//! The app's side: pictures of a capture in another process.

use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained, DispatchTime};
use objc2::rc::autoreleasepool;
use objc2_core_foundation::CFRetained;
use objc2_io_surface::IOSurfaceRef;

use crate::clock::now_ns;
use crate::geometry::Orientation;
use crate::gpu::wrap;
use crate::mach::{
    DeadNameSource, PortError, ReceiveRight, ReceiveSource, Received, SendError, SendRight,
    receive, send,
};
use crate::peer;
use crate::picture::Picture;
use crate::wire::{self, Message as _, ScreenState};

/// How often to look for a service that isn't there: soon at first, since a
/// restarted capture is back within a moment, then rarely.
const RETRY_FIRST: Duration = Duration::from_millis(100);
const RETRY_LAST: Duration = Duration::from_secs(2);

/// The newest picture of the screen.
#[derive(Clone, Debug)]
pub struct Frame {
    /// Its luma may be `luma_scale` times the size below. The memory is
    /// shared with the capture, which leaves it alone until every reference
    /// is gone. Holding more than two frames holds it up.
    pub picture: Picture,
    /// The picture's size in the device's screen pixels.
    pub width: u32,
    pub height: u32,
    pub luma_scale: u32,
    /// How the device's interface was turned.
    pub orientation: Orientation,
    /// Which screen it is; see [`crate::Geometry::screen`].
    pub screen: u32,
    /// Counts the pictures of one connection.
    pub seq: u64,
    /// When the screen changed and when the picture arrived, on the capture
    /// clock.
    pub captured_ns: u64,
    pub received_ns: u64,
}

impl Frame {
    /// The pixels of an area, as [`Picture::rgb`] gives them.
    pub fn rgb(&self, area: [u32; 4]) -> Option<Vec<u8>> {
        self.picture.rgb(area, self.luma_scale)
    }
}

/// How a client's connection is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientState {
    /// The service isn't there, or hasn't answered yet. The client keeps
    /// trying.
    Connecting,
    Connected(ScreenState),
    /// The service won't serve this client, or isn't to be trusted. The
    /// client tries again only with [`FrameClient::set_service`].
    Refused(Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the capture speaks protocol {0}, which this build doesn't")]
    Protocol(u32),
    #[error("the capture and this program aren't signed alike")]
    Peer,
    #[error("the capture has all the viewers it takes")]
    Full,
    #[error("the capture sends pictures this build can't show")]
    PixelFormat,
    #[error("the capture gave a reason this build doesn't know ({0})")]
    Unknown(u32),
}

/// A viewer of one device, which finds its way back when the capture
/// restarts.
///
/// The last picture stays valid through all of it, so a view can go on
/// showing it.
pub struct FrameClient {
    shared: Arc<Shared>,
}

/// A client, to its own callback.
pub struct Pictures<'a>(&'a Shared);

impl Pictures<'_> {
    /// As [`FrameClient::take`].
    pub fn take(&self) -> Option<Frame> {
        self.0.with(Client::take)
    }

    /// As [`FrameClient::state`].
    pub fn state(&self) -> ClientState {
        self.0.with(|client| client.state)
    }
}

struct Shared {
    changed: Box<dyn Fn(&Pictures) + Send + Sync>,
    client: Mutex<Client>,
}

struct Client {
    me: Weak<Shared>,
    queue: DispatchRetained<DispatchQueue>,
    service: String,
    visible: bool,
    state: ClientState,
    connection: Option<Connection>,
    /// Counts connections, so that nothing of an old one is taken for the
    /// current one's.
    attempt: u64,
    retry: Duration,
    /// A picture no one has taken, and the pool it is acknowledged for.
    frame: Option<(Frame, u32)>,
}

// SAFETY: IOSurfaces may be used from any thread; the rest are Mach rights and
// dispatch sources.
unsafe impl Send for Client {}

struct Connection {
    inbox: ReceiveSource,
    _service: DeadNameSource,
    /// Where to answer, once welcomed.
    outbox: Option<SendRight>,
    pool: Option<(wire::Pool, Vec<CFRetained<IOSurfaceRef>>)>,
}

impl FrameClient {
    /// Connects to the capture that offers `service`, now or once it appears.
    /// `changed` is called on a thread of the client's when there is a new
    /// frame or state, with what it may take a frame from there and then.
    pub fn connect(
        service: &str,
        visible: bool,
        changed: impl Fn(&Pictures) + Send + Sync + 'static,
    ) -> Self {
        // Pictures are awaited by a person's eyes.
        let attributes = DispatchQueueAttr::with_qos_class(None, DispatchQoS::UserInteractive, 0);
        let queue = DispatchQueue::new("chasm.device-frames", Some(&attributes));
        let shared = Arc::new_cyclic(|me| Shared {
            changed: Box::new(changed),
            client: Mutex::new(Client {
                me: me.clone(),
                queue: queue.clone(),
                service: service.to_owned(),
                visible,
                state: ClientState::Connecting,
                connection: None,
                attempt: 0,
                retry: RETRY_FIRST,
                frame: None,
            }),
        });
        // Not here: `changed` may want a lock its caller holds.
        let first = Arc::downgrade(&shared);
        queue.exec_async(move || {
            if let Some(shared) = first.upgrade() {
                shared.run(Client::reconnect);
            }
        });
        Self { shared }
    }

    /// The newest frame, if it wasn't taken yet. The capture draws the next
    /// one only then, so a view that isn't drawing costs nothing.
    pub fn take(&self) -> Option<Frame> {
        self.shared.with(Client::take)
    }

    pub fn state(&self) -> ClientState {
        self.shared.with(|client| client.state)
    }

    /// Whether the pictures can be seen. While no viewer's can, the capture
    /// doesn't follow the screen at all.
    pub fn set_visible(&self, visible: bool) {
        self.shared.with(|client| client.set_visible(visible));
    }

    #[cfg(test)]
    pub(crate) fn has_pool(&self) -> bool {
        self.shared
            .with(|client| client.connection.as_ref().is_some_and(|c| c.pool.is_some()))
    }

    /// Goes over to another service, as when a new shim has the device.
    pub fn set_service(&self, service: &str) {
        self.shared.with(|client| {
            service.clone_into(&mut client.service);
            client.retry = RETRY_FIRST;
            client.disconnect();
            client.state = ClientState::Connecting;
            client.reconnect_after(Duration::ZERO);
        });
    }
}

impl Drop for FrameClient {
    fn drop(&mut self) {
        self.shared.with(|client| {
            client.disconnect();
            client.frame = None;
        });
    }
}

impl Shared {
    fn with<T>(&self, work: impl FnOnce(&mut Client) -> T) -> T {
        autoreleasepool(|_| work(&mut self.client.lock().unwrap_or_else(PoisonError::into_inner)))
    }

    /// Runs `work`, which says whether there is something to tell the owner.
    fn run(&self, work: impl FnOnce(&mut Client) -> bool) {
        if self.with(work) {
            (self.changed)(&Pictures(self));
        }
    }
}

impl Client {
    /// A callback that runs `work` for as long as this connection lasts.
    fn during(
        &self,
        work: impl Fn(&mut Self) -> bool + Send + 'static,
    ) -> impl Fn() + Send + 'static {
        let (me, attempt) = (self.me.clone(), self.attempt);
        move || {
            if let Some(shared) = me.upgrade() {
                shared.run(|client| client.attempt == attempt && work(client));
            }
        }
    }

    fn set_state(&mut self, state: ClientState) -> bool {
        std::mem::replace(&mut self.state, state) != state
    }

    fn disconnect(&mut self) {
        self.connection = None;
        self.attempt += 1;
    }

    fn reconnect_after(&self, delay: Duration) {
        let again = self.during(Self::reconnect);
        let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
        // Only a time too far ahead to represent is refused.
        let _ = self.queue.after(when, again);
    }

    /// The capture is gone or never was there.
    fn lost(&mut self) -> bool {
        self.disconnect();
        self.reconnect_after(self.retry);
        self.retry = (self.retry * 2).min(RETRY_LAST);
        self.set_state(ClientState::Connecting)
    }

    fn refused(&mut self, refusal: Refusal) -> bool {
        self.disconnect();
        self.set_state(ClientState::Refused(refusal))
    }

    fn reconnect(&mut self) -> bool {
        self.disconnect();
        match self.greet() {
            Ok(connection) => {
                self.connection = Some(connection);
                false
            }
            Err(_) => self.lost(),
        }
    }

    fn greet(&self) -> Result<Connection, GreetError> {
        let service = SendRight::look_up(&self.service)?;
        let inbox = ReceiveRight::new()?;
        let hello = wire::Hello {
            protocol: wire::PROTOCOL,
            visible: u32::from(self.visible),
            features: wire::FEATURES,
        };
        send(
            &service,
            wire::Hello::ID,
            &[inbox.send_right()?],
            &hello.encode(),
        )?;
        Ok(Connection {
            inbox: ReceiveSource::new(inbox, &self.queue, self.during(Self::read)),
            _service: DeadNameSource::new(service, &self.queue, self.during(Self::lost)),
            outbox: None,
            pool: None,
        })
    }

    fn read(&mut self) -> bool {
        let mut news = false;
        while let Some(connection) = &self.connection
            && let Some(message) = receive(connection.inbox.port())
        {
            news |= self.message(message);
        }
        news
    }

    fn message(&mut self, mut message: Received) -> bool {
        // The capture's port was given only to the service, so whoever
        // answers was given it there; that one has to be ours too.
        if peer::check(&message.sender).is_err() {
            return self.refused(Refusal::Peer);
        }
        let payload = &message.payload;
        let Some(connection) = &mut self.connection else {
            return false;
        };
        match message.id {
            wire::Refused::ID => {
                let Some(refused) = wire::Refused::decode(payload) else {
                    return false;
                };
                self.refused(match refused.reason {
                    wire::REFUSED_PROTOCOL => Refusal::Protocol(refused.protocol),
                    wire::REFUSED_PEER => Refusal::Peer,
                    wire::REFUSED_FULL => Refusal::Full,
                    other => Refusal::Unknown(other),
                })
            }
            wire::Welcome::ID => {
                connection.outbox = message.ports.pop();
                self.retry = RETRY_FIRST;
                // It may have changed since the hello.
                let visible = self.visible;
                self.say(&wire::Visible {
                    visible: u32::from(visible),
                });
                false
            }
            wire::Status::ID => wire::Status::decode(payload).is_some_and(|status| {
                self.set_state(ClientState::Connected(ScreenState::from_code(status.state)))
            }),
            wire::Pool::ID => {
                let Some(pool) = wire::Pool::decode(payload) else {
                    return false;
                };
                if pool.format != wire::NV12 {
                    return self.refused(Refusal::PixelFormat);
                }
                if !self.visible {
                    return false;
                }
                let surfaces = message
                    .ports
                    .iter()
                    .filter_map(|port| IOSurfaceRef::lookup_from_mach_port(port.raw()))
                    .collect();
                connection.pool = Some((pool, surfaces));
                false
            }
            wire::Frame::ID => {
                let Some(said) = wire::Frame::decode(payload) else {
                    return false;
                };
                let frame = connection
                    .pool
                    .as_ref()
                    .filter(|(pool, _)| pool.generation == said.generation)
                    .and_then(|(pool, surfaces)| frame(&said, pool, surfaces));
                match frame {
                    Some(frame) => {
                        self.frame = Some((frame, said.generation));
                        true
                    }
                    None => {
                        // Not to be waited for.
                        self.acknowledge(said.generation, said.seq);
                        false
                    }
                }
            }
            _ => false,
        }
    }

    fn take(&mut self) -> Option<Frame> {
        let (frame, generation) = self.frame.take()?;
        self.acknowledge(generation, frame.seq);
        Some(frame)
    }

    fn set_visible(&mut self, visible: bool) {
        if std::mem::replace(&mut self.visible, visible) != visible {
            if !visible {
                if let Some((frame, generation)) = self.frame.take() {
                    self.acknowledge(generation, frame.seq);
                }
                if let Some(connection) = &mut self.connection {
                    connection.pool = None;
                }
            }
            self.say(&wire::Visible {
                visible: u32::from(visible),
            });
        }
    }

    fn acknowledge(&self, generation: u32, seq: u64) {
        self.say(&wire::Ack {
            generation,
            reserved: 0,
            seq,
        });
    }

    /// A capture that can't be told anything is gone, which the connection's
    /// source notices.
    fn say<M: wire::Message>(&self, message: &M) {
        if let Some(outbox) = self.connection.as_ref().and_then(|c| c.outbox.as_ref()) {
            let _ = send(outbox, M::ID, &[], &message.encode());
        }
    }
}

fn frame(
    said: &wire::Frame,
    pool: &wire::Pool,
    surfaces: &[CFRetained<IOSurfaceRef>],
) -> Option<Frame> {
    Some(Frame {
        picture: Picture::new(wrap(surfaces.get(said.slot as usize)?)?),
        width: pool.width,
        height: pool.height,
        luma_scale: pool.luma_scale,
        orientation: Orientation::from_raw(said.orientation),
        screen: said.screen,
        seq: said.seq,
        captured_ns: said.captured_ns,
        received_ns: now_ns(),
    })
}

#[derive(Debug, thiserror::Error)]
enum GreetError {
    #[error(transparent)]
    Port(#[from] PortError),
    #[error(transparent)]
    Send(#[from] SendError),
}
