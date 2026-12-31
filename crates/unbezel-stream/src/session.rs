//! 0-RTT session credentials, control-plane negotiation helpers, engine configuration,
//! and live sender/receiver telemetry structures.

use std::time::Duration;

use unbezel_stream_core::{
    CcSnapshot, LtrConfig, MAX_DATA_K, MAX_PARITY_M, ReassemblerStats, UspCcConfig, VsyncPllConfig,
};
use unbezel_stream_hw::{BitDepth as HwBitDepth, ChromaFormat as HwChromaFormat, VideoCodec};
use unbezel_stream_hybrid::{HybridConfig, tile::PixelFormat as HybridPixelFormat};
use unbezel_stream_proto::{
    AudioConfig, BitDepth, ChromaFormat, CipherSuite, CodecMode,
    DEFAULT_PREFERRED_SLICES_PER_FRAME, MAX_SLICE_ID, MAX_STREAM_ID, StreamAccept,
    StreamCapabilities, StreamMode, StreamOffer, StreamRejectReason, TransportMode, USP_VERSION,
};
use unbezel_stream_transport::{
    CipherSuite as TransportCipherSuite, MediaCipher, PollMode, SAFE_ETHERNET_MTU, SessionRole,
    TelemetrySnapshot,
};

use crate::error::{StreamError, StreamResult};

/// 0-RTT cryptographic credentials derived from Unbezel's existing mTLS 1.3 QUIC session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCredentials {
    /// 32-byte TLS 1.3 exported keying material (`HKDF_EXPORTER_LABEL`).
    pub exporter_secret: [u8; 32],
    /// 16-byte random session identifier exchanged in `StreamOffer` / `StreamAccept`.
    pub session_id: [u8; 16],
    /// 4-bit logical stream identifier (`0..=15`).
    pub stream_id: u8,
    /// Negotiated AEAD cipher suite (`Aes128Gcm` default).
    pub cipher_suite: CipherSuite,
}

impl SessionCredentials {
    /// Creates validated 0-RTT credentials using the default `Aes128Gcm` cipher suite.
    pub fn new(
        exporter_secret: [u8; 32],
        session_id: [u8; 16],
        stream_id: u8,
    ) -> StreamResult<Self> {
        if stream_id > MAX_STREAM_ID {
            return Err(StreamError::InvalidConfig("stream_id must be in 0..=15"));
        }
        Ok(Self {
            exporter_secret,
            session_id,
            stream_id,
            cipher_suite: CipherSuite::Aes128Gcm,
        })
    }

    /// Sets the negotiated AEAD cipher suite.
    #[must_use]
    pub const fn with_cipher_suite(mut self, suite: CipherSuite) -> Self {
        self.cipher_suite = suite;
        self
    }

    /// Derives bidirectional 0-RTT TX/RX AEAD keys and 4-byte directional salts via
    /// RFC §3.1 HKDF-SHA256.
    pub fn derive_cipher(&self, role: SessionRole) -> StreamResult<MediaCipher> {
        let cipher = MediaCipher::from_exporter_secret(
            &self.exporter_secret,
            &self.session_id,
            role,
            TransportCipherSuite::from(self.cipher_suite),
        )?;
        Ok(cipher)
    }
}

