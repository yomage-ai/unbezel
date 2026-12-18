//! Live M2+M3 Desk Space runtime uniting `unbezel-core`, `unbezel-transport`, and `unbezel-platform`.
//!
//! Coordinates bidirectional KVM input, stuck-key safety, lazy clipboard offers/fetches,
//! and BLAKE3-verified Spatial Shelf file transfers over 3-lane QUIC.

#![forbid(unsafe_code)]

pub mod agent_exec;
pub mod hub;
pub mod ipc;
pub mod session;

pub use agent_exec::execute_agent_action;
pub use hub::{
    DeskHubClient, DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification,
    HubPeerSnapshot,
};
pub use unbezel_core::{Alignment, default_alignment_for_edge};
pub use ipc::{
    AppIpcRequest, ControlEndpointInfo, DaemonControlState, IpcCommand, IpcServerGuard,
    call_daemon, default_control_path, start_ipc_server,
};
pub use session::{
    LiveControlClient, LivePeerHandle, LivePeerRuntime, PlatformServices, RuntimeCommand,
    RuntimeConfig, RuntimeNotification, split_platform_bundle,
};
