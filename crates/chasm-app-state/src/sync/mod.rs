//! The app's connection to chasmd.
//!
//! [`SyncHub`] is an app global owning the [`chasm_client::Client`]. A
//! thread blocks on the client's events and hands them over a bounded
//! channel to a foreground task, which applies them to [`state::SyncState`] in
//! batches and notifies each changed topic's cell once per batch.
//! Views hold a [`Lease`] per topic; see [`leases`] for how subscriptions
//! are shared and linger.

#[cfg(feature = "demo-capture")]
mod demo;
mod hub;
pub mod leases;
pub mod stages;
pub mod state;

pub use hub::{Acked, AttentionEdges, Fetched, Lease, PrestartedLocal, SyncHub, TopicCell};
pub use state::AttentionEdge;
