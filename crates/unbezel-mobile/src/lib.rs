//! Shared mobile engine, platform bridge, and authoritative UI state projection
//! for Android (Jetpack Compose) and iOS / iPadOS (`SwiftUI`).

pub mod bridge;
pub mod engine;
mod ledger;
pub mod projection;

pub use bridge::{MobileBridgeConfig, MobileHostSink, MobilePlatformBridge};
pub use engine::{
    MobileEngine, MobileEngineConfig, MobileInitSummary, MobileRemotePermissions,
};
pub use projection::{
    MobileAction, MobileSidebandEvent, MobileUiConfig, MobileUiSnapshot, MobileUiStore,
    RelayProbeUi, RelayUiSnapshot, RemoteDisplayUi, RemoteStreamUiSnapshot,
    WorkspaceSwitcherItemUi, format_byte_size, is_valid_nearby_peer, peer_title,
    platform_display_name, platform_kind,
};
pub use unbezel_runtime::mobile_space::{
    LatestUspCursor, LatestUspFrame, MobileNativeSurface, ViewportTransform,
    mouse_button_from_code, parse_key_code,
};
