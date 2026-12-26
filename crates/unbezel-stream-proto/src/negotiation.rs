//! Control-plane session negotiation types (`StreamOffer`, `StreamAccept`, `StreamCapabilities`,
//! `StreamMode`) serialized via `serde` over Unbezel's existing 0-RTT mTLS QUIC control stream.
//!
//! These types are used ONLY on the cold control plane during session setup and mode changes —
//! never on the hot media data plane.

use serde::{Deserialize, Serialize};

use crate::error::ProtoError;
use crate::header::{
    CodecMode, MAX_FEC_DATA_K, MAX_FEC_PARITY_M, MAX_KEY_EPOCH, MAX_SLICE_ID, MAX_STREAM_ID,
    USP_VERSION,
};

/// TLS 1.3 keying material exporter label used to derive 0-RTT USP media keys from the
/// existing Unbezel mTLS QUIC session.
pub const HKDF_EXPORTER_LABEL: &str = "EXPORTER-unbezel-usp-v1";

/// HKDF-Expand info prefix for directional media key derivation.
pub const HKDF_INFO_PREFIX: &[u8] = b"usp-v1/";

/// HKDF-Expand direction label for offerer/initiator -> acceptor/responder traffic.
pub const HKDF_DIR_C2S: &[u8] = b"c2s";

/// HKDF-Expand direction label for acceptor/responder -> offerer/initiator traffic.
pub const HKDF_DIR_S2C: &[u8] = b"s2c";

/// HKDF-Expand path separator between direction and cipher suite labels.
pub const HKDF_PATH_SEP: &[u8] = b"/";

/// HKDF-Expand key derivation segment (`"/key/"`).
pub const HKDF_KEY_SEGMENT: &[u8] = b"/key/";

/// HKDF-Expand 4-byte directional salt derivation segment (`"/salt/"`).
pub const HKDF_SALT_SEGMENT: &[u8] = b"/salt/";

/// Default safe conservative UDP payload MTU before Path MTU discovery completes.
pub const DEFAULT_INITIAL_MTU: u16 = 1200;

/// Standard Ethernet IPv4/UDP payload MTU (`1500 - 20 IP - 8 UDP - 20 safety margin`).
pub const STANDARD_LAN_MTU: u16 = 1452;

/// Jumbo Ethernet LAN payload MTU (`9000 - 48`).
pub const JUMBO_LAN_MTU: u16 = 8952;

/// Canonical Path MTU probe ladder (bytes of UDP payload).
pub const MTU_PROBE_LADDER: [u16; 4] = [1200, 1452, 4096, 8952];

/// Default maximum desktop display width advertised by [`StreamCapabilities::desktop_default`] (8K UHD).
pub const DESKTOP_MAX_WIDTH: u16 = 7680;

/// Default maximum desktop display height advertised by [`StreamCapabilities::desktop_default`] (8K UHD).
pub const DESKTOP_MAX_HEIGHT: u16 = 4320;

/// Default preferred sub-frame slice count per video frame for low-latency 4-slice delivery.
pub const DEFAULT_PREFERRED_SLICES_PER_FRAME: u8 = 4;

/// Video chroma subsampling format negotiated for the USP media plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum ChromaFormat {
    /// Standard 4:2:0 chroma subsampling (universally hardware-accelerated; v1 default).
    #[default]
    Yuv420 = 0,
    /// Full-resolution 4:4:4 chroma preserving crisp colored text and UI details.
    Yuv444 = 1,
}

/// Per-channel video bit depth negotiated for the USP media plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum BitDepth {
    /// Standard 8-bit SDR per channel (v1 default).
    #[default]
    Bit8 = 0,
    /// 10-bit per channel (HEVC Main10 / P010 / HDR10 & smooth gradients).
    Bit10 = 1,
}

fn default_supported_chroma_formats() -> Vec<ChromaFormat> {
    vec![ChromaFormat::Yuv420]
}

fn default_supported_bit_depths() -> Vec<BitDepth> {
    vec![BitDepth::Bit8]
}

