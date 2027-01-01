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
pub mod lock_order;
pub mod mobile_gesture;
pub mod otp;
pub mod resistance;

pub use clipboard::{ClipboardCoordinator, SpatialShelf};
pub use engine::{
    CrossingMode, DeskEngine, EdgeApproachClearDiag, EdgeApproachClearReason, EngineConfig,
    EngineEffect, EngineInput, MonitorSlideEntry, PeerAvailability, PeerState, WorkspaceMode,
};
pub use error::CoreError;
pub use keymap::{KeyTranslator, KeymapConfig};
pub use layout::{
    Alignment, CrossingMatch, MonitorEdgeKind, PlacedDevice, SEAM_EPSILON_MM, SpaceLayout,
    classify_monitor_edge, default_alignment_for_edge, find_adjacent_monitor,
    monitor_edge_has_adjacent, monitor_edge_to_desktop_px, screens_can_cross,
    select_entry_monitor_index,
};
pub use lock_order::{LockRank, OrderedMutex, OrderedRwLock};
pub use otp::{ExtractedOtp, extract_sms_otp};
pub use resistance::{
    DEFAULT_REVERSE_REENTRY_COOLDOWN_MS, EdgeDecision, EdgeResistanceConfig, EdgeResistanceTracker,
    SLIDE_SCREEN_MIN_DWELL_MS, SLIDE_SCREEN_MIN_PUSH_DURATION_MS,
    SLIDE_SCREEN_MIN_PUSH_THROUGH_MM,
};