/// Builds a validated 0-RTT QUIC control-plane [`StreamOffer`] from sender config & credentials.
pub fn build_stream_offer(
    config: &SenderConfig,
    creds: &SessionCredentials,
    sender_udp_port: u16,
    audio: Option<AudioConfig>,
) -> StreamResult<StreamOffer> {
    config.validate()?;
    let mut capabilities = StreamCapabilities::desktop_default();
    if config.chroma_format == ChromaFormat::Yuv444 {
        capabilities.supported_chroma_formats = vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420];
    }
    if config.bit_depth == BitDepth::Bit10 || config.hdr {
        capabilities.supported_bit_depths = vec![BitDepth::Bit10, BitDepth::Bit8];
    }
    capabilities.supports_hdr = config.hdr;
    capabilities.max_slices_per_frame = capabilities
        .max_slices_per_frame
        .max(config.preferred_slices_per_frame)
        .clamp(1, MAX_SLICE_ID + 1);

    let offer = StreamOffer {
        protocol_version: USP_VERSION,
        session_id: creds.session_id,
        stream_id: creds.stream_id,
        preferred_mode: config.mode,
        preferred_transport: if sender_udp_port == 0 {
            TransportMode::QuicDatagramFallback
        } else {
            TransportMode::RawUdp
        },
        sender_udp_port,
        width: u16::try_from(config.width)
            .map_err(|_| StreamError::InvalidConfig("width must fit in u16"))?,
        height: u16::try_from(config.height)
            .map_err(|_| StreamError::InvalidConfig("height must fit in u16"))?,
        target_fps: u16::try_from(config.fps)
            .map_err(|_| StreamError::InvalidConfig("fps must fit in u16"))?,
        initial_bitrate_kbps: (config.cc.initial_bitrate_bps / 1_000).max(100) as u32,
        min_bitrate_kbps: (config.cc.min_bitrate_bps / 1_000).max(100) as u32,
        max_bitrate_kbps: (config.cc.max_bitrate_bps / 1_000).max(100) as u32,
        initial_mtu: u16::try_from(config.initial_mtu)
            .map_err(|_| StreamError::InvalidConfig("initial_mtu must fit in u16"))?,
        audio,
        capabilities,
        preferred_slices_per_frame: config.preferred_slices_per_frame,
    };
    offer.validate()?;
    Ok(offer)
}

fn rejected_stream_accept(
    offer: &StreamOffer,
    local_caps: &StreamCapabilities,
    reason: StreamRejectReason,
) -> StreamAccept {
    StreamAccept {
        protocol_version: USP_VERSION,
        session_id: offer.session_id,
        stream_id: offer.stream_id,
        accepted: false,
        reject_reason: Some(reason),
        selected_mode: offer.preferred_mode,
        selected_transport: offer.preferred_transport,
        selected_video_codec: CodecMode::Hevc,
        selected_cipher: CipherSuite::Aes128Gcm,
        receiver_udp_port: 0,
        negotiated_width: 0,
        negotiated_height: 0,
        negotiated_fps: 0,
        negotiated_mtu: 0,
        negotiated_slices_per_frame: 1,
        initial_key_epoch: 0,
        audio: None,
        capabilities: local_caps.clone(),
        selected_chroma: ChromaFormat::Yuv420,
        selected_bit_depth: BitDepth::Bit8,
        hdr_enabled: false,
        cursor_channel_enabled: false,
        ltr_enabled: false,
    }
}

fn select_common_video_codec(
    offer: &StreamOffer,
    local_caps: &StreamCapabilities,
) -> Option<CodecMode> {
    match offer.preferred_mode {
        StreamMode::SharpDesktop => Some(CodecMode::YCoCgRLossless),
        StreamMode::HybridAdaptive | StreamMode::UltraLowLatencyVideo => offer
            .capabilities
            .supported_codecs
            .iter()
            .filter(|c| matches!(c, CodecMode::Hevc | CodecMode::H264 | CodecMode::Av1))
            .find(|c| local_caps.supported_codecs.contains(c))
            .copied(),
    }
}