const fn default_preferred_slices_per_frame() -> u8 {
    DEFAULT_PREFERRED_SLICES_PER_FRAME
}

/// High-level streaming operating mode negotiated between sender and receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum StreamMode {
    /// Default adaptive desktop mode: static-idle 0 bytes, `BlitOp` scroll moves, lossless
    /// 4:4:4 `YCoCg-R` tiles for text/UI, and hardware video slices for sustained motion
    /// with 1-frame 4:4:4 settle refinement.
    #[default]
    HybridAdaptive,
    /// Pure low-latency hardware video slice pipeline for full-screen games or video playback.
    UltraLowLatencyVideo,
    /// Strict pixel-exact 4:4:4 lossless tiles + `BlitOp` moves for text/CAD/color-critical work.
    SharpDesktop,
}

/// Symmetric AEAD cipher suite negotiated for the USP media plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum CipherSuite {
    /// AES-128-GCM (default: hardware AES-NI / `ARMv8` Crypto multi-GB/s acceleration).
    #[default]
    Aes128Gcm,
    /// ChaCha20-Poly1305 (fast software fallback on CPUs without hardware AES).
    ChaCha20Poly1305,
}

impl CipherSuite {
    /// Normative HKDF-Expand cipher suite domain label (`"aes128gcm"` or `"chacha20poly1305"`).
    #[inline]
    pub const fn hkdf_label(self) -> &'static [u8] {
        match self {
            Self::Aes128Gcm => b"aes128gcm",
            Self::ChaCha20Poly1305 => b"chacha20poly1305",
        }
    }
}

/// Underlying datagram transport selected for the USP media plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TransportMode {
    /// Direct raw UDP media socket bypassing async runtime jitter (lowest latency).
    #[default]
    RawUdp,
    /// Fallback over existing QUIC connection unreliable datagrams (RFC 9221) when
    /// direct UDP is blocked by NAT or firewall policy.
    QuicDatagramFallback,
}

/// Negotiated low-latency audio stream parameters (carried in `PacketType::AudioFrame`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AudioConfig {
    /// Sample rate in Hz (e.g., `48_000`).
    pub sample_rate_hz: u32,
    /// Channel count (`1` = mono, `2` = stereo).
    pub channels: u8,
    /// Opus packet duration in microseconds (e.g., `2_500`, `5_000`, `10_000`, `20_000`).
    pub frame_duration_us: u16,
    /// Target audio bitrate in kbps (e.g., `96`, `128`).
    pub bitrate_kbps: u16,
}

impl AudioConfig {
    /// Standard ultra-low-latency 48 kHz stereo Opus configuration (5 ms frames, 128 kbps).
    pub const fn stereo_low_latency() -> Self {
        Self {
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 5_000,
            bitrate_kbps: 128,
        }
    }
}

