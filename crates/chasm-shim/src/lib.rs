//! `chasm-shim`: the long-lived process that owns one session's child.
//!
//! The shim keeps its child running and its output safe while chasmd and the
//! UI restart, crash or upgrade. The files it writes and the process
//! identity checks it shares with chasmd's recovery live in `chasm-run`.

#[macro_use]
mod common;
pub mod agent;
mod cold;
pub mod encode;
#[cfg_attr(windows, allow(dead_code))]
pub mod find;
pub mod frames;
#[cfg_attr(windows, allow(dead_code))]
mod handshake;
mod prompt;
pub mod pty;
mod pty_writer;
mod redact;
pub mod vt;
