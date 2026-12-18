//! Platform-neutral wire protocol and core domain types for `unbezel`.
//!
//! Centered around four first-class citizens:
//! - [`device`]: Spatial devices with physical millimeter dimensions and roles.
//! - [`focus`]: Unified attention / focus ownership across the desk space.
//! - [`stream`]: Typed capability streams mapped to QUIC channel classes.
//! - [`payload`]: Spatial payloads unifying lazy clipboard offers and edge shelf items.

#![forbid(unsafe_code)]

pub mod agent;
pub mod device;
pub mod focus;
pub mod input;
pub mod ops;
pub mod payload;
pub mod stream;

use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

pub use agent::{
    AgentAction, AgentActionResponse, AgentKeyboardAction, AgentPointerAction,
    AgentStateSnapshot, CapturedScreen, ImageFormat, ScreenCaptureRequest, ScreenRegion,
};
pub use device::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
pub use focus::{Edge, FocusReason, FocusState};
pub use input::{ButtonState, ControlMessage, DatagramFrame, KeyCode, KeyState, MouseButton};
pub use ops::{
    ActivityRecord, CallerIdentity, CallerKind, CapabilityKind, CapabilityStatus, CommandOutcome,
    DenialReason, DeviceCapabilityReport, FileOpResponse, FileReadRequest, FileWritePrepareRequest,
    OverwritePolicy, PermissionPolicy, RemoteCommandRequest, RemoteCommandResult,
};
pub use payload::{FileEntry, PayloadId, PayloadKind, PayloadOffer, ShelfItem};
pub use stream::{ChannelClass, StreamKind, StreamRoute};

/// Wire protocol version negotiated during `Hello`.
pub const PROTOCOL_VERSION: u16 = 1;

/// Wire encoding/decoding errors.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("failed to encode wire frame: {0}")]
    Encode(#[from] postcard::Error),
    #[error("failed to decode wire frame: {0}")]
    Decode(postcard::Error),
}

/// Encodes any protocol message into a caller-provided stack/reusable buffer
/// with **zero heap allocations**.
pub fn encode_frame_into<'a, T: Serialize>(
    value: &T,
    buf: &'a mut [u8],
) -> Result<&'a mut [u8], WireError> {
    postcard::to_slice(value, buf).map_err(WireError::Encode)
}

/// Encodes any protocol message into a compact binary payload using `postcard`.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, WireError> {
    postcard::to_allocvec(value).map_err(WireError::Encode)
}

/// Decodes a compact binary payload created by [`encode_frame`].
pub fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, WireError> {
    postcard::from_bytes(bytes).map_err(WireError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_control_and_datagram_frames() {
        let win = DeviceInfo::new(
            DeviceId::new("win-main"),
            "Windows Workstation",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
            DeviceCapabilities::desktop_full(),
        );

        let hello = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device: win,
        };
        let encoded = encode_frame(&hello).expect("encode hello");
        let decoded: ControlMessage = decode_frame(&encoded).expect("decode hello");
        assert_eq!(decoded, hello);

        let delta = DatagramFrame::PointerDelta {
            seq: 42,
            dx: 12.5,
            dy: -3.25,
        };
        let bytes = encode_frame(&delta).expect("encode delta");
        assert!(bytes.len() <= 16, "pointer datagram should remain tiny");
        let decoded_delta: DatagramFrame = decode_frame(&bytes).expect("decode delta");
        assert_eq!(decoded_delta, delta);
    }
}
