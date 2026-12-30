//! Source locations for Android Views and Jetpack Compose.
mod classes;
mod compose;
mod resolve;
pub mod wire;
mod xml;

pub use resolve::AndroidResolver;
pub use wire::*;

#[cfg(test)]
mod tests;