/// Negotiates a validated [`StreamAccept`] response against local receiver capabilities.
pub fn negotiate_stream_accept(
    offer: &StreamOffer,
    local_caps: &StreamCapabilities,
    receiver_udp_port: u16,
) -> StreamAccept {
    if offer.validate().is_err() {
        return rejected_stream_accept(offer, local_caps, StreamRejectReason::UnsupportedVersion);
    }
    if !local_caps.supported_modes.contains(&offer.preferred_mode) {
        return rejected_stream_accept(offer, local_caps, StreamRejectReason::UnsupportedMode);
    }

    let Some(&selected_cipher) = offer
        .capabilities
        .supported_ciphers
        .iter()
        .find(|c| local_caps.supported_ciphers.contains(c))
    else {
        return rejected_stream_accept(offer, local_caps, StreamRejectReason::NoCommonCipher);
    };

    let Some(selected_video_codec) = select_common_video_codec(offer, local_caps) else {
        return rejected_stream_accept(offer, local_caps, StreamRejectReason::NoCommonCodec);
    };

    let selected_transport = if offer.preferred_transport == TransportMode::RawUdp
        && offer.sender_udp_port != 0
        && receiver_udp_port != 0
    {
        TransportMode::RawUdp
    } else {
        TransportMode::QuicDatagramFallback
    };

    let negotiated_width = offer.width.min(local_caps.max_width).max(16);
    let negotiated_height = offer.height.min(local_caps.max_height).max(16);
    let negotiated_fps = offer.target_fps.min(local_caps.max_fps).max(1);
    let negotiated_mtu = offer
        .initial_mtu
        .min(local_caps.max_mtu)
        .min(offer.capabilities.max_mtu)
        .max(512);
    let negotiated_slices = offer
        .preferred_slices_per_frame
        .min(offer.capabilities.max_slices_per_frame)
        .min(local_caps.max_slices_per_frame)
        .clamp(1, MAX_SLICE_ID + 1);
    let audio = if local_caps.supports_audio_opus {
        offer.audio
    } else {
        None
    };
    let selected_chroma = if selected_video_codec == CodecMode::H264 {
        // Hardware H.264 pipelines (VideoToolbox / Media Foundation / mobile) only guarantee
        // 8-bit 4:2:0; reserve YUV 4:4:4 negotiation strictly for HEVC / AV1.
        ChromaFormat::Yuv420
    } else {
        offer
            .capabilities
            .supported_chroma_formats
            .iter()
            .copied()
            .find(|c| local_caps.supported_chroma_formats.contains(c))
            .unwrap_or(ChromaFormat::Yuv420)
    };
    let selected_bit_depth = offer
        .capabilities
        .supported_bit_depths
        .iter()
        .copied()
        .find(|d| local_caps.supported_bit_depths.contains(d))
        .unwrap_or(BitDepth::Bit8);
    let hdr_enabled = offer.capabilities.supports_hdr
        && local_caps.supports_hdr
        && selected_bit_depth == BitDepth::Bit10;
    let cursor_channel_enabled =
        offer.capabilities.supports_hardware_cursor && local_caps.supports_hardware_cursor;
    let ltr_enabled = offer.capabilities.supports_ltr
        && local_caps.supports_ltr
        && offer.capabilities.supports_ltr_recovery
        && local_caps.supports_ltr_recovery;

    StreamAccept {
        protocol_version: USP_VERSION,
        session_id: offer.session_id,
        stream_id: offer.stream_id,
        accepted: true,
        reject_reason: None,
        selected_mode: offer.preferred_mode,
        selected_transport,
        selected_video_codec,
        selected_cipher,
        receiver_udp_port,
        negotiated_width,
        negotiated_height,
        negotiated_fps,
        negotiated_mtu,
        negotiated_slices_per_frame: negotiated_slices,
        initial_key_epoch: 0,
        audio,
        capabilities: local_caps.clone(),
        selected_chroma,
        selected_bit_depth,
        hdr_enabled,
        cursor_channel_enabled,
        ltr_enabled,
    }
}

/// Converts a hardware [`HwChromaFormat`] to its USP wire [`ChromaFormat`].
#[inline]
pub const fn chroma_to_wire(chroma: HwChromaFormat) -> ChromaFormat {
    match chroma {
        HwChromaFormat::Yuv420 => ChromaFormat::Yuv420,
        HwChromaFormat::Yuv444 => ChromaFormat::Yuv444,
    }
}

/// Converts a USP wire [`ChromaFormat`] to a hardware [`HwChromaFormat`].
#[inline]
pub const fn wire_to_chroma(chroma: ChromaFormat) -> HwChromaFormat {
    match chroma {
        ChromaFormat::Yuv420 => HwChromaFormat::Yuv420,
        ChromaFormat::Yuv444 => HwChromaFormat::Yuv444,
    }
}

/// Converts a hardware [`HwBitDepth`] to its USP wire [`BitDepth`].
#[inline]
pub const fn bit_depth_to_wire(depth: HwBitDepth) -> BitDepth {
    match depth {
        HwBitDepth::Bit8 => BitDepth::Bit8,
        HwBitDepth::Bit10 => BitDepth::Bit10,
    }
}

/// Converts a USP wire [`BitDepth`] to a hardware [`HwBitDepth`].
#[inline]
pub const fn wire_to_bit_depth(depth: BitDepth) -> HwBitDepth {
    match depth {
        BitDepth::Bit8 => HwBitDepth::Bit8,
        BitDepth::Bit10 => HwBitDepth::Bit10,
    }
}

