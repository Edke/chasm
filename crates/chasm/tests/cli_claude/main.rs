#![cfg(unix)]
//! CLI integration tests that run against a live chasmd with fake-claude.

#[path = "../support/mod.rs"]
mod support;

mod add;
mod closed_stdout;
mod complete;
mod doctor;
#[cfg(target_os = "linux")]
mod linux_install;
mod pane;
mod terminal;
