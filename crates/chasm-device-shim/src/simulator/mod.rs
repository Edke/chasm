//! The backend for iOS simulators, over `chasm-device-capture` and
//! `chasm-device-input`.
//!
//! - `device`: the [`Backend`](crate::Backend) and how input reaches the
//!   simulator;
//! - `acting`: how an action does;
//! - `watch`: looks at the interface for the [guard](crate::guard), and records
//!   the screen while it may;
//! - `supervise`: what the device is, through starts, stops and losses;
//! - `logs`, `output` and `crashes`: what apps leave behind;
//! - `tethered`: processes that end with the shim;
//! - `convert`: between those crates' terms and the protocol's.

// The parts without Apple's API are built everywhere for their tests.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod convert;
#[cfg(unix)]
mod crashes;
mod logs;
#[cfg(unix)]
mod output;
#[cfg(unix)]
mod tethered;

#[cfg(target_os = "macos")]
mod acting;
#[cfg(target_os = "macos")]
mod device;
#[cfg(target_os = "macos")]
mod supervise;
#[cfg(target_os = "macos")]
mod watch;

#[cfg(target_os = "macos")]
pub use device::SimulatorDevice;