/// Converts a hardware [`VideoCodec`] to its USP wire [`CodecMode`].
#[inline]
pub const fn video_codec_to_wire(codec: VideoCodec) -> CodecMode {
    match codec {
        VideoCodec::Hevc => CodecMode::Hevc,
        VideoCodec::H264 => CodecMode::H264,
        VideoCodec::Av1 => CodecMode::Av1,
    }
}

/// Converts a USP wire [`CodecMode`] to a hardware [`VideoCodec`] if applicable.
#[inline]
pub const fn wire_to_video_codec(mode: CodecMode) -> Option<VideoCodec> {
    match mode {
        CodecMode::Hevc => Some(VideoCodec::Hevc),
        CodecMode::H264 => Some(VideoCodec::H264),
        CodecMode::Av1 => Some(VideoCodec::Av1),
        _ => None,
    }
}

/// Configuration for [`crate::UspSender`].
#[derive(Debug, Clone, Copy)]
pub struct SenderConfig {
    /// Active streaming mode (`HybridAdaptive`, `UltraLowLatencyVideo`, or `SharpDesktop`).
    pub mode: StreamMode,
    /// Display / stream width in pixels.
    pub width: u32,
    /// Display / stream height in pixels.
    pub height: u32,
    /// Target frame rate in Hz.
    pub fps: u32,
    /// Pixel format used by the hybrid desktop encoder (`Bgra8` or `Rgba8`).
    pub hybrid_pixel_format: HybridPixelFormat,
    /// Primary hardware video codec for `UltraLowLatencyVideo` and `HybridAdaptive` motion regions.
    pub video_codec: VideoCodec,
    /// 4-bit logical stream identifier (`0..=15`).
    pub stream_id: u8,
    /// Initial wire MTU in bytes (e.g. `1452` Ethernet LAN or `8952` Jumbo LAN).
    pub initial_mtu: usize,
    /// Maximum Cauchy RS source symbols `K` per frame (`1..=128`).
    pub max_fec_data_k: usize,
    /// Maximum Cauchy RS parity symbols `M` per frame (`0..=64`).
    pub max_fec_parity_m: usize,
    /// Optional minimum proactive FEC parity symbols `M` (`0` = pure zero-overhead on clean links).
    pub min_fec_parity_m: u8,
    /// Congestion controller & Gilbert-Elliott adaptive FEC configuration.
    pub cc: UspCcConfig,
    /// Long-Term Reference recovery state machine configuration.
    pub ltr: LtrConfig,
    /// `VSync` phase-locked loop configuration for capture pacing.
    pub vsync_pll: VsyncPllConfig,
    /// Hybrid desktop encoder configuration.
    pub hybrid: HybridConfig,
    /// Dedicated UDP thread polling strategy.
    pub poll_mode: PollMode,
    /// Enable microsecond departure-time pacing driven by `UspCc::target_bitrate_bps()`.
    pub enable_pacer: bool,
    /// UDP packet pool capacity (number of pre-allocated MTU buffers).
    pub pool_capacity: usize,
    /// Preferred sub-frame video slice count (`1..=16`, defaults to `4` for USP v2).
    pub preferred_slices_per_frame: u8,
    /// Preferred video chroma subsampling format (`Yuv420` default, or `Yuv444`).
    pub chroma_format: ChromaFormat,
    /// Preferred per-channel video bit depth (`Bit8` default, or `Bit10`).
    pub bit_depth: BitDepth,
    /// Whether to advertise HDR10 / Rec.2020 PQ signaling in `StreamOffer`.
    pub hdr: bool,
    /// Enable RFC 2198-style single-frame Audio RED (piggybacking the previous compressed audio
    /// frame inside each audio datagram for 0-RTT single-drop recovery with zero extra packets).
    pub enable_audio_red: bool,
    /// Set to `true` when video frames arrive already encoded as Annex-B H.264/HEVC from an
    /// external hardware pipeline (e.g. Android Enhanced Mode `MediaCodec` daemon) and are sent
    /// via [`crate::UspSender::send_preencoded_video_frame`] instead of an in-process encoder.
    pub external_video_encoder: bool,
}

