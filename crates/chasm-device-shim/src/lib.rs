//! `chasm-device-shim`: the long-lived process that owns one device.
//!
//! One shim runs per device in use. It shows the device to viewers, takes
//! input for it from the user and from agents, and records all that happens
//! on it. It outlives chasmd and the app, as an agent's `chasm-shim` does
//! and by the same means (`chasm_run::host`, the run's lock, epochs). It is
//! a program of its own so that the private frameworks a device needs are
//! never loaded into an agent's shim.
//!
//! The protocol, the run's directory and the journal's layout are in
//! `chasm_device_protocol`. This crate has:
//!
//! - [`Backend`], what a kind of device provides, and [`fake`], one that
//!   follows a script;
//! - `shim`, the gate every input passes and the one action in progress;
//! - `journal`, the only writer of the journal, which keeps secrets out;
//! - `secrets`, those that were entered, to find them where an app shows them;
//! - `server` and `clients`, the connections;
//! - `startup`, which ties a run's directory, a backend and a socket
//!   together.
//!
//! # Life of a run
//!
//! chasmd creates the run's directory with its intent and starts
//! `chasm-device-shim <run-dir>`. The shim takes the run's lock, takes up or
//! starts the journal, writes `shim.json`, starts the backend and only then
//! listens, so a client that can connect finds everything in place.
//!
//! The run ends when chasmd asks for it or the device is deleted. If the
//! shim dies first, the device goes on without it, and chasmd starts another
//! shim on the same directory. That one finds in the journal who was in
//! control and which action was cut off, and goes on from there. After the
//! machine restarted it refuses, since neither the device nor the clock is
//! the same.
//!
//! # Threads
//!
//! - main: starts everything, then waits for the end of the run;
//! - acceptor, and per connection a reader, a writer and one for slow reads;
//! - reports: takes what the backend tells;
//! - upkeep: syncs the journal and trims the media once a second;
//! - one for the action in progress.

// Only the process, which needs Unix, uses most of it.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

#[macro_use]
mod log;
pub mod android;
mod backend;
mod clients;
mod clock;
pub mod fake;
pub mod guard;
mod held;
mod journal;
mod media;
mod reports;
mod secrets;
mod server;
mod shim;
mod simulator;
#[cfg(unix)]
mod startup;
mod steps;

pub use backend::{Backend, BackendError, Host, Keyboard, Media, Outcome, TextFocus};
pub use clock::{Clock, Halt};
pub use journal::RecoverError;
pub use secrets::{Certainty, Secrets};
#[cfg(unix)]
pub use startup::{StartError, main, run};
pub use steps::{StepError, Steps};
