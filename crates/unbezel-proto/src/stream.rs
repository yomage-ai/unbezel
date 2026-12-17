use serde::{Deserialize, Serialize};

use crate::device::DeviceId;

/// QUIC transport lane semantics so bulk file transfers never stall mouse movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChannelClass {
    /// Unreliable QUIC datagram: lowest latency, zero head-of-line blocking (pointer deltas).
    UnreliableDatagram,
    /// High-priority reliable stream: must never drop `KeyUp` or focus control transitions.
    ReliableHighPriority,
    /// Bulk reliable stream with backpressure: files, large images, virtual mount blocks.
    ReliableBulk,
}

/// Typed capability stream routed between any two devices in the space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamKind {
    PointerDatagram,
    InputControl,
    Clipboard,
    PayloadTransfer,
    Audio,
    DisplayVideo,
}

impl StreamKind {
    pub const fn channel_class(self) -> ChannelClass {
        match self {
            Self::PointerDatagram | Self::Audio | Self::DisplayVideo => {
                ChannelClass::UnreliableDatagram
            }
            Self::InputControl | Self::Clipboard => ChannelClass::ReliableHighPriority,
            Self::PayloadTransfer => ChannelClass::ReliableBulk,
        }
    }
}

/// Active modular patchbay route between two devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRoute {
    pub id: u64,
    pub kind: StreamKind,
    pub source: DeviceId,
    pub target: DeviceId,
    pub active: bool,
}