impl SenderConfig {
    /// Creates a low-latency default sender configuration for `width x height @ fps` in `mode`.
    pub fn new(width: u32, height: u32, fps: u32, mode: StreamMode) -> Self {
        let mut hybrid = HybridConfig::default();
        if mode == StreamMode::SharpDesktop {
            hybrid.enable_video_routing = false;
        }
        Self {
            mode,
            width,
            height,
            fps,
            hybrid_pixel_format: HybridPixelFormat::Bgra8,
            video_codec: VideoCodec::Hevc,
            stream_id: 0,
            initial_mtu: SAFE_ETHERNET_MTU,
            max_fec_data_k: MAX_DATA_K,
            max_fec_parity_m: MAX_PARITY_M,
            min_fec_parity_m: 0,
            cc: UspCcConfig::default(),
            ltr: LtrConfig::default(),
            vsync_pll: VsyncPllConfig::for_refresh_hz(f64::from(fps.max(1))),
            hybrid,
            poll_mode: PollMode::Blocking {
                poll_timeout: Duration::from_millis(5),
            },
            enable_pacer: false,
            pool_capacity: 2048,
            preferred_slices_per_frame: DEFAULT_PREFERRED_SLICES_PER_FRAME,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: BitDepth::Bit8,
            hdr: false,
            enable_audio_red: false,
            external_video_encoder: false,
        }
    }

    /// Validates all sender configuration invariants.
    pub fn validate(&self) -> StreamResult<()> {
        if self.width < 16 || self.height < 16 || self.width > 16_384 || self.height > 16_384 {
            return Err(StreamError::InvalidConfig(
                "width and height must be in 16..=16384",
            ));
        }
        if self.fps == 0 || self.fps > 480 {
            return Err(StreamError::InvalidConfig("fps must be in 1..=480"));
        }
        if self.stream_id > MAX_STREAM_ID {
            return Err(StreamError::InvalidConfig("stream_id must be in 0..=15"));
        }
        if self.initial_mtu < 512 || self.initial_mtu > 9_000 {
            return Err(StreamError::InvalidConfig(
                "initial_mtu must be in 512..=9000",
            ));
        }
        if self.max_fec_data_k == 0 || self.max_fec_data_k > MAX_DATA_K {
            return Err(StreamError::InvalidConfig(
                "max_fec_data_k must be in 1..=128",
            ));
        }
        if self.max_fec_parity_m > MAX_PARITY_M {
            return Err(StreamError::InvalidConfig(
                "max_fec_parity_m must be in 0..=64",
            ));
        }
        if usize::from(self.min_fec_parity_m) > self.max_fec_parity_m {
            return Err(StreamError::InvalidConfig(
                "min_fec_parity_m cannot exceed max_fec_parity_m",
            ));
        }
        if self.preferred_slices_per_frame == 0
            || self.preferred_slices_per_frame > (MAX_SLICE_ID + 1)
        {
            return Err(StreamError::InvalidConfig(
                "preferred_slices_per_frame must be in 1..=16",
            ));
        }
        Ok(())
    }
}

/// Configuration for [`crate::UspReceiver`].
#[derive(Debug, Clone, Copy)]
pub struct ReceiverConfig {
    /// Active streaming mode (`HybridAdaptive`, `UltraLowLatencyVideo`, or `SharpDesktop`).
    pub mode: StreamMode,
    /// Expected framebuffer width in pixels.
    pub width: u32,
    /// Expected framebuffer height in pixels.
    pub height: u32,
    /// Expected display refresh rate in Hz (used to initialize `VsyncPll`).
    pub fps: u32,
    /// Persistent compositor pixel format (`Bgra8` or `Rgba8`).
    pub compositor_pixel_format: HybridPixelFormat,
    /// 4-bit logical stream identifier (`0..=15`).
    pub stream_id: u8,
    /// Number of concurrent frame ring slots in `FrameRingReassembler` (power of 2 in `2..=1024`).
    pub reassembler_slots: usize,
    /// Maximum expected symbol payload length in bytes (e.g. `1500` Ethernet or `8952` Jumbo).
    pub max_symbol_bytes: usize,
    /// Maximum FEC source symbols `K` (`1..=128`).
    pub max_fec_data_k: usize,
    /// Maximum FEC parity symbols `M` (`0..=64`).
    pub max_fec_parity_m: usize,
    /// Receiver-side congestion control & loss tracker configuration.
    pub cc: UspCcConfig,
    /// Receiver-side `VSync` PLL configuration.
    pub vsync_pll: VsyncPllConfig,
    /// Minimum interval between periodic `FeedbackAck` emissions when no frame/loss forces an immediate ACK.
    pub feedback_interval: Duration,
    /// Dedicated UDP thread polling strategy.
    pub poll_mode: PollMode,
    /// UDP packet pool capacity.
    pub pool_capacity: usize,
}

