#![cfg(unix)]
//! CLI integration tests that exercise `chasm` without a daemon fixture.

#[path = "../support/mod.rs"]
mod support;

mod config;
mod statusbar;