/// Endpoint media capabilities advertised during 0-RTT QUIC session negotiation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamCapabilities {
    /// Video/tile/audio codecs supported by this endpoint, ordered by preference.
    pub supported_codecs: Vec<CodecMode>,
    /// AEAD cipher suites supported by this endpoint, ordered by preference.
    pub supported_ciphers: Vec<CipherSuite>,
    /// Streaming modes supported by this endpoint.
    pub supported_modes: Vec<StreamMode>,
    /// Maximum supported display width in pixels.
    pub max_width: u16,
    /// Maximum supported display height in pixels.
    pub max_height: u16,
    /// Maximum supported frame rate in Hz.
    pub max_fps: u16,
    /// Maximum sub-frame slices per frame (`1..=16`).
    pub max_slices_per_frame: u8,
    /// Maximum FEC source symbols per block (`1..=128`).
    pub max_fec_data_k: u8,
    /// Maximum FEC parity symbols per block (`0..=64`).
    pub max_fec_parity_m: u8,
    /// Maximum UDP payload MTU supported by this endpoint.
    pub max_mtu: u16,
    /// Supports Long-Term Reference (LTR) recovery frames.
    pub supports_ltr: bool,
    /// Supports `BlitOp` framebuffer scroll/move operations.
    pub supports_blit_ops: bool,
    /// Supports lossless 4:4:4 `YCoCg-R` micro-tiles.
    pub supports_ycocgr_444: bool,
    /// Supports decoupled hardware/overlay `CursorShape` caching.
    pub supports_cursor_overlay: bool,
    /// Supports LAN Jumbo MTU frames (`> 1500` bytes).
    pub supports_jumbo_mtu: bool,
    /// Supports Opus audio frames.
    pub supports_audio_opus: bool,
    /// Video chroma subsampling formats supported by this endpoint, ordered by preference.
    #[serde(default = "default_supported_chroma_formats")]
    pub supported_chroma_formats: Vec<ChromaFormat>,
    /// Per-channel video bit depths supported by this endpoint, ordered by preference.
    #[serde(default = "default_supported_bit_depths")]
    pub supported_bit_depths: Vec<BitDepth>,
    /// Supports High Dynamic Range (10-bit Rec.2020 PQ / HLG) signaling.
    #[serde(default)]
    pub supports_hdr: bool,
    /// Supports decoupled hardware cursor channel (`CursorPacket::Move` / `CursorPacket::Shape`).
    #[serde(default)]
    pub supports_hardware_cursor: bool,
    /// Supports active Long-Term Reference (LTR) loss recovery directives without IDR fallback.
    #[serde(default)]
    pub supports_ltr_recovery: bool,
}

impl StreamCapabilities {
    /// Typical full-featured desktop capability set (up to 8K `7680x4320` @ 120Hz,
    /// HEVC + H.264 + `YCoCg-R` + `BlitOps`, 4:2:0/4:4:4, 8/10-bit, hardware cursor, LTR, 4 slices).
    pub fn desktop_default() -> Self {
        Self {
            supported_codecs: vec![
                CodecMode::Hevc,
                CodecMode::H264,
                CodecMode::YCoCgRLossless,
                CodecMode::BlitOps,
                CodecMode::Opus,
            ],
            supported_ciphers: vec![CipherSuite::Aes128Gcm, CipherSuite::ChaCha20Poly1305],
            supported_modes: vec![
                StreamMode::HybridAdaptive,
                StreamMode::UltraLowLatencyVideo,
                StreamMode::SharpDesktop,
            ],
            max_width: DESKTOP_MAX_WIDTH,
            max_height: DESKTOP_MAX_HEIGHT,
            max_fps: 120,
            max_slices_per_frame: DEFAULT_PREFERRED_SLICES_PER_FRAME,
            max_fec_data_k: MAX_FEC_DATA_K,
            max_fec_parity_m: MAX_FEC_PARITY_M,
            max_mtu: JUMBO_LAN_MTU,
            supports_ltr: true,
            supports_blit_ops: true,
            supports_ycocgr_444: true,
            supports_cursor_overlay: true,
            supports_jumbo_mtu: true,
            supports_audio_opus: true,
            supported_chroma_formats: vec![ChromaFormat::Yuv420, ChromaFormat::Yuv444],
            supported_bit_depths: vec![BitDepth::Bit8, BitDepth::Bit10],
            supports_hdr: false,
            supports_hardware_cursor: true,
            supports_ltr_recovery: true,
        }
    }
}

/// Reason a receiver rejected a [`StreamOffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamRejectReason {
    /// Offered `protocol_version` is not supported.
    UnsupportedVersion,
    /// No mutually supported video/tile codec exists.
    NoCommonCodec,
    /// No mutually supported AEAD cipher suite exists.
    NoCommonCipher,
    /// Requested [`StreamMode`] is not supported.
    UnsupportedMode,
    /// OS screen recording / capture permission denied.
    PermissionDenied,
    /// Hardware encoder/decoder slots are exhausted.
    ResourceBusy,
    /// Rejected by peer trust or access policy.
    PolicyDenied,
}

