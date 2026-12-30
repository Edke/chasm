//! Source locations for Android Views and Jetpack Compose.
mod agent;
mod classes;
mod client;
mod compose;
mod resolve;
pub mod wire;
mod xml;

pub use agent::{AGENT_ARM64, AGENT_FILENAME, AGENT_X86_64, agent_for_abi};
pub use client::{
    ForwardGuard, attach_arg, hello_tcp, hello_via_adb, snap_tcp, snap_via_adb, socket_token,
    tmp_stage_path,
};
pub use resolve::AndroidResolver;
pub use wire::*;

#[cfg(test)]
mod tests;
