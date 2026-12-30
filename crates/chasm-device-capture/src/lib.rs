//! Pictures of an iOS Simulator's screen: shared with other processes without
//! copying, recorded, and taken as stills.
//!
//! A [`Capture`] runs in the process that owns a device. It follows the
//! simulator's framebuffer, draws each change into upright shared surfaces on
//! the GPU, and offers them under a Mach service name. A [`FrameClient`] in
//! the app looks the name up and gets the newest [`Frame`] as a CoreVideo
//! pixel buffer. Either may be restarted at any time, and the two may be of
//! different builds; `wire` has the rules.
//!
//! Work is done only for pictures someone takes. A hidden viewer, an idle
//! screen and a viewer that has stopped drawing cost next to nothing.
//!
//! # Time
//!
//! All times are nanoseconds on the capture clock ([`now_ns`]), macOS's
//! continuous clock, which counts sleep and is the same in every process
//! until the Mac restarts. A recording's files say how their own time maps to
//! it ([`FileClock`]).
//!
//! On other systems there are only the plain types: geometry, states and the
//! recording's configuration and events.

// The parts without Apple's API are built everywhere for their tests.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod external;
mod geometry;
mod lit;
mod motion;
mod nv12;
mod outline;
mod pace;
mod record;
mod wire;

#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod client;
#[cfg(target_os = "macos")]
mod clock;
#[cfg(target_os = "macos")]
mod export;
#[cfg(target_os = "macos")]
mod fit;
#[cfg(target_os = "macos")]
mod glass;
#[cfg(target_os = "macos")]
mod gpu;
#[cfg(target_os = "macos")]
mod mach;
#[cfg(target_os = "macos")]
mod mask;
#[cfg(target_os = "macos")]
mod peer;
#[cfg(target_os = "macos")]
mod picture;
#[cfg(target_os = "macos")]
mod playback;
#[cfg(target_os = "macos")]
mod simulator;
#[cfg(target_os = "macos")]
mod still;
#[cfg(target_os = "macos")]
mod viewer;

pub use external::{ExternalFrame, PixelFormat};
pub use geometry::{Geometry, Orientation};
pub use outline::Outline;
pub use record::{Entry, FileClock, Index, RecordingConfig, RecordingEvent, StopReason};
pub use wire::{PROTOCOL, ScreenState};

#[cfg(target_os = "macos")]
pub use capture::{Capture, CaptureConfig, CaptureError, CaptureEvent, Ending, FrameSink};
#[cfg(target_os = "macos")]
pub use client::{ClientState, Frame, FrameClient, Pictures, Refusal};
#[cfg(target_os = "macos")]
pub use clock::now_ns;
#[cfg(target_os = "macos")]
pub use export::{ExportError, Part, export};
#[cfg(target_os = "macos")]
pub use fit::Fitter;
#[cfg(target_os = "macos")]
pub use glass::Glass;
#[cfg(target_os = "macos")]
pub use mach::PortError;
#[cfg(target_os = "macos")]
pub use mask::{outline, screen};
#[cfg(target_os = "macos")]
pub use picture::Picture;
#[cfg(target_os = "macos")]
pub use playback::{Past, Player};
#[cfg(target_os = "macos")]
pub use record::probe_recording;
#[cfg(target_os = "macos")]
pub use simulator::Missing;
#[cfg(target_os = "macos")]
pub use still::{Still, StillError};