/// 0-RTT QUIC control-plane offer initiating a USP v1 media session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamOffer {
    /// Protocol version (`USP_VERSION = 1`).
    pub protocol_version: u8,
    /// Random 128-bit session identifier bound into HKDF-SHA256 media key derivation.
    pub session_id: [u8; 16],
    /// 4-bit logical stream ID (`0..=15`) assigned to this display/media stream.
    pub stream_id: u8,
    /// Preferred operating mode.
    pub preferred_mode: StreamMode,
    /// Preferred datagram transport (`RawUdp` or `QuicDatagramFallback`).
    pub preferred_transport: TransportMode,
    /// Sender's bound UDP media socket port (`0` when requesting `QuicDatagramFallback` only).
    pub sender_udp_port: u16,
    /// Offered display width in pixels.
    pub width: u16,
    /// Offered display height in pixels.
    pub height: u16,
    /// Target frame rate in Hz.
    pub target_fps: u16,
    /// Initial bitrate target in kbps.
    pub initial_bitrate_kbps: u32,
    /// Minimum bitrate floor in kbps.
    pub min_bitrate_kbps: u32,
    /// Maximum bitrate ceiling in kbps.
    pub max_bitrate_kbps: u32,
    /// Conservative initial UDP payload MTU before probing (typically `1200` or `1452`).
    pub initial_mtu: u16,
    /// Optional audio stream proposal.
    pub audio: Option<AudioConfig>,
    /// Sender endpoint capabilities.
    pub capabilities: StreamCapabilities,
    /// Preferred sub-frame slice count per frame (`1..=16`, defaults to `4` for v1/v2 compatibility).
    #[serde(default = "default_preferred_slices_per_frame")]
    pub preferred_slices_per_frame: u8,
}

impl StreamOffer {
    /// Validates basic protocol invariants on an incoming or outgoing offer.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.protocol_version != USP_VERSION {
            return Err(ProtoError::UnsupportedVersion {
                expected: USP_VERSION,
                actual: self.protocol_version,
            });
        }
        if self.stream_id > MAX_STREAM_ID {
            return Err(ProtoError::FieldOutOfRange {
                field: "stream_id",
                value: u32::from(self.stream_id),
                max: u32::from(MAX_STREAM_ID),
            });
        }
        if self.width == 0 || self.height == 0 || self.target_fps == 0 {
            return Err(ProtoError::InvalidNegotiation(
                "width, height, and target_fps must be non-zero",
            ));
        }
        if self.min_bitrate_kbps > self.initial_bitrate_kbps
            || self.initial_bitrate_kbps > self.max_bitrate_kbps
            || self.max_bitrate_kbps == 0
        {
            return Err(ProtoError::InvalidNegotiation(
                "bitrate bounds must satisfy 0 < max and min <= initial <= max",
            ));
        }
        if self.initial_mtu < 512 {
            return Err(ProtoError::InvalidNegotiation(
                "initial_mtu must be at least 512 bytes",
            ));
        }
        if self.capabilities.supported_ciphers.is_empty() {
            return Err(ProtoError::InvalidNegotiation(
                "supported_ciphers must not be empty",
            ));
        }
        if self.preferred_slices_per_frame == 0
            || self.preferred_slices_per_frame > (MAX_SLICE_ID + 1)
        {
            return Err(ProtoError::FieldOutOfRange {
                field: "preferred_slices_per_frame",
                value: u32::from(self.preferred_slices_per_frame),
                max: u32::from(MAX_SLICE_ID + 1),
            });
        }
        Ok(())
    }
}

