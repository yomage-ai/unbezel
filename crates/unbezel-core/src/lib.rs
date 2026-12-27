//! Zero-OS-dependency Desk Space state machine for `unbezel`.
//!
//! All time-dependent logic accepts explicit `now_ms: u64` timestamps and emits
//! deterministic [`EngineEffect`] values, making the entire core testable in memory
//! without OS hooks or network sockets.

#![forbid(unsafe_code)]

pub mod clipboard;
pub mod engine;
pub mod error;
pub mod keymap;
pub mod layout;
pub mod otp;
pub mod resistance;

pub use clipboard::{ClipboardCoordinator, SpatialShelf};
pub use engine::{CrossingMode, DeskEngine, EngineConfig, EngineEffect, EngineInput, PeerState};
pub use error::CoreError;
pub use keymap::{KeyTranslator, KeymapConfig};
pub use layout::{
    Alignment, CrossingMatch, PlacedDevice, SEAM_EPSILON_MM, SpaceLayout,
    default_alignment_for_edge, screens_can_cross,
};
pub use otp::{ExtractedOtp, extract_sms_otp};
pub use resistance::{
    EdgeDecision, EdgeResistanceConfig, EdgeResistanceTracker, SLIDE_SCREEN_MIN_DWELL_MS,
    SLIDE_SCREEN_MIN_PUSH_THROUGH_MM,
};
