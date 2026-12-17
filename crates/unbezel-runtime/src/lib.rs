//! Live M2+M3 Desk Space runtime uniting `unbezel-core`, `unbezel-transport`, and `unbezel-platform`.
//!
//! Coordinates bidirectional KVM input, stuck-key safety, lazy clipboard offers/fetches,
//! and BLAKE3-verified Spatial Shelf file transfers over 3-lane QUIC.

#![forbid(unsafe_code)]

pub mod session;

pub use session::{
    LivePeerHandle, LivePeerRuntime, RuntimeCommand, RuntimeConfig, RuntimeNotification,
};
