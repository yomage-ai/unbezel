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

pub mod audio;
pub mod chaos_transport;
pub mod cursor;
mod desktop;
pub mod error;
pub mod packetizer;
mod path_budget;
pub mod receiver;
#[cfg(test)]
#[path = "../../../formal/usp/replay.rs"]
mod replay;
pub mod sender;
pub mod session;
mod video_regions;

pub use audio::{
    AUDIO_FLAG_DISCONTINUITY, AUDIO_FLAG_HAS_RED, AUDIO_FLAG_NONE, AUDIO_FLAG_PLC_HINT,
    AUDIO_FLAG_SILENCE, AUDIO_FRAME_HDR_LEN, AUDIO_RED_SUBHDR_LEN, AUDIO_SAMPLE_RATE_HZ,
    AUDIO_SAMPLE_RATE_KHZ, AUDIO_SAMPLES_2_5MS, AUDIO_SAMPLES_5MS, AudioCodec, AudioCodecTag,
    AudioFrameHeader, AudioJitterBuffer, AudioJitterConfig, AudioJitterStats, AudioPlayoutMeta,
    AudioPushOutcome, AvSyncSnapshot, AvSyncTracker, DEFAULT_AV_SYNC_BUDGET_US,
    DEFAULT_OPUS_BITRATE_BPS, ImaAdpcmAudioCodec, OpusAudioCodec, Pcm16AudioCodec, SendAudioReport,
    audio_frame_duration_us, audio_frame_sample_rate_hz, decode_audio_header,
    encode_audio_header_into, synthesize_plc_waveform,
};
pub use chaos_transport::{ChaosDropConfig, ChaosTransport, ChaosTransportStats};
pub use cursor::{
    CURSOR_KIND_MOVE, CURSOR_KIND_SHAPE, CURSOR_MOVE_LEN, CURSOR_SHAPE_HDR_LEN, CursorPacket,
    CursorPacketKind, CursorSenderCache, DEFAULT_CURSOR_CACHE_CAPACITY, SendCursorReport,
    compress_cursor_bgra_into, decode_cursor_packet, decompress_cursor_bgra_into,
    encode_cursor_move_into, encode_cursor_shape_into, validate_cursor_shape,
};
pub use error::{StreamError, StreamResult};
pub use receiver::{ReceivedFrame, UspReceiver};
pub use sender::UspSender;
pub use session::{
    ReceiverConfig, ReceiverStats, SendFrameReport, SenderConfig, SenderStats, SessionCredentials,
    bit_depth_to_wire, build_stream_offer, chroma_to_wire, negotiate_stream_accept,
    video_codec_to_wire, wire_to_bit_depth, wire_to_chroma, wire_to_video_codec,
};

// Re-export key cross-layer types so callers only need to depend on `unbezel-stream`.
pub use unbezel_stream_core::{CcSnapshot, LinkProfile, LtrConfig, UspCcConfig, VsyncPllConfig};
pub use unbezel_stream_hw::{
    CapturedFrame, DecodedFrame, FrameSurface, HardwareVideoDecoder, HardwareVideoEncoder,
    VideoCodec,
};
pub use unbezel_stream_hybrid::{
    HybridConfig,
    compositor::{Compositor, CursorCache, CursorShape, CursorState, CursorUpdate},
    scroll::MoveRect as HybridMoveRect,
    tile::FrameView as HybridFrameView,
    tile::PixelFormat as HybridPixelFormat,
};
pub use unbezel_stream_proto::{
    AudioConfig, BitDepth, ChromaFormat, CipherSuite, CodecMode, StreamAccept, StreamCapabilities,
    StreamMode, StreamOffer, TransportMode,
};
pub use unbezel_stream_transport::{MediaDatagramTransport, PollMode};
