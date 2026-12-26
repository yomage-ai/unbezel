//! Error types for the unified `unbezel-stream` engine.

use thiserror::Error;
use unbezel_stream_core::{FecError, ReassemblerError};
use unbezel_stream_hw::HwError;
use unbezel_stream_hybrid::{HybridError, codec::CodecError, compositor::CompositorError};
use unbezel_stream_proto::ProtoError;
use unbezel_stream_transport::{CryptoError, TransportError};

/// Result alias for `unbezel-stream` operations.
pub type StreamResult<T> = Result<T, StreamError>;

/// Unified error type across all USP v1 streaming layers.
#[derive(Debug, Error)]
pub enum StreamError {
    /// Wire protocol header or payload codec error.
    #[error("protocol error: {0}")]
    Proto(#[from] ProtoError),
    /// Cauchy RS FEC geometry or recovery error.
    #[error("FEC error: {0}")]
    Fec(#[from] FecError),
    /// Ring buffer frame reassembly error.
    #[error("reassembler error: {0}")]
    Reassembler(#[from] ReassemblerError),
    /// Hybrid desktop encoder error.
    #[error("hybrid encoder error: {0}")]
    Hybrid(#[from] HybridError),
    /// Micro-tile codec error.
    #[error("tile codec error: {0}")]
    HybridCodec(#[from] CodecError),
    /// Receiver framebuffer compositor error.
    #[error("compositor error: {0}")]
    Compositor(#[from] CompositorError),
    /// Underlying UDP / QUIC datagram transport error.
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    /// 0-RTT AEAD / HKDF cryptographic error.
    #[error("crypto error: {0}")]
    Crypto(#[from] CryptoError),
    /// Hardware capture / video encoder / decoder error.
    #[error("hardware backend error: {0}")]
    Hw(#[from] HwError),
    /// Invalid engine or session configuration.
    #[error("invalid stream configuration: {0}")]
    InvalidConfig(&'static str),
    /// Video mode requested without attaching a `HardwareVideoEncoder`.
    #[error("video mode requires a HardwareVideoEncoder")]
    MissingVideoEncoder,
    /// Video frame received without an attached `HardwareVideoDecoder`.
    #[error("received video bitstream without an attached HardwareVideoDecoder")]
    MissingVideoDecoder,
    /// Encoded frame exceeds the maximum FEC block byte capacity for the active MTU.
    #[error("encoded frame ({bytes} B) exceeds maximum block capacity ({max_bytes} B)")]
    FrameTooLarge { bytes: usize, max_bytes: usize },
    /// Malformed or truncated wire payload after AEAD authentication.
    #[error("corrupt payload: {0}")]
    CorruptPayload(&'static str),
    /// Transport or engine has already been shut down.
    #[error("stream session is shut down")]
    Shutdown,
}
