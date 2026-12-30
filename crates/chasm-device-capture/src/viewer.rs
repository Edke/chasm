//! The capture's side of one viewer: its connection and its surfaces.

use std::sync::Arc;

use dispatch2::DispatchQueue;

use crate::clock::now_ns;
use crate::geometry::Geometry;
use crate::gpu::{Canvas, Gpu, Layout, Size};
use crate::mach::{
    DeadNameSource, PortError, ReceiveRight, ReceiveSource, SendError, SendRight, send,
};
use crate::wire::{self, Message as _, ScreenState};

/// The pane shows one picture while its GPU work may still read the one
/// before; one waits to be taken and one is drawn into.
const SLOTS: usize = 4;
/// Two samples to a pixel: half of NV12's luma resolution is the screen's, so
/// chroma is as sharp as the screen.
const LUMA_SCALE: u32 = 2;
const LAYOUT: Layout = Layout::Nv12 {
    luma_scale: LUMA_SCALE,
};

/// Surfaces of one size that are drawn into in turn.
pub struct Pool {
    canvases: Vec<Arc<Canvas>>,
    size: Size,
}

impl Pool {
    pub fn new(gpu: &Gpu, layout: Layout, size: Size, slots: usize) -> Option<Self> {
        let canvases = (0..slots)
            .map(|_| gpu.canvas(layout, size).map(Arc::new))
            .collect::<Option<_>>()?;
        Some(Self { canvases, size })
    }

    pub fn size(&self) -> Size {
        self.size
    }

    /// A canvas no one uses.
    pub fn free(&self) -> Option<(usize, Arc<Canvas>)> {
        let mut canvases = self.canvases.iter().enumerate();
        let (index, canvas) = canvases.find(|(_, canvas)| !canvas.in_use())?;
        Some((index, canvas.clone()))
    }
}

pub struct Viewer {
    pub id: u64,
    pub visible: bool,
    /// The change of the screen it was last sent, so that the newest is owed
    /// to it until it has it.
    pub shown: u64,
    to: DeadNameSource,
    from: ReceiveSource,
    pool: Option<Pool>,
    /// Whether the viewer has the rights to the pool's surfaces.
    pool_sent: bool,
    generation: u32,
    seq: u64,
    unacknowledged: bool,
}

impl Viewer {
    /// Answers a hello. `spoke` is called when the viewer has said something
    /// and `gone` when it has left.
    pub fn welcome(
        id: u64,
        hello: &wire::Hello,
        to: SendRight,
        queue: &DispatchQueue,
        spoke: impl Fn() + Send + 'static,
        gone: impl Fn() + Send + 'static,
    ) -> Result<Self, WelcomeError> {
        let own = ReceiveRight::new()?;
        let welcome = wire::Welcome {
            protocol: wire::PROTOCOL,
            reserved: 0,
            features: hello.features & wire::FEATURES,
        };
        send(
            &to,
            wire::Welcome::ID,
            &[own.send_right()?],
            &welcome.encode(),
        )?;
        Ok(Self {
            id,
            visible: hello.visible != 0,
            shown: 0,
            to: DeadNameSource::new(to, queue, gone),
            from: ReceiveSource::new(own, queue, spoke),
            pool: None,
            pool_sent: false,
            generation: 0,
            seq: 0,
            unacknowledged: false,
        })
    }

    /// Takes in what the viewer has said. True if it is ready for another
    /// picture.
    pub fn read(&mut self) -> bool {
        let mut acknowledged = false;
        while let Some(message) = crate::mach::receive(self.from.port()) {
            match message.id {
                wire::Ack::ID => {
                    let ack = wire::Ack::decode(&message.payload);
                    if ack.is_some_and(|ack| ack.seq == self.seq) {
                        self.unacknowledged = false;
                        acknowledged = true;
                    }
                }
                wire::Visible::ID => {
                    if let Some(said) = wire::Visible::decode(&message.payload) {
                        self.visible = said.visible != 0;
                        if !self.visible {
                            self.drop_pool();
                        }
                    }
                }
                _ => {}
            }
        }
        acknowledged
    }

    /// Whether a picture drawn now would be taken.
    pub fn is_ready(&self) -> bool {
        self.visible && !self.unacknowledged
    }

    /// A surface to draw a picture of `size` into, from a pool of that size.
    pub fn canvas(&mut self, gpu: &Gpu, size: Size) -> Option<(usize, Arc<Canvas>)> {
        if self.pool.as_ref().is_none_or(|pool| pool.size() != size) {
            self.pool = Pool::new(gpu, LAYOUT, size, SLOTS);
            self.pool_sent = false;
            self.generation += 1;
        }
        self.pool.as_ref()?.free()
    }

    /// Frees the surfaces. The viewer's own rights keep what it shows.
    pub fn drop_pool(&mut self) {
        self.pool = None;
        self.pool_sent = false;
    }

    pub fn send_state(&self, state: ScreenState) -> Result<(), SendError> {
        self.send(&wire::Status {
            state: state.code(),
        })
    }

    /// Hands over the picture drawn into `slot`.
    pub fn send_frame(
        &mut self,
        slot: usize,
        geometry: &Geometry,
        captured_ns: u64,
    ) -> Result<(), SendError> {
        self.send_pool()?;
        self.seq += 1;
        self.send(&wire::Frame {
            generation: self.generation,
            slot: slot as u32,
            seq: self.seq,
            captured_ns,
            sent_ns: now_ns(),
            orientation: geometry.orientation.raw(),
            screen: geometry.screen,
        })?;
        self.unacknowledged = true;
        Ok(())
    }

    fn send_pool(&mut self) -> Result<(), SendError> {
        let Some(pool) = self.pool.as_ref().filter(|_| !self.pool_sent) else {
            return Ok(());
        };
        let rights: Vec<SendRight> = pool
            .canvases
            .iter()
            // SAFETY: a new right, which is this caller's to release.
            .filter_map(|c| unsafe { SendRight::from_raw(c.surface.create_mach_port()) })
            .collect();
        let message = wire::Pool {
            generation: self.generation,
            slots: rights.len() as u32,
            format: wire::NV12,
            luma_scale: LUMA_SCALE,
            width: pool.size.0,
            height: pool.size.1,
        };
        send(self.to.port(), wire::Pool::ID, &rights, &message.encode())?;
        self.pool_sent = true;
        Ok(())
    }

    fn send<M: wire::Message>(&self, message: &M) -> Result<(), SendError> {
        send(self.to.port(), M::ID, &[], &message.encode())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WelcomeError {
    #[error(transparent)]
    Port(#[from] PortError),
    #[error(transparent)]
    Send(#[from] SendError),
}

/// Tells a viewer why it isn't served. It may be gone already.
pub fn refuse(to: &SendRight, reason: u32) {
    let refused = wire::Refused {
        protocol: wire::PROTOCOL,
        reason,
    };
    let _ = send(to, wire::Refused::ID, &[], &refused.encode());
}
