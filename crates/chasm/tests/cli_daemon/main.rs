//! CLI integration tests that run against a live chasmd without fake agents.

#[cfg(unix)]
#[path = "../support/mod.rs"]
mod support;

mod crashes;
#[cfg(unix)]
mod ctl;
#[cfg(unix)]
mod launch_agent;
#[cfg(unix)]
mod worktree;
