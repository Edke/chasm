//! The backend for Chasm-owned Android Emulators, over `chasm-device-android`,
//! `chasm-device-input`, a persistent guest DEX helper, and (on macOS)
//! `chasm-device-capture`'s external frame sink.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

pub(crate) mod convert;
pub(crate) mod crash;
pub(crate) mod logcat;
pub(crate) mod ownership;
pub(crate) mod protocol;
pub(crate) mod tree;

#[cfg(unix)]
mod acting;
#[cfg(unix)]
mod device;
#[cfg(unix)]
mod guest;
#[cfg(unix)]
mod logs;
#[cfg(target_os = "macos")]
mod stream;
#[cfg(unix)]
mod supervise;
#[cfg(unix)]
mod watch;

#[cfg(unix)]
pub use device::AndroidDevice;
pub use ownership::AndroidLaunch;