impl ReceiverConfig {
    /// Creates a low-latency default receiver configuration matching `width x height @ fps` in `mode`.
    pub fn new(width: u32, height: u32, fps: u32, mode: StreamMode) -> Self {
        Self {
            mode,
            width,
            height,
            fps,
            compositor_pixel_format: HybridPixelFormat::Bgra8,
            stream_id: 0,
            reassembler_slots: 64,
            max_symbol_bytes: 8_952,
            max_fec_data_k: MAX_DATA_K,
            max_fec_parity_m: MAX_PARITY_M,
            cc: UspCcConfig::default(),
            vsync_pll: VsyncPllConfig::for_refresh_hz(f64::from(fps.max(1))),
            feedback_interval: Duration::from_millis(5),
            poll_mode: PollMode::Blocking {
                poll_timeout: Duration::from_millis(5),
            },
            pool_capacity: 2048,
        }
    }

    /// Validates all receiver configuration invariants.
    pub fn validate(&self) -> StreamResult<()> {
        if self.width < 16 || self.height < 16 || self.width > 16_384 || self.height > 16_384 {
            return Err(StreamError::InvalidConfig(
                "width and height must be in 16..=16384",
            ));
        }
        if self.fps == 0 || self.fps > 480 {
            return Err(StreamError::InvalidConfig("fps must be in 1..=480"));
        }
        if self.stream_id > MAX_STREAM_ID {
            return Err(StreamError::InvalidConfig("stream_id must be in 0..=15"));
        }
        if !self.reassembler_slots.is_power_of_two()
            || self.reassembler_slots < 2
            || self.reassembler_slots > 1024
        {
            return Err(StreamError::InvalidConfig(
                "reassembler_slots must be a power of 2 in 2..=1024",
            ));
        }
        if self.max_symbol_bytes == 0 || self.max_symbol_bytes > usize::from(u16::MAX) {
            return Err(StreamError::InvalidConfig(
                "max_symbol_bytes must be in 1..=65535",
            ));
        }
        Ok(())
    }
}

/// Summary returned by [`crate::UspSender`] for every submitted frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SendFrameReport {
    /// 24-bit wire `frame_id` of the final USP block emitted for this frame (if any).
    pub frame_id: Option<u32>,
    /// `true` if the frame was static-idle (`0` bytes transmitted on the wire).
    pub is_idle: bool,
    /// Number of USP data + parity packets transmitted for this frame.
    pub packets_sent: usize,
    /// Number of Cauchy RS parity packets included in `packets_sent`.
    pub parity_packets_sent: usize,
    /// Total plaintext payload bytes transmitted across all packets of this frame.
    pub payload_bytes: usize,
    /// Total encrypted wire bytes (including 16B header + 16B AEAD tag per packet).
    pub wire_bytes: usize,
    /// Number of `BlitOp` scroll records transmitted.
    pub blit_count: usize,
    /// Number of lossless 4:4:4 `DamageTile` patches transmitted.
    pub damage_tile_count: usize,
    /// `true` if this frame carried a hardware video keyframe/IDR.
    pub is_keyframe: bool,
    /// `true` if this video frame honored an `LtrController` `RecoverFromLtr` directive.
    pub is_ltr_recovery: bool,
    /// Number of consecutive USP FEC blocks emitted for this frame (`>= 2` on oversized IDR/tile splits).
    pub blocks_sent: usize,
    /// Encode duration in microseconds.
    pub encode_us: u64,
}

