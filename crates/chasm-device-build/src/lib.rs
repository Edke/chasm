//! Builds a project's app for the simulator, on request so that each SwiftUI
//! view on the screen leads to the line that wrote it.
//!
//! For that the compiler imports a module of Chasm's (`lines.swift`) into the
//! project's own modules. Everything is passed to `xcodebuild` from outside:
//! no file of the project changes, and the build has derived data of its own.
//! `xcodebuild` itself writes the versions of packages into a project, which
//! is taken back ([`run::AsItWas`]).
//! The settings only take effect for the simulator, without optimisation, and
//! for targets whose directory is in the project ([`settings`]).
//!
//! It must never be why a project doesn't build. A target that fails with the
//! module is compiled again without it, and if that isn't enough all of them
//! are ([`build`]).

mod build;
pub mod gradle;
mod overlay;
mod project;
mod run;
mod settings;

pub use build::{Asked, Built, Failed, Without, build};
pub use project::Container;
