//! Unified end-to-end Unbezel Stream Protocol (`USP v1`) engine crate.
//!
//! Composes:
//! - [`unbezel_stream_proto`]: exact 16B LE wire headers, payload codecs, 0-RTT QUIC negotiation
//! - [`unbezel_stream_core`]: Cauchy RS GF(2^8) FEC, `FrameRingReassembler`, `UspCc`, `LtrController`, `VsyncPll`
//! - [`unbezel_stream_hybrid`]: 4:4:4 lossless `YCoCg-R` micro-tiles, `ScrollDetector`/`BlitOp`, `Compositor`
//! - [`unbezel_stream_transport`]: 0-RTT HKDF-SHA256 AEAD UDP media plane & QUIC datagram fallback
//! - [`unbezel_stream_hw`]: zero-copy hardware capture, `VideoToolbox` / DXGI+MF encode & decode
//!
//! All code in this crate is 100% safe Rust (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

pub mod chaos_transport;
pub mod error;
pub mod packetizer;
pub mod receiver;
pub mod sender;
pub mod session;

pub use chaos_transport::{ChaosDropConfig, ChaosTransport, ChaosTransportStats};
pub use error::{StreamError, StreamResult};
pub use receiver::{ReceivedFrame, UspReceiver};
pub use sender::UspSender;
pub use session::{
    ReceiverConfig, ReceiverStats, SendFrameReport, SenderConfig, SenderStats, SessionCredentials,
    build_stream_offer, negotiate_stream_accept, video_codec_to_wire, wire_to_video_codec,
};

// Re-export key cross-layer types so callers only need to depend on `unbezel-stream`.
pub use unbezel_stream_core::{CcSnapshot, LinkProfile, LtrConfig, UspCcConfig, VsyncPllConfig};
pub use unbezel_stream_hw::{
    CapturedFrame, DecodedFrame, FrameSurface, HardwareVideoDecoder, HardwareVideoEncoder,
    VideoCodec,
};
pub use unbezel_stream_hybrid::{
    HybridConfig, compositor::Compositor, scroll::MoveRect as HybridMoveRect,
    tile::FrameView as HybridFrameView, tile::PixelFormat as HybridPixelFormat,
};
pub use unbezel_stream_proto::{
    AudioConfig, CipherSuite, CodecMode, StreamAccept, StreamCapabilities, StreamMode, StreamOffer,
    TransportMode,
};
pub use unbezel_stream_transport::{MediaDatagramTransport, PollMode};