/// 0-RTT QUIC control-plane answer accepting or rejecting a [`StreamOffer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamAccept {
    /// Protocol version (`USP_VERSION = 1`).
    pub protocol_version: u8,
    /// Echoed 128-bit session identifier matching the [`StreamOffer`].
    pub session_id: [u8; 16],
    /// Echoed 4-bit logical stream ID (`0..=15`).
    pub stream_id: u8,
    /// `true` if the session is accepted and ready for immediate media flow.
    pub accepted: bool,
    /// Structured rejection reason when `accepted == false`.
    pub reject_reason: Option<StreamRejectReason>,
    /// Negotiated operating mode.
    pub selected_mode: StreamMode,
    /// Negotiated datagram transport.
    pub selected_transport: TransportMode,
    /// Selected primary video/tile codec.
    pub selected_video_codec: CodecMode,
    /// Selected AEAD cipher suite.
    pub selected_cipher: CipherSuite,
    /// Receiver's bound UDP media socket port (`0` when using `QuicDatagramFallback`).
    pub receiver_udp_port: u16,
    /// Negotiated stream width in pixels.
    pub negotiated_width: u16,
    /// Negotiated stream height in pixels.
    pub negotiated_height: u16,
    /// Negotiated frame rate in Hz.
    pub negotiated_fps: u16,
    /// Negotiated initial UDP payload MTU.
    pub negotiated_mtu: u16,
    /// Negotiated sub-frame slice count (`1..=16`).
    pub negotiated_slices_per_frame: u8,
    /// Starting 4-bit AEAD `key_epoch` (`0..=15`, normally `0`).
    pub initial_key_epoch: u8,
    /// Accepted audio configuration, if any.
    pub audio: Option<AudioConfig>,
    /// Receiver endpoint capabilities.
    pub capabilities: StreamCapabilities,
    /// Selected video chroma subsampling format (`Yuv420` default for v1 compatibility).
    #[serde(default)]
    pub selected_chroma: ChromaFormat,
    /// Selected per-channel video bit depth (`Bit8` default for v1 compatibility).
    #[serde(default)]
    pub selected_bit_depth: BitDepth,
    /// Whether High Dynamic Range signaling is active for this session.
    #[serde(default)]
    pub hdr_enabled: bool,
    /// Whether the decoupled hardware cursor packet channel is active for this session.
    #[serde(default)]
    pub cursor_channel_enabled: bool,
    /// Whether active Long-Term Reference (LTR) recovery is enabled for this session.
    #[serde(default)]
    pub ltr_enabled: bool,
}

impl StreamAccept {
    /// Validates basic protocol invariants on an incoming or outgoing accept message.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.protocol_version != USP_VERSION {
            return Err(ProtoError::UnsupportedVersion {
                expected: USP_VERSION,
                actual: self.protocol_version,
            });
        }
        if self.stream_id > MAX_STREAM_ID {
            return Err(ProtoError::FieldOutOfRange {
                field: "stream_id",
                value: u32::from(self.stream_id),
                max: u32::from(MAX_STREAM_ID),
            });
        }
        if self.initial_key_epoch > MAX_KEY_EPOCH {
            return Err(ProtoError::FieldOutOfRange {
                field: "initial_key_epoch",
                value: u32::from(self.initial_key_epoch),
                max: u32::from(MAX_KEY_EPOCH),
            });
        }
        if self.accepted {
            if self.reject_reason.is_some() {
                return Err(ProtoError::InvalidNegotiation(
                    "accepted stream must not carry reject_reason",
                ));
            }
            if self.negotiated_width == 0 || self.negotiated_height == 0 || self.negotiated_fps == 0
            {
                return Err(ProtoError::InvalidNegotiation(
                    "accepted stream dimensions and fps must be non-zero",
                ));
            }
            if self.negotiated_slices_per_frame == 0
                || self.negotiated_slices_per_frame > (MAX_SLICE_ID + 1)
            {
                return Err(ProtoError::FieldOutOfRange {
                    field: "negotiated_slices_per_frame",
                    value: u32::from(self.negotiated_slices_per_frame),
                    max: u32::from(MAX_SLICE_ID + 1),
                });
            }
            if self.negotiated_mtu < 512 {
                return Err(ProtoError::InvalidNegotiation(
                    "negotiated_mtu must be at least 512 bytes",
                ));
            }
        } else if self.reject_reason.is_none() {
            return Err(ProtoError::InvalidNegotiation(
                "rejected stream must provide reject_reason",
            ));
        }
        Ok(())
    }
}