/// Cumulative telemetry snapshot for [`crate::UspSender`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SenderStats {
    /// Total frames submitted to the sender.
    pub frames_submitted: u64,
    /// Captures skipped because the receiver reported sustained decode backlog.
    pub decode_backpressure_skips: u64,
    /// Captures deferred before encoding because the WAN transmit queue was full.
    pub wan_queue_skips: u64,
    /// Verified rate-control skips without reference loss.
    pub clean_encoder_skips: u64,
    /// Last bitrate requested of the encoder, including local backlog limits.
    pub encoder_bitrate_bps: u64,
    /// Static-idle frames that emitted zero wire bytes.
    pub idle_frames: u64,
    /// Hybrid desktop frames transmitted (`BlitOp` / `DamageTile`).
    pub hybrid_frames_sent: u64,
    /// Hardware/synthetic video frames transmitted (`VideoSlice`).
    pub video_frames_sent: u64,
    /// Complete encoded video keyframes, independent of recovery reason.
    pub video_keyframes_sent: u64,
    /// Committed multi-block lossless desktop keyframes.
    pub desktop_keyframes_sent: u64,
    /// Video frames split cleanly across multiple consecutive `VideoSlice` FEC blocks.
    pub video_multi_block_frames: u64,
    /// Audio frames transmitted (`PacketType::AudioFrame`).
    pub audio_frames_sent: u64,
    /// Compact 16-byte hardware cursor move packets transmitted (`0` screen bytes).
    pub cursor_moves_sent: u64,
    /// Cursor shape bitmap packets transmitted on LRU cache misses.
    pub cursor_shapes_sent: u64,
    /// Redundant cursor shape uploads suppressed by the sender LRU cache.
    pub cursor_cache_hits: u64,
    /// Total media packets transmitted (source + parity).
    pub packets_sent: u64,
    /// Total Cauchy RS parity packets transmitted.
    pub fec_parity_packets_sent: u64,
    /// Total plaintext payload bytes transmitted.
    pub payload_bytes_sent: u64,
    /// Total encrypted wire bytes transmitted (`payload + 32B` per packet).
    pub wire_bytes_sent: u64,
    /// Total `FeedbackAck` packets processed from the receiver.
    pub feedback_acks_received: u64,
    /// Total `ControlSync` packets processed from the receiver.
    pub control_syncs_received: u64,
    /// Current target media bitrate recommended by `UspCc` (bits/sec).
    pub target_bitrate_bps: u64,
    /// Most recent `parity_m` applied to a transmitted FEC block.
    pub last_fec_parity_m: u8,
    /// Number of LTR recovery directives issued without falling back to IDR.
    pub ltr_recoveries: u64,
    /// Number of IDR fallback directives issued.
    pub idr_fallbacks: u64,
    /// Number of LTR anchor frames confirmed by the receiver.
    pub ltr_confirmations: u64,
    /// Current `VSync` PLL recommended capture interval in microseconds.
    pub vsync_capture_interval_us: f64,
    /// Live snapshot of the sender's congestion controller.
    pub cc: CcSnapshot,
    /// Underlying transport telemetry.
    pub transport: TelemetrySnapshot,
}

/// Cumulative telemetry snapshot for [`crate::UspReceiver`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReceiverStats {
    /// Total authenticated media packets processed.
    pub packets_received: u64,
    /// Total frames reassembled (`FrameReady` events).
    pub frames_completed: u64,
    /// Hybrid desktop frames applied to the persistent `Compositor`.
    pub hybrid_frames_applied: u64,
    /// Video frames decoded by the `HardwareVideoDecoder`.
    pub video_frames_decoded: u64,
    /// Multi-block oversized video frames reassembled cleanly before decode.
    pub video_multi_block_frames_reassembled: u64,
    /// Audio frames decoded from `PacketType::AudioFrame`.
    pub audio_frames_received: u64,
    /// Audio frames synthesized via deterministic PLC after packet loss.
    pub audio_plc_frames: u64,
    /// Hardware cursor updates processed from `PacketType::CursorShape`.
    pub cursor_updates_received: u64,
    /// Latest EWMA-smoothed audio-vs-video `capture_ts_us` skew in microseconds.
    pub av_sync_skew_us: f64,
    /// Peak absolute audio-vs-video skew observed in microseconds.
    pub av_sync_max_abs_skew_us: u64,
    /// Total `FeedbackAck` packets transmitted back to the sender.
    pub feedback_acks_sent: u64,
    /// Total `ControlSync` packets transmitted back to the sender.
    pub control_syncs_sent: u64,
    /// Whether the receiver `VSync` PLL is currently locked.
    pub vsync_locked: bool,
    /// Latest filtered `VSync` PLL phase error in microseconds.
    pub vsync_phase_error_us: f64,
    /// Receiver congestion controller snapshot.
    pub cc: CcSnapshot,
    /// Reassembler + 0-RTT FEC recovery statistics.
    pub reassembler: ReassemblerStats,
    /// Underlying transport telemetry.
    pub transport: TelemetrySnapshot,
}
