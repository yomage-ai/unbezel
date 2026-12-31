//! Production USP v1 [`UspSender`] composing hybrid 4:4:4 desktop coding, hardware video
//! encoding, Cauchy RS FEC packetization, 0-RTT AEAD UDP transport, `UspCc`, `LtrController`,
//! and `VsyncPll`.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use unbezel_stream_core::{
    DecoderFeedback, EncodeDirective, LinkProfile, LtrController, SendTimestampTracker, UspCc,
    VsyncPll, VsyncPllSnapshot, frame_id_wrapping_add,
};
use unbezel_stream_hw::{
    CapturedFrame, CpuFrameSurface, HardwareVideoEncoder, PixelFormat as HwPixelFormat,
    monotonic_now_us,
};
use unbezel_stream_hybrid::{
    FramePlan, HybridEncoder,
    compositor::CursorShape,
    scroll::MoveRect as HybridMoveRect,
    tile::{FrameView as HybridFrameView, PixelFormat as HybridPixelFormat, Rect as HybridRect},
};
use unbezel_stream_proto::{
    CONTROL_SYNC_LEN, CodecMode, ControlSync, FeedbackAck, FeedbackFlags, HEADER_LEN,
    MEDIA_OVERHEAD_LEN, PacketFlags, PacketHeader, PacketType, StreamMode, decode_control_sync,
    decode_feedback_ack, decode_header, encode_control_sync_into, frame_id_wrapping_sub,
};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MediaDatagramTransport, MicrosecondPacer, MtuConfig, NoopPacer, PacerHook,
    ReceivedPacket, SessionRole, UdpMediaTransport, UdpTransportConfig,
};

use crate::audio::{
    AUDIO_FLAG_HAS_RED, AUDIO_FLAG_NONE, AUDIO_FRAME_HDR_LEN, AUDIO_RED_SUBHDR_LEN,
    AUDIO_SAMPLE_RATE_HZ, AUDIO_SAMPLE_RATE_KHZ, AudioCodec, AudioCodecTag, AudioFrameHeader,
    ImaAdpcmAudioCodec, MAX_AUDIO_CHANNELS, MAX_AUDIO_FRAME_SAMPLES, OpusAudioCodec,
    Pcm16AudioCodec, SendAudioReport, encode_audio_header_into, encode_audio_red_subhdr_into,
};
use crate::cursor::{
    CURSOR_MOVE_LEN, CursorSenderCache, SendCursorReport, compress_cursor_bgra_into,
    encode_cursor_move_into, encode_cursor_shape_into, validate_cursor_shape,
};
use crate::error::{StreamError, StreamResult};
use crate::packetizer::{
    FramePacketizer, encode_hybrid_blits, encode_hybrid_tiles, send_usp_packet,
    send_usp_packet_until, split_annexb_into_blocks, split_encoded_tiles_into_batches,
};
use crate::session::{
    SendFrameReport, SenderConfig, SenderStats, SessionCredentials, video_codec_to_wire,
};

/// Dedicated 4-bit wire `slice_id` domain tag for low-latency `PacketType::AudioFrame` packets
/// (provides deterministic AEAD nonce domain separation from video/hybrid `slice_id`s `0..=13`).
const AUDIO_WIRE_SLICE_ID: u8 = 14;
/// Dedicated 4-bit wire `slice_id` domain tag for hardware `PacketType::CursorShape` packets.
const CURSOR_WIRE_SLICE_ID: u8 = 15;

/// Bounded capacity of the sender's pre-allocated plaintext hybrid desktop symbol retransmit ring
/// (holds up to 3 full `MAX_FEC_DATA_K = 128` blocks with zero hot-path allocations).
const HYBRID_RETX_CACHE_SLOTS: usize = 384;
/// Maximum retransmissions permitted per cached `(frame_id, sym_idx)` symbol to prevent NACK loops.
const MAX_RETX_PER_SYMBOL: u8 = 2;
/// Maximum packets retransmitted in response to a single `ControlSync::Nack` packet (anti-amplification).
const MAX_RETX_PER_NACK: usize = 32;
/// Minimum interval between consecutive retransmissions of the same symbol (microseconds).
const MIN_RETX_INTERVAL_US: u64 = 2_000;
/// Maximum monotonic packet-sequence distance across ALL traffic types before a cached hybrid
/// symbol is evicted so a 16-bit `packet_seq` wraparound can NEVER repeat an AEAD nonce (RFC §3.3).
const HYBRID_RETX_MAX_TX_SEQ_AGE: u64 = 32_768;
/// Total TX queue/pool backpressure budget shared across all NACK retransmissions in one feedback
/// poll round so saturated transports never stall past the 15 ms LAN / 40 ms WAN deadlines.
const HYBRID_RETX_SEND_BUDGET: Duration = Duration::from_millis(2);

#[derive(Debug, Clone, Copy)]
struct RetxSlotMeta {
    valid: bool,
    frame_id: u32,
    sym_idx: u8,
    data_k: u8,
    parity_m: u8,
    slice_id: u8,
    key_epoch: u8,
    transport_epoch_gen: u64,
    packet_type: PacketType,
    codec_mode: CodecMode,
    flags: PacketFlags,
    capture_ts_us: u32,
    payload_len: u16,
    inserted_tx_seq: u64,
    retx_count: u8,
    last_retx_ts_us: u64,
}

impl Default for RetxSlotMeta {
    fn default() -> Self {
        Self {
            valid: false,
            frame_id: 0,
            sym_idx: 0,
            data_k: 0,
            parity_m: 0,
            slice_id: 0,
            key_epoch: 0,
            transport_epoch_gen: 0,
            packet_type: PacketType::DamageTile,
            codec_mode: CodecMode::YCoCgRLossless,
            flags: PacketFlags::EMPTY,
            capture_ts_us: 0,
            payload_len: 0,
            inserted_tx_seq: 0,
            retx_count: 0,
            last_retx_ts_us: 0,
        }
    }
}

/// Bounded pre-allocated ring buffer storing **plaintext** (pre-encryption) hybrid desktop source
/// symbols (`BlitOp` / `DamageTile`) for selective NACK retransmission.
///
/// SECURITY (RFC §3.3): NEVER caches ciphertext — every retransmission assigns a fresh monotonic
/// `packet_seq` and passes plaintext through `transport.send_packet(...)` so the TX AEAD cipher
/// seals it with a brand-new 12-byte nonce that also advances cleanly past the 64-packet
/// receiver `ReplayWindow`.
struct HybridRetransmitCache {
    slot_stride: usize,
    cursor: usize,
    meta: Vec<RetxSlotMeta>,
    storage: Vec<u8>,
}

impl HybridRetransmitCache {
    fn new(slot_count: usize, slot_stride: usize) -> Self {
        let stride = slot_stride.max(64);
        Self {
            slot_stride: stride,
            cursor: 0,
            meta: vec![RetxSlotMeta::default(); slot_count],
            storage: vec![0u8; slot_count * stride],
        }
    }

    fn clear(&mut self) {
        for m in &mut self.meta {
            m.valid = false;
        }
        self.cursor = 0;
    }

    #[inline]
    fn insert(
        &mut self,
        hdr: &PacketHeader,
        plaintext_payload: &[u8],
        inserted_tx_seq: u64,
        key_epoch: u8,
        transport_epoch_gen: u64,
    ) {
        if plaintext_payload.len() > self.slot_stride
            || u16::try_from(plaintext_payload.len()).is_err()
            || !matches!(hdr.packet_type, PacketType::BlitOp | PacketType::DamageTile)
        {
            return;
        }
        let idx = self.cursor;
        self.cursor += 1;
        if self.cursor >= self.meta.len() {
            self.cursor = 0;
        }
        let off = idx * self.slot_stride;
        self.storage[off..off + plaintext_payload.len()].copy_from_slice(plaintext_payload);
        self.meta[idx] = RetxSlotMeta {
            valid: true,
            frame_id: hdr.frame_id & unbezel_stream_proto::FRAME_ID_MASK,
            sym_idx: hdr.sym_idx,
            data_k: hdr.data_k,
            parity_m: hdr.parity_m,
            slice_id: hdr.slice_id,
            key_epoch,
            transport_epoch_gen,
            packet_type: hdr.packet_type,
            codec_mode: hdr.codec_mode,
            flags: hdr.flags.without(PacketFlags::ENCRYPTED),
            capture_ts_us: hdr.capture_ts_us,
            payload_len: plaintext_payload.len() as u16,
            inserted_tx_seq,
            retx_count: 0,
            last_retx_ts_us: 0,
        };
    }

    #[inline]
    fn payload(&self, idx: usize) -> &[u8] {
        let len = usize::from(self.meta[idx].payload_len);
        let off = idx * self.slot_stride;
        &self.storage[off..off + len]
    }
}

/// A successful datagram send is not a delivery confirmation. Keep one
/// deadline for the latest configuration, including failed local sends.
#[derive(Clone, Copy, Debug)]
struct ResolutionRetry {
    deadline_us: u64,
    interval_us: u64,
    // A valid SACK may cross the next retry on high-latency links.
    attempts: [Option<u16>; 2],
}

/// Pre-allocated single-frame Audio RED cache holding the immediately preceding compressed frame.
struct PrevAudioRedFrame {
    valid: bool,
    seq: u16,
    codec: AudioCodecTag,
    channels: u8,
    sample_rate_khz: u8,
    frame_samples: u16,
    len: usize,
    bytes: Vec<u8>,
}

impl PrevAudioRedFrame {
    fn new() -> Self {
        Self {
            valid: false,
            seq: 0,
            codec: AudioCodecTag::Opus,
            channels: 0,
            sample_rate_khz: 0,
            frame_samples: 0,
            len: 0,
            bytes: vec![0u8; 2048],
        }
    }

    fn clear(&mut self) {
        self.valid = false;
        self.len = 0;
    }
}

/// A local pacer can hide a bottleneck from delay-based CC. Limit source
/// production only after repeated backlog with fresh delivery samples. Leave
/// the transport rate unchanged so queued data drains and probes can recover.
#[derive(Default)]
struct WanMediaBudget {
    last_us: Option<u64>,
    congested: bool,
    peak_queued: usize,
    last_relay_bytes: Option<u64>,
    limit: Option<u64>,
    video_probe: Option<u64>,
}

impl WanMediaBudget {
    // Polling feedback immediately after enqueue sees our own fresh burst.
    // Only packets still present at the next capture indicate a backlog.
    fn begin_capture(&mut self, queued: usize) {
        self.peak_queued = self.peak_queued.max(queued);
    }

    fn observe(
        &mut self,
        now: u64,
        delivered: u64,
        target: u64,
        floor: u64,
        relay_bytes: Option<u64>,
    ) {
        let elapsed = self
            .last_us
            .map_or(u64::MAX, |last| now.saturating_sub(last));
        if elapsed < 200_000 || delivered == 0 {
            return;
        }
        self.last_us = Some(now);
        // A relay may accept packets faster than it can forward them. A
        // locally empty queue then hides sustained oversupply downstream.
        // Compare two complete windows, never application-limited text alone.
        let relay_overfed = relay_bytes
            .zip(self.last_relay_bytes)
            .is_some_and(|(total, prev)| {
                let offered = total.saturating_sub(prev).saturating_mul(8_000_000) / elapsed;
                elapsed < 1_000_000 && offered > delivered.max(floor) * 5 / 4
            });
        self.last_relay_bytes = relay_bytes;
        let queued = std::mem::take(&mut self.peak_queued);
        let pressure =
            (relay_overfed || (queued >= 12 && delivered >= floor)) && delivered < target * 3 / 4;
        if pressure && self.congested && elapsed < 1_000_000 {
            // One delivery sample can straddle a scene cut or IDR burst.
            // A large downward step fills the hardware encoder's leaky
            // bucket for many frames. Bound each *local* cut to 20% per
            // window. A lower network CC target still applies immediately.
            let step = self.video_target(target) * 4 / 5;
            self.limit = Some((delivered * 9 / 10).max(step).max(floor));
        } else if !pressure && let Some(limit) = self.limit {
            let next = limit + (limit / 16).max(200_000);
            self.limit = (elapsed < 1_000_000 && next < target).then_some(next);
        }
        // A text-only interval can leave the CC target far above the last
        // *tested* throughput. Don't spend that entire headroom on the first
        // full-motion burst. Probe progressively when video fills the link,
        // without limiting the pacer, lossless tiles or low-rate recovery.
        if let Some(probe) = self.video_probe {
            let cap = self.apply(target);
            let next = if !pressure && delivered >= probe * 3 / 4 {
                probe + (probe / 16).max(200_000)
            } else {
                probe
            };
            self.video_probe = Some(next.min(cap).max(floor));
        }
        self.congested = pressure;
    }

    fn video_target(&self, target: u64) -> u64 {
        self.apply(self.video_probe.unwrap_or(target).min(target))
    }

    fn apply(&self, target: u64) -> u64 {
        self.limit.map_or(target, |limit| target.min(limit))
    }

    // The QUIC receive rate includes lossless updates and FEC. Spending
    // the entire probed wire rate again on H.26x bursts starves those
    // packets on mixed desktop/video transitions. Apply the reservation
    // only to the probe, never compound it with a lower CC/local cap.
    fn hybrid_quic_video_target(&self, target: u64, overhead: f64) -> u64 {
        let probe = self.video_probe.map_or(target, |rate| {
            (rate as f64 / (1.0 + overhead.clamp(0.0, 1.0))) as u64
        });
        self.apply(probe.min(target))
    }
}

/// Unified USP v1 media sender supporting `HybridAdaptive`, `UltraLowLatencyVideo`, and
/// `SharpDesktop` modes over encrypted UDP or QUIC datagrams.
pub struct UspSender {
    config: SenderConfig,
    transport: Arc<dyn MediaDatagramTransport>,
    udp: Option<Arc<UdpMediaTransport>>,
    local_addr: Option<SocketAddr>,
    pacer: Option<Arc<MicrosecondPacer>>,
    hybrid: Option<HybridEncoder>,
    video_encoder: Option<Box<dyn HardwareVideoEncoder>>,
    packetizer: FramePacketizer,
    cc: UspCc,
    twcc: SendTimestampTracker,
    last_twcc_rtt_us: Option<u64>,
    decode_skip_counter: u64,
    decode_backpressure_skips: u64,
    wan_queue_skips: u64,
    clean_encoder_skips: u64,
    ltr: LtrController,
    vsync_pll: VsyncPll,

    // Wire counters & feedback state:
    next_frame_id: u32,
    next_packet_seq: u16,
    tx_seq_counter: u64,
    tx_key_epoch: u8,
    pending_hybrid_keyframe: bool,
    keyframe_request_taken: bool,
    peer_requested_repair: bool,
    repair_retry_us: u64,
    deferred_capture: bool,
    // A clean VBV skip left the planner ahead of the displayed canvas. Until
    // full-frame video succeeds, never reuse that plan for a delta or settle.
    retry_full_video: bool,
    hybrid_prev_stale: bool,
    settled_bgra_valid: bool,
    settle_idle_ticks: u16,
    small_dirty_while_stale: u16,
    last_sack_high: Option<u16>,
    last_cc_feedback_sig: Option<(Option<u16>, u32, i32, u32, bool)>,
    last_raw_owd_us: i32,
    last_cal_owd_us: u32,
    last_sender_jitter_us: u32,
    last_recv_rate_kbps: u32,
    media_budget: WanMediaBudget,
    last_congestion_warning: bool,
    last_encoder_bitrate_bps: u64,
    last_fec_parity_m: u8,
    ltr_native_recovery: bool,
    ltr_native_from_encoder: bool,
    last_ltr_recovery: Option<(u32, u8)>,
    source_scale_x100: u16,
    resolution_changed_ever: bool,
    pending_resolution_sync: bool,
    resolution_retry: Option<ResolutionRetry>,
    shutdown_called: bool,

    // Decoupled low-latency audio track state (zero steady-state alloc):
    audio_codec_tag: AudioCodecTag,
    audio_pcm_codec: Pcm16AudioCodec,
    audio_adpcm_codec: ImaAdpcmAudioCodec,
    audio_opus_codec: Option<OpusAudioCodec>,
    audio_red_enabled: bool,
    audio_red_prev: PrevAudioRedFrame,
    audio_primary_scratch: Vec<u8>,
    audio_seq: u16,
    audio_frame_id: u32,
    audio_payload_buf: Vec<u8>,

    // Decoupled hardware cursor track state (zero steady-state alloc):
    cursor_cache: CursorSenderCache,
    cursor_frame_id: u32,
    cursor_rle_buf: Vec<u8>,
    cursor_wire_buf: Vec<u8>,

    // Reusable buffers (avoid steady-state heap churn):
    blit_payload_buf: Vec<u8>,
    tile_payload_buf: Vec<u8>,
    hybrid_roi_buf: Vec<HybridRect>,
    hybrid_dirty_rects_buf: Vec<HybridRect>,
    hybrid_retx_cache: HybridRetransmitCache,
    active_hybrid_roi_sent: bool,
    last_video_clean_vbv_drop: bool,
    bgra_scratch: Vec<u8>,
    rx_batch: Vec<ReceivedPacket>,
    video_block_ranges: Vec<(usize, usize)>,
    video_chunk_plan: Vec<(usize, usize, usize, bool)>,

    // Telemetry counters:
    frames_submitted: u64,
    idle_frames: u64,
    hybrid_frames_sent: u64,
    video_frames_sent: u64,
    video_keyframes_sent: u64,
    desktop_keyframes_sent: u64,
    video_multi_block_frames: u64,
    audio_frames_sent: u64,
    cursor_moves_sent: u64,
    cursor_shapes_sent: u64,
    packets_sent: u64,
    fec_parity_packets_sent: u64,
    payload_bytes_sent: u64,
    wire_bytes_sent: u64,
    feedback_acks_received: u64,
    control_syncs_received: u64,
    nack_retransmits_sent: u64,
}

impl fmt::Debug for UspSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UspSender")
            .field("mode", &self.config.mode)
            .field("width", &self.config.width)
            .field("height", &self.config.height)
            .field("stream_id", &self.config.stream_id)
            .field("local_addr", &self.local_addr)
            .field("next_frame_id", &self.next_frame_id)
            .field("target_bitrate_bps", &self.cc.target_bitrate_bps())
            .finish_non_exhaustive()
    }
}

impl UspSender {
    /// Performs 0-RTT HKDF-SHA256 key derivation from `creds`, binds a tuned raw UDP socket at
    /// `bind_addr` targeting `peer_addr`, and builds a ready-to-stream [`UspSender`].
    pub fn bind_udp(
        config: SenderConfig,
        creds: &SessionCredentials,
        bind_addr: SocketAddr,
        peer_addr: SocketAddr,
        video_encoder: Option<Box<dyn HardwareVideoEncoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        let cipher = creds.derive_cipher(SessionRole::Initiator)?;
        let (pacer_opt, pacer_hook): (Option<Arc<MicrosecondPacer>>, Arc<dyn PacerHook>) =
            if config.enable_pacer {
                let initial_pace = (config.cc.initial_bitrate_bps * 135) / 100;
                let p = Arc::new(MicrosecondPacer::new(initial_pace, 2_000));
                let hook: Arc<dyn PacerHook> = Arc::clone(&p) as Arc<dyn PacerHook>;
                (Some(p), hook)
            } else {
                (None, Arc::new(NoopPacer))
            };

        let mut udp_cfg = UdpTransportConfig::new(bind_addr, peer_addr);
        udp_cfg.poll_mode = config.poll_mode;
        udp_cfg.pool_capacity = config.pool_capacity;
        udp_cfg.tx_queue_capacity = udp_cfg.tx_queue_capacity.max(config.pool_capacity);
        udp_cfg.rx_queue_capacity = udp_cfg.rx_queue_capacity.max(config.pool_capacity);
        udp_cfg.pool_buf_size = config.initial_mtu.max(LAN_JUMBO_MTU_BYTES);
        udp_cfg.pacer = pacer_hook;
        udp_cfg.mtu = MtuConfig {
            initial_mtu: config.initial_mtu,
            ..MtuConfig::default()
        };

        let udp = Arc::new(UdpMediaTransport::bind(udp_cfg, cipher)?);
        let local_addr = udp.local_addr();
        let transport: Arc<dyn MediaDatagramTransport> =
            Arc::clone(&udp) as Arc<dyn MediaDatagramTransport>;
        let mut sender = Self::with_transport(config, transport, pacer_opt, video_encoder)?;
        sender.udp = Some(udp);
        sender.local_addr = Some(local_addr);
        Ok(sender)
    }

    /// Constructs a [`UspSender`] over any pre-bound [`MediaDatagramTransport`] (raw UDP,
    /// QUIC datagram fallback, or [`crate::ChaosTransport`]).
    #[allow(clippy::too_many_lines)]
    pub fn with_transport(
        config: SenderConfig,
        transport: Arc<dyn MediaDatagramTransport>,
        pacer: Option<Arc<MicrosecondPacer>>,
        video_encoder: Option<Box<dyn HardwareVideoEncoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        if config.mode == StreamMode::UltraLowLatencyVideo
            && video_encoder.is_none()
            && !config.external_video_encoder
        {
            return Err(StreamError::MissingVideoEncoder);
        }

        let max_sym_bytes = transport
            .max_datagram_payload()
            .max(config.initial_mtu)
            .min(LAN_JUMBO_MTU_BYTES);
        let packetizer = FramePacketizer::new(
            config.max_fec_data_k,
            config.max_fec_parity_m,
            max_sym_bytes,
        )?;
        let max_single_tile_area = ((packetizer
            .max_frame_payload_bytes(transport.as_ref())
            .saturating_sub(64))
            / 4)
        .max(1024) as u64;
        let hybrid = build_hybrid_encoder(&config, video_encoder.is_some(), max_single_tile_area)?;

        let mut cc_cfg = config.cc;
        cc_cfg.loss_tracker.reorder_window = cc_cfg.loss_tracker.reorder_window.min(12);
        let cc = UspCc::new(cc_cfg);
        let initial_bitrate = cc.target_bitrate_bps();
        let initial_encoder_bitrate = video_encoder
            .as_ref()
            .map_or(initial_bitrate, |e| u64::from(e.config().bitrate_bps));

        let hw_ltr_slots = video_encoder
            .as_ref()
            .filter(|e| e.supports_native_ltr())
            .map_or(0, |e| e.max_ltr_slots());
        let ltr_native_recovery = hw_ltr_slots > 0;
        let mut ltr_cfg = config.ltr;
        if ltr_native_recovery {
            ltr_cfg.slot_count = ltr_cfg.slot_count.min(hw_ltr_slots).max(1);
        }
        Ok(Self {
            config,
            transport,
            udp: None,
            local_addr: None,
            pacer,
            hybrid,
            video_encoder,
            packetizer,
            cc,
            twcc: SendTimestampTracker::new(),
            last_twcc_rtt_us: None,
            decode_skip_counter: 0,
            decode_backpressure_skips: 0,
            wan_queue_skips: 0,
            clean_encoder_skips: 0,
            ltr: LtrController::new(ltr_cfg),
            vsync_pll: VsyncPll::new(config.vsync_pll),
            next_frame_id: 0,
            next_packet_seq: 0,
            tx_seq_counter: 0,
            tx_key_epoch: 0,
            pending_hybrid_keyframe: true,
            keyframe_request_taken: false,
            peer_requested_repair: false,
            repair_retry_us: 0,
            deferred_capture: false,
            retry_full_video: false,
            hybrid_prev_stale: false,
            settled_bgra_valid: false,
            settle_idle_ticks: 0,
            small_dirty_while_stale: 0,
            last_sack_high: None,
            last_cc_feedback_sig: None,
            last_raw_owd_us: 0,
            last_cal_owd_us: 0,
            last_sender_jitter_us: 0,
            last_recv_rate_kbps: 0,
            media_budget: WanMediaBudget {
                video_probe: (config.cc.profile == LinkProfile::WanRelay)
                    .then_some(initial_bitrate),
                ..WanMediaBudget::default()
            },
            last_congestion_warning: false,
            last_encoder_bitrate_bps: initial_encoder_bitrate,
            last_fec_parity_m: config.min_fec_parity_m,
            ltr_native_recovery,
            ltr_native_from_encoder: ltr_native_recovery,
            last_ltr_recovery: None,
            source_scale_x100: 100,
            resolution_changed_ever: false,
            pending_resolution_sync: false,
            resolution_retry: None,
            shutdown_called: false,
            audio_codec_tag: AudioCodecTag::Opus,
            audio_pcm_codec: Pcm16AudioCodec,
            audio_adpcm_codec: ImaAdpcmAudioCodec::new(),
            audio_opus_codec: Some(OpusAudioCodec::default()),
            audio_red_enabled: config.enable_audio_red,
            audio_red_prev: PrevAudioRedFrame::new(),
            audio_primary_scratch: vec![0u8; 2048],
            audio_seq: 0,
            audio_frame_id: 0,
            audio_payload_buf: vec![0u8; 4096],
            cursor_cache: CursorSenderCache::default(),
            cursor_frame_id: 0,
            cursor_rle_buf: Vec::with_capacity(4096),
            cursor_wire_buf: Vec::with_capacity(4096),
            blit_payload_buf: Vec::with_capacity(512),
            tile_payload_buf: Vec::with_capacity(65_536),
            hybrid_roi_buf: Vec::with_capacity(8),
            hybrid_dirty_rects_buf: Vec::with_capacity(16),
            hybrid_retx_cache: HybridRetransmitCache::new(HYBRID_RETX_CACHE_SLOTS, max_sym_bytes),
            active_hybrid_roi_sent: false,
            last_video_clean_vbv_drop: false,
            bgra_scratch: Vec::new(),
            rx_batch: Vec::with_capacity(64),
            video_block_ranges: Vec::with_capacity(8),
            video_chunk_plan: Vec::with_capacity(16),
            frames_submitted: 0,
            idle_frames: 0,
            hybrid_frames_sent: 0,
            video_frames_sent: 0,
            video_keyframes_sent: 0,
            desktop_keyframes_sent: 0,
            video_multi_block_frames: 0,
            audio_frames_sent: 0,
            cursor_moves_sent: 0,
            cursor_shapes_sent: 0,
            packets_sent: 0,
            fec_parity_packets_sent: 0,
            payload_bytes_sent: 0,
            wire_bytes_sent: 0,
            feedback_acks_received: 0,
            control_syncs_received: 0,
            nack_retransmits_sent: 0,
        })
    }

    /// Returns the bound UDP socket address when created via [`Self::bind_udp`].
    #[inline]
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Updates the remote peer UDP socket address after receiving `StreamAccept` (RFC §6).
    pub fn set_peer_addr(&self, addr: SocketAddr) {
        if let Some(udp) = self.udp.as_ref() {
            udp.set_peer_addr(addr);
        }
    }

    /// Returns the latest TWCC-calibrated transport RTT in microseconds (excluding sender encode
    /// delay), if a `FeedbackAck` matched a recently transmitted packet sequence.
    #[inline]
    pub const fn last_twcc_rtt_us(&self) -> Option<u64> {
        self.last_twcc_rtt_us
    }

    /// Returns the current transmit pacer ceiling in bits per second, if a pacer is attached.
    #[inline]
    pub fn pacer_target_bps(&self) -> Option<u64> {
        self.pacer.as_deref().map(MicrosecondPacer::target_bps)
    }

    /// Returns the latest sender-side CC feedback calibration snapshot:
    /// `(raw_owd_us, calibrated_owd_us, subtracted_sender_jitter_us, recv_rate_kbps, congestion_warning)`.
    #[inline]
    pub const fn last_feedback_diag(&self) -> (i32, u32, u32, u32, bool) {
        (
            self.last_raw_owd_us,
            self.last_cal_owd_us,
            self.last_sender_jitter_us,
            self.last_recv_rate_kbps,
            self.last_congestion_warning,
        )
    }

    /// Returns the recommended frame-rate divisor driven by receiver `decode_queue_depth` backpressure
    /// (`1` = full rate, `2..=4` = receiver decoder congested).
    #[inline]
    pub const fn recommended_fps_divisor(&self) -> u8 {
        self.cc.recommended_fps_divisor()
    }

    /// Returns the current `VSync` PLL-adjusted sender capture interval in microseconds.
    #[inline]
    pub fn vsync_capture_interval_us(&self) -> f64 {
        self.vsync_pll.snapshot().capture_interval_us
    }

    /// Returns `true` when the caller should skip submitting the current non-keyframe capture
    /// to relieve sustained receiver decode backlog (`FeedbackAck::decode_queue_depth`).
    ///
    /// Never skips pending keyframes or LTR recovery frames.
    pub fn should_skip_frame_for_decode_backpressure(&mut self) -> bool {
        let divisor = self.cc.recommended_fps_divisor();
        if divisor <= 1 || self.pending_hybrid_keyframe || self.ltr.recovery_pending() {
            self.decode_skip_counter = 0;
            return false;
        }
        let step = self.decode_skip_counter;
        self.decode_skip_counter = self.decode_skip_counter.wrapping_add(1);
        let skip = !step.is_multiple_of(u64::from(divisor));
        if skip {
            self.decode_backpressure_skips = self.decode_backpressure_skips.saturating_add(1);
        }
        skip
    }

    /// Marks that a non-idle captured frame was skipped before submission (e.g. due to decode
    /// backpressure pacing), invalidating cached BGRA scratch and arming a full-frame recovery
    /// readback/scan on the next capture (even if OS capture reports `is_idle`).
    pub fn on_capture_skipped(&mut self) {
        self.settled_bgra_valid = false;
        self.deferred_capture = true;
    }

    /// Reserves and advances both the 16-bit wire `packet_seq` and the monotonic 64-bit
    /// `tx_seq_counter` BEFORE passing a packet to transport, ensuring failed sends never
    /// reuse a sequence number or AEAD nonce.
    #[inline]
    fn alloc_tx_seq(&mut self) -> (u16, u64) {
        let seq = self.next_packet_seq;
        let full = self.tx_seq_counter;
        self.next_packet_seq = seq.wrapping_add(1);
        self.tx_seq_counter = full.wrapping_add(1);
        (seq, full)
    }

    /// Advances `tx_seq_counter` by the exact number of wire sequence numbers consumed by
    /// `FramePacketizer` since `seq_before` (must be called unconditionally, including on error).
    #[inline]
    fn advance_tx_seq_counter_by_wrap(&mut self, seq_before: u16) {
        let delta = u64::from(self.next_packet_seq.wrapping_sub(seq_before));
        self.tx_seq_counter = self.tx_seq_counter.wrapping_add(delta);
    }

    /// Returns a reference to the underlying datagram transport.
    #[inline]
    pub fn transport(&self) -> &Arc<dyn MediaDatagramTransport> {
        &self.transport
    }

    /// Returns a read-only reference to the sender's `UspCc` controller.
    #[inline]
    pub const fn cc(&self) -> &UspCc {
        &self.cc
    }

    /// Returns a read-only reference to the sender's `LtrController`.
    #[inline]
    pub const fn ltr(&self) -> &LtrController {
        &self.ltr
    }

    /// Returns the latest `VSync` PLL snapshot driving capture timing.
    #[inline]
    pub fn vsync_snapshot(&self) -> VsyncPllSnapshot {
        self.vsync_pll.snapshot()
    }

    /// Returns a debug summary of the attached hardware video encoder (if any), useful for
    /// verifying GPU zero-copy pipeline status in benchmarks and diagnostics.
    pub fn video_encoder_debug(&self) -> Option<String> {
        self.video_encoder.as_ref().map(|e| format!("{e:?}"))
    }

    /// Selects the active built-in inner audio codec (`AudioCodecTag::Opus` default,
    /// `AudioCodecTag::ImaAdpcm`, or `AudioCodecTag::Pcm16`) used by [`Self::send_audio_frame`].
    pub fn set_audio_codec(&mut self, codec: AudioCodecTag) {
        if self.audio_codec_tag != codec {
            self.audio_codec_tag = codec;
            self.audio_red_prev.clear();
        }
    }

    /// Enables or disables RFC 2198-style single-frame Audio RED (0-RTT single-drop recovery).
    pub fn set_audio_red(&mut self, enabled: bool) {
        self.audio_red_enabled = enabled;
        if !enabled {
            self.audio_red_prev.clear();
        }
    }

    /// Returns whether single-frame Audio RED is currently enabled.
    #[inline]
    pub const fn audio_red_enabled(&self) -> bool {
        self.audio_red_enabled
    }

    /// Returns the active inner audio codec tag used by [`Self::send_audio_frame`].
    #[inline]
    pub const fn audio_codec(&self) -> AudioCodecTag {
        self.audio_codec_tag
    }

    /// Enables or disables non-IDR native LTR reference recovery when the attached video encoder
    /// manages DPB LTR slots natively (default `false` falls back cleanly to IDR on recovery).
    pub fn set_ltr_native_recovery(&mut self, enabled: bool) {
        self.ltr_native_recovery = enabled;
        if enabled {
            let hw_slots = self
                .video_encoder
                .as_ref()
                .filter(|e| e.supports_native_ltr())
                .map_or(0, |e| e.max_ltr_slots());
            if hw_slots > 0 {
                self.ltr
                    .set_slot_count(self.config.ltr.slot_count.min(hw_slots).max(1));
                self.ltr_native_from_encoder = true;
            } else {
                self.ltr_native_from_encoder = false;
            }
        } else {
            self.ltr_native_from_encoder = false;
        }
    }

    /// Returns the most recent `(reference_frame_id, reference_slot)` honored from an
    /// `EncodeDirective::RecoverFromLtr`, if any.
    #[inline]
    pub const fn last_ltr_recovery(&self) -> Option<(u32, u8)> {
        self.last_ltr_recovery
    }

    /// Returns read-only access to the sender-side LRU cursor shape cache.
    #[inline]
    pub const fn cursor_cache(&self) -> &CursorSenderCache {
        &self.cursor_cache
    }

    /// Clears the sender-side LRU cursor shape cache so the next shape submission re-uploads
    /// the bitmap (e.g. after receiver restart).
    pub fn reset_cursor_cache(&mut self) {
        self.cursor_cache.clear();
    }

    /// Encodes and transmits a 48 kHz low-latency audio frame (`2.5 ms = 120 samples` or
    /// `5 ms = 240 samples` per channel) over `PacketType::AudioFrame` (`CodecMode::Opus` wire
    /// tag + 12B LE [`AudioFrameHeader`]) with **zero steady-state heap allocations**.
    pub fn send_audio_frame(
        &mut self,
        pcm_interleaved: &[i16],
        channels: u8,
        sample_rate_hz: u32,
        capture_ts_us: u32,
    ) -> StreamResult<SendAudioReport> {
        match self.audio_codec_tag {
            AudioCodecTag::Pcm16 => {
                let mut codec = self.audio_pcm_codec;
                let rep = self.send_audio_frame_with_codec(
                    &mut codec,
                    pcm_interleaved,
                    channels,
                    sample_rate_hz,
                    capture_ts_us,
                )?;
                self.audio_pcm_codec = codec;
                Ok(rep)
            }
            AudioCodecTag::ImaAdpcm => {
                let mut codec = self.audio_adpcm_codec;
                let rep = self.send_audio_frame_with_codec(
                    &mut codec,
                    pcm_interleaved,
                    channels,
                    sample_rate_hz,
                    capture_ts_us,
                )?;
                self.audio_adpcm_codec = codec;
                Ok(rep)
            }
            AudioCodecTag::Opus => {
                let mut codec = self.audio_opus_codec.take().unwrap_or_default();
                let res = self.send_audio_frame_with_codec(
                    &mut codec,
                    pcm_interleaved,
                    channels,
                    sample_rate_hz,
                    capture_ts_us,
                );
                self.audio_opus_codec = Some(codec);
                res
            }
        }
    }

    /// Encodes and transmits an audio frame using any pluggable [`AudioCodec`] implementation
    /// with zero steady-state heap allocations.
    #[allow(clippy::too_many_lines)]
    pub fn send_audio_frame_with_codec<C: AudioCodec>(
        &mut self,
        codec: &mut C,
        pcm_interleaved: &[i16],
        channels: u8,
        sample_rate_hz: u32,
        capture_ts_us: u32,
    ) -> StreamResult<SendAudioReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let (sample_rate_khz, frame_samples) =
            validate_audio_frame_args(pcm_interleaved.len(), channels, sample_rate_hz)?;

        let start = Instant::now();
        let seq = self.audio_seq;
        let fid = self.audio_frame_id;
        let codec_tag = codec.codec_tag();

        let required_primary = pcm_interleaved.len() * 2 + 16;
        if self.audio_primary_scratch.len() < required_primary {
            self.audio_primary_scratch.resize(required_primary, 0);
        }
        let encoded_bytes =
            codec.encode_into(pcm_interleaved, channels, &mut self.audio_primary_scratch)?;
        let encode_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);

        let max_datagram = self.transport.max_datagram_payload();
        let attach_red = self.audio_red_enabled
            && self.audio_red_prev.valid
            && self.audio_red_prev.seq.wrapping_add(1) == seq
            && self.audio_red_prev.codec == codec_tag
            && self.audio_red_prev.channels == channels
            && self.audio_red_prev.sample_rate_khz == sample_rate_khz
            && u16::try_from(encoded_bytes).is_ok()
            && u16::try_from(self.audio_red_prev.len).is_ok()
            && AUDIO_FRAME_HDR_LEN + AUDIO_RED_SUBHDR_LEN + encoded_bytes + self.audio_red_prev.len
                <= max_datagram;

        let (audio_flags, payload_len) = if attach_red {
            (
                AUDIO_FLAG_HAS_RED,
                AUDIO_FRAME_HDR_LEN
                    + AUDIO_RED_SUBHDR_LEN
                    + encoded_bytes
                    + self.audio_red_prev.len,
            )
        } else {
            (AUDIO_FLAG_NONE, AUDIO_FRAME_HDR_LEN + encoded_bytes)
        };

        if payload_len > max_datagram {
            return Err(StreamError::FrameTooLarge {
                bytes: payload_len,
                max_bytes: max_datagram,
            });
        }

        if self.audio_payload_buf.len() < payload_len {
            self.audio_payload_buf.resize(payload_len, 0);
        }

        let audio_hdr = AudioFrameHeader::new(
            codec_tag,
            channels,
            sample_rate_khz,
            frame_samples,
            audio_flags,
            seq,
            capture_ts_us,
        );
        encode_audio_header_into(
            &audio_hdr,
            &mut self.audio_payload_buf[..AUDIO_FRAME_HDR_LEN],
        )?;

        if attach_red {
            let sub_end = AUDIO_FRAME_HDR_LEN + AUDIO_RED_SUBHDR_LEN;
            encode_audio_red_subhdr_into(
                encoded_bytes as u16,
                self.audio_red_prev.len as u16,
                self.audio_red_prev.frame_samples,
                &mut self.audio_payload_buf[AUDIO_FRAME_HDR_LEN..sub_end],
            )?;
            let prim_end = sub_end + encoded_bytes;
            self.audio_payload_buf[sub_end..prim_end]
                .copy_from_slice(&self.audio_primary_scratch[..encoded_bytes]);
            self.audio_payload_buf[prim_end..prim_end + self.audio_red_prev.len]
                .copy_from_slice(&self.audio_red_prev.bytes[..self.audio_red_prev.len]);
        } else {
            self.audio_payload_buf[AUDIO_FRAME_HDR_LEN..payload_len]
                .copy_from_slice(&self.audio_primary_scratch[..encoded_bytes]);
        }

        let (wire_seq, _) = self.alloc_tx_seq();
        let mut flags = PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME;
        if self.transport.active_mtu() > 1500 {
            flags |= PacketFlags::JUMBO_MTU;
        }
        let wire_hdr = PacketHeader::new(
            PacketType::AudioFrame,
            flags,
            self.config.stream_id,
            self.tx_key_epoch,
            AUDIO_WIRE_SLICE_ID,
            CodecMode::Opus,
            wire_seq,
            fid,
            0,
            1,
            0,
            capture_ts_us,
        );
        send_usp_packet(
            self.transport.as_ref(),
            &wire_hdr,
            &self.audio_payload_buf[..payload_len],
        )?;

        // Commit audio sequence numbers and RED cache ONLY after encode, MTU validation, and send
        // succeed so failed sends never create phantom audio sequence gaps or spurious PLC.
        if self.audio_red_enabled && u16::try_from(encoded_bytes).is_ok() {
            if self.audio_red_prev.bytes.len() < encoded_bytes {
                self.audio_red_prev.bytes.resize(encoded_bytes, 0);
            }
            self.audio_red_prev.bytes[..encoded_bytes]
                .copy_from_slice(&self.audio_primary_scratch[..encoded_bytes]);
            self.audio_red_prev.valid = true;
            self.audio_red_prev.seq = seq;
            self.audio_red_prev.codec = codec_tag;
            self.audio_red_prev.channels = channels;
            self.audio_red_prev.sample_rate_khz = sample_rate_khz;
            self.audio_red_prev.frame_samples = frame_samples;
            self.audio_red_prev.len = encoded_bytes;
        }
        self.audio_seq = seq.wrapping_add(1);
        self.audio_frame_id = frame_id_wrapping_add(fid, 1);

        let wire_bytes = payload_len + MEDIA_OVERHEAD_LEN;
        self.audio_frames_sent += 1;
        self.packets_sent += 1;
        self.payload_bytes_sent += payload_len as u64;
        self.wire_bytes_sent += wire_bytes as u64;

        Ok(SendAudioReport {
            seq,
            frame_samples,
            channels,
            codec: codec.codec_tag(),
            payload_bytes: payload_len,
            wire_bytes,
            encode_us,
        })
    }

    /// Transmits a compact **16-byte** hardware cursor position/visibility packet over
    /// `PacketType::CursorShape` (**0 screen pixel bytes**, **0 heap allocations**).
    pub fn send_cursor_move(
        &mut self,
        x: i16,
        y: i16,
        visible: bool,
        shape_id: u64,
        capture_ts_us: u32,
    ) -> StreamResult<SendCursorReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let mut payload = [0u8; CURSOR_MOVE_LEN];
        encode_cursor_move_into(x, y, visible, shape_id, &mut payload)?;

        let (seq, _) = self.alloc_tx_seq();
        let fid = self.cursor_frame_id;
        let flags = PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME;
        let hdr = PacketHeader::new(
            PacketType::CursorShape,
            flags,
            self.config.stream_id,
            self.tx_key_epoch,
            CURSOR_WIRE_SLICE_ID,
            CodecMode::RawControl,
            seq,
            fid,
            0,
            1,
            0,
            capture_ts_us,
        );
        send_usp_packet(self.transport.as_ref(), &hdr, &payload)?;

        self.cursor_frame_id = frame_id_wrapping_add(fid, 1);

        let wire_bytes = CURSOR_MOVE_LEN + MEDIA_OVERHEAD_LEN;
        self.cursor_moves_sent += 1;
        self.packets_sent += 1;
        self.payload_bytes_sent += CURSOR_MOVE_LEN as u64;
        self.wire_bytes_sent += wire_bytes as u64;

        Ok(SendCursorReport {
            shape_id,
            sent: true,
            cache_hit: true,
            payload_bytes: CURSOR_MOVE_LEN,
            wire_bytes,
        })
    }

    /// Transmits a compressed cursor bitmap over `PacketType::CursorShape` **only on a sender LRU
    /// shape cache miss** (returning `sent == false, wire_bytes == 0` on cache hits).
    pub fn send_cursor_shape(
        &mut self,
        shape: &CursorShape,
        capture_ts_us: u32,
    ) -> StreamResult<SendCursorReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        validate_cursor_shape(shape)?;
        if self.cursor_cache.touch_if_present(shape.shape_id) {
            return Ok(SendCursorReport {
                shape_id: shape.shape_id,
                sent: false,
                cache_hit: true,
                payload_bytes: 0,
                wire_bytes: 0,
            });
        }

        compress_cursor_bgra_into(&shape.pixels, &mut self.cursor_rle_buf)?;
        let payload_len =
            encode_cursor_shape_into(shape, &self.cursor_rle_buf, &mut self.cursor_wire_buf)?;

        let mtu_payload = self.transport.max_datagram_payload().max(64);
        let chunk_count = payload_len.div_ceil(mtu_payload);
        if chunk_count > usize::from(u8::MAX) {
            return Err(StreamError::FrameTooLarge {
                bytes: payload_len,
                max_bytes: mtu_payload * usize::from(u8::MAX),
            });
        }

        let fid = self.cursor_frame_id;
        let data_k = chunk_count as u8;
        let mut total_wire_bytes = 0usize;

        for c in 0..chunk_count {
            let start = c * mtu_payload;
            let end = (start + mtu_payload).min(payload_len);
            let (seq, _) = self.alloc_tx_seq();
            let chunk = &self.cursor_wire_buf[start..end];
            let mut flags = PacketFlags::EMPTY;
            if c + 1 == chunk_count {
                flags |= PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME;
            }
            if self.transport.active_mtu() > 1500 {
                flags |= PacketFlags::JUMBO_MTU;
            }
            let hdr = PacketHeader::new(
                PacketType::CursorShape,
                flags,
                self.config.stream_id,
                self.tx_key_epoch,
                CURSOR_WIRE_SLICE_ID,
                CodecMode::RawControl,
                seq,
                fid,
                c as u8,
                data_k,
                0,
                capture_ts_us,
            );
            send_usp_packet(self.transport.as_ref(), &hdr, chunk)?;
            if c == 0 {
                self.cursor_frame_id = frame_id_wrapping_add(fid, 1);
            }
            total_wire_bytes += chunk.len() + MEDIA_OVERHEAD_LEN;
        }

        // Commit to LRU cache ONLY after all chunks have been transmitted cleanly so a failed
        // validation/encode/send never poisons the cache or suppresses future retries.
        self.cursor_cache.insert_miss(shape.shape_id);
        self.cursor_shapes_sent += 1;
        self.packets_sent += chunk_count as u64;
        self.payload_bytes_sent += payload_len as u64;
        self.wire_bytes_sent += total_wire_bytes as u64;

        Ok(SendCursorReport {
            shape_id: shape.shape_id,
            sent: true,
            cache_hit: false,
            payload_bytes: payload_len,
            wire_bytes: total_wire_bytes,
        })
    }

    /// Forces the next encoded video frame to emit an IDR keyframe and resets the hybrid
    /// reference frame if in hybrid/desktop mode.
    pub fn request_keyframe(&mut self) {
        self.peer_requested_repair = false;
        if let Some(enc) = self.video_encoder.as_mut() {
            enc.force_keyframe();
        }
        if let Some(hybrid) = self.hybrid.as_mut() {
            hybrid.reset();
        }
        self.pending_hybrid_keyframe = true;
        self.keyframe_request_taken = false;
        self.deferred_capture = false;
        self.retry_full_video = false;
        self.hybrid_prev_stale = false;
        self.settled_bgra_valid = false;
        self.settle_idle_ticks = 0;
        self.small_dirty_while_stale = 0;
        self.hybrid_retx_cache.clear();
        if self.resolution_changed_ever {
            self.pending_resolution_sync = true;
        }
    }

    fn commit_keyframe(&mut self) {
        // Many ACKs reporting the same damaged canvas may already be in
        // flight. Give the repair one bounded RTT to arrive before sending
        // another one. Never extend the deadline on incoming requests, and
        // never start it on an incomplete send.
        if self.peer_requested_repair {
            self.repair_retry_us = monotonic_now_us().saturating_add(
                self.last_twcc_rtt_us
                    .unwrap_or(100_000)
                    .clamp(20_000, 250_000),
            );
        }
        self.peer_requested_repair = false;
        self.pending_hybrid_keyframe = false;
    }

    /// Returns the active source framebuffer `(width, height)` in pixels.
    #[inline]
    pub const fn resolution(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// Returns the active source display DPI scale factor (e.g. `1.0`, `1.5`, `2.0`).
    #[inline]
    pub fn source_scale_factor(&self) -> f32 {
        f32::from(self.source_scale_x100) / 100.0
    }

    /// Reconfigures the sender mid-stream for a new source resolution and/or DPI scale factor
    /// without corrupting `HybridEncoder::prev_frame` or reference caches.
    ///
    /// Resizes `HybridEncoder` (clearing `prev_frame`, hashes, and tile history), reconfigures
    /// any attached `HardwareVideoEncoder` that supports in-place resize, resets LTR anchors,
    /// forces a clean keyframe, and transmits a 16-byte `ControlSync::ResolutionChange` packet
    /// carrying `effective_frame_id = next_frame_id`.
    ///
    /// Returns `Ok(true)` if resolution or scale changed, or `Ok(false)` on a no-op.
    pub fn reconfigure_resolution(
        &mut self,
        width: u32,
        height: u32,
        scale_factor: Option<f32>,
    ) -> StreamResult<bool> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX)
        {
            return Err(StreamError::InvalidConfig(
                "resolution width and height must be in 1..=65535",
            ));
        }

        let new_scale_x100 = match scale_factor {
            Some(s) if s.is_finite() && s > 0.0 => (s.clamp(0.5, 4.0) * 100.0).round() as u16,
            _ => self.source_scale_x100,
        };
        let dims_changed = width != self.config.width || height != self.config.height;
        let scale_changed = new_scale_x100 != self.source_scale_x100;
        if !dims_changed && !scale_changed {
            return Ok(false);
        }

        if dims_changed {
            // Reconfigure any attached hardware/synthetic video encoder FIRST so failures in
            // either `UltraLowLatencyVideo` or `HybridAdaptive` are never silently swallowed
            // (leaving the video encoder at stale dimensions while `hybrid` resized).
            if let Some(enc) = self.video_encoder.as_mut() {
                enc.reconfigure_resolution(width, height)?;
            }
            if let Some(hybrid) = self.hybrid.as_mut()
                && let Err(err) = hybrid.resize(width, height)
            {
                if let Some(enc) = self.video_encoder.as_mut() {
                    let _ = enc.reconfigure_resolution(self.config.width, self.config.height);
                }
                return Err(err.into());
            }

            self.config.width = width;
            self.config.height = height;
            self.ltr = LtrController::new(self.config.ltr);
            self.sync_native_ltr_encoder_health();
            self.last_ltr_recovery = None;
            self.pending_hybrid_keyframe = true;
            self.peer_requested_repair = false;
            self.keyframe_request_taken = false;
            self.deferred_capture = false;
            self.retry_full_video = false;
            self.hybrid_prev_stale = false;
            self.settled_bgra_valid = false;
            self.settle_idle_ticks = 0;
            self.active_hybrid_roi_sent = false;
            self.small_dirty_while_stale = 0;
            self.hybrid_retx_cache.clear();
        }

        self.source_scale_x100 = new_scale_x100;
        self.resolution_changed_ever = true;
        self.resolution_retry = None;
        self.pending_resolution_sync = true;
        let _ = self.emit_resolution_change_sync(self.next_frame_id);
        Ok(true)
    }

    fn emit_resolution_change_sync(&mut self, effective_frame_id: u32) -> StreamResult<()> {
        self.emit_resolution_change_sync_inner(effective_frame_id, None)
    }

    fn emit_resolution_change_sync_inner(
        &mut self,
        effective_frame_id: u32,
        deadline: Option<Instant>,
    ) -> StreamResult<()> {
        let now_us = monotonic_now_us();
        let msg = ControlSync::ResolutionChange {
            width: self.config.width as u16,
            height: self.config.height as u16,
            scale_factor_x100: self.source_scale_x100,
            effective_frame_id,
        };
        let mut payload = [0u8; CONTROL_SYNC_LEN];
        encode_control_sync_into(&msg, &mut payload)?;
        let (seq, _) = self.alloc_tx_seq();
        let hdr = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            self.config.stream_id,
            self.tx_key_epoch,
            0,
            CodecMode::RawControl,
            seq,
            effective_frame_id,
            0,
            1,
            0,
            now_us as u32,
        );
        let result = match deadline {
            Some(dl) => send_usp_packet_until(self.transport.as_ref(), &hdr, &payload, dl),
            None => send_usp_packet(self.transport.as_ref(), &hdr, &payload),
        };
        let interval_us = self
            .resolution_retry
            .map_or(250_000, |retry| (retry.interval_us * 2).min(2_000_000));
        let mut attempts = self
            .resolution_retry
            .map_or([None; 2], |retry| retry.attempts);
        // Only record `seq` in `attempts` when transmission succeeded (while `alloc_tx_seq`
        // already consumed `seq` so no later packet can ever reuse its AEAD nonce).
        if result.is_ok() {
            attempts = [Some(seq), attempts[0]];
        }
        self.resolution_retry = Some(ResolutionRetry {
            deadline_us: now_us.saturating_add(interval_us),
            interval_us,
            attempts,
        });
        result?;
        self.packets_sent += 1;
        self.payload_bytes_sent += CONTROL_SYNC_LEN as u64;
        self.wire_bytes_sent += (CONTROL_SYNC_LEN + MEDIA_OVERHEAD_LEN) as u64;
        self.pending_resolution_sync = false;
        Ok(())
    }

    /// Returns `true` when `HybridAdaptive` has video-fallback tiles waiting to converge back to
    /// exact 4:4:4 lossless `SettleRefine` patches once the display becomes stationary.
    #[inline]
    pub fn has_pending_settle(&self) -> bool {
        self.config.mode == StreamMode::HybridAdaptive
            && self
                .hybrid
                .as_ref()
                .is_some_and(HybridEncoder::has_pending_settle)
    }

    /// Returns `true` when a full keyframe has been requested (e.g. via `FeedbackAck`
    /// `REQUEST_KEYFRAME` after loss or decoder reset) and has not yet been transmitted.
    #[inline]
    pub const fn has_pending_keyframe(&self) -> bool {
        self.pending_hybrid_keyframe
    }

    /// A WAN backoff skipped a capture. Retry the latest surface even if the
    /// next OS event is an idle tick rather than a new change.
    pub const fn has_deferred_capture(&self) -> bool {
        self.deferred_capture
    }

    /// Cumulative hybrid desktop (`BlitOp` / `DamageTile`) source symbols retransmitted in
    /// response to receiver `ControlSync::Nack` requests (each with a fresh `packet_seq` & nonce).
    #[inline]
    pub const fn nack_retransmits_sent(&self) -> u64 {
        self.nack_retransmits_sent
    }

    /// Takes the one-shot external encoder notification. The obligation in
    /// [`Self::has_pending_keyframe`] persists until a full keyframe is sent.
    #[inline]
    pub fn take_keyframe_request(&mut self) -> bool {
        self.pending_hybrid_keyframe && !std::mem::replace(&mut self.keyframe_request_taken, true)
    }

    /// Returns a new target bitrate (bps) for external hardware encoders whenever `UspCc` shifts by
    /// more than 5% from the last applied bitrate.
    pub fn take_bitrate_update(&mut self) -> Option<u32> {
        let target_bps = self.cc.target_bitrate_bps().clamp(200_000, 150_000_000);
        let diff = target_bps.abs_diff(self.last_encoder_bitrate_bps);
        if diff * 20 >= self.last_encoder_bitrate_bps.max(1) {
            self.last_encoder_bitrate_bps = target_bps;
            Some(u32::try_from(target_bps).unwrap_or(u32::MAX))
        } else {
            None
        }
    }

    /// Transmits a pre-encoded Annex-B H.264/HEVC access unit from an external hardware encoder
    /// directly over USP's encrypted Cauchy-RS FEC video track with zero pixel copies or re-encode.
    pub fn send_preencoded_video_frame(
        &mut self,
        codec: unbezel_stream_hw::VideoCodec,
        annex_b: &[u8],
        is_keyframe: bool,
        capture_ts_us: u32,
    ) -> StreamResult<SendFrameReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let _ = self.poll_feedback();
        self.frames_submitted += 1;

        if annex_b.is_empty() {
            self.request_keyframe();
            return Ok(SendFrameReport {
                is_idle: true,
                ..SendFrameReport::default()
            });
        }

        // An external encoder cannot select a known LTR. Wait for an actual
        // IDR instead of forwarding a queued P-frame as a recovery response.
        if !is_keyframe && (self.pending_hybrid_keyframe || self.ltr.recovery_pending()) {
            if !self.pending_hybrid_keyframe {
                self.request_keyframe();
            }
            return Ok(SendFrameReport {
                is_idle: true,
                ..SendFrameReport::default()
            });
        }
        self.video_attempt(|tx| tx.transmit_preencoded(codec, annex_b, is_keyframe, capture_ts_us))
    }

    fn transmit_preencoded(
        &mut self,
        codec: unbezel_stream_hw::VideoCodec,
        annex_b: &[u8],
        is_keyframe: bool,
        capture_ts_us: u32,
    ) -> StreamResult<SendFrameReport> {
        let now_us = monotonic_now_us();
        if self.pending_resolution_sync {
            let _ = self.emit_resolution_change_sync(self.next_frame_id);
        }
        // The external encoder has already decided whether this starts a
        // new reference pool. Do not schedule it as an ordinary P-frame.
        let directive = self
            .ltr
            .on_encode_frame(self.next_frame_id, now_us, is_keyframe);
        let base_flags = if is_keyframe {
            PacketFlags::KEYFRAME | PacketFlags::LTR_CANDIDATE | PacketFlags::RETRANSMIT_HINT
        } else if matches!(directive, EncodeDirective::NormalPFrame { .. }) {
            PacketFlags::EMPTY
        } else {
            // First output from an external codec must also be an IDR.
            return Ok(SendFrameReport {
                is_idle: true,
                ..SendFrameReport::default()
            });
        };

        let fid = self.alloc_frame_id();
        let codec_mode = video_codec_to_wire(codec);
        let max_chunk = self
            .packetizer
            .max_symbol_chunk_bytes(self.transport.as_ref())
            .max(1);
        let max_block_bytes = self
            .packetizer
            .max_frame_payload_bytes(self.transport.as_ref());
        let single_block_syms = annex_b.len().div_ceil(max_chunk);

        let mut report = SendFrameReport {
            is_keyframe,
            ..SendFrameReport::default()
        };

        if single_block_syms <= self.config.max_fec_data_k {
            let parity_m = self.select_parity_m(annex_b.len());
            let seq_before = self.next_packet_seq;
            let res = self.packetizer.packetize_and_send(
                self.transport.as_ref(),
                self.config.stream_id,
                PacketType::VideoSlice,
                codec_mode,
                base_flags | PacketFlags::END_OF_FRAME,
                fid,
                capture_ts_us,
                &mut self.next_packet_seq,
                &[annex_b],
                parity_m,
            );
            self.advance_tx_seq_counter_by_wrap(seq_before);
            let summary = res?;
            self.record_tx_summary(&mut report, fid, capture_ts_us, summary);
            report.blocks_sent = 1;
        } else {
            let slice = unbezel_stream_hw::EncodedSlice {
                frame_id: u64::from(fid),
                slice_id: 0,
                slice_count: 1,
                codec,
                format: unbezel_stream_hw::BitstreamFormat::AnnexB,
                is_keyframe,
                is_ltr: is_keyframe,
                capture_ts_us: u64::from(capture_ts_us),
                encode_done_ts_us: now_us,
                encode_latency_us: 0,
                payload: annex_b.to_vec(),
                parameter_sets: None,
            };
            self.send_video_multi_block(
                &[slice],
                codec_mode,
                base_flags,
                fid,
                capture_ts_us,
                max_block_bytes,
                &mut report,
            )?;
        }

        Ok(report)
    }

    /// Advances stationary `HybridAdaptive` post-video settle refinement during OS capture idle
    /// timeouts (e.g. Windows DXGI `WAIT_TIMEOUT` when the desktop stops changing).
    ///
    /// - During the `settle_delay_frames` debounce window: performs **zero GPU readbacks** and
    ///   emits **zero wire bytes** (`Ok(None)`).
    /// - Once the stationary debounce expires: performs **one** GPU readback of `last_frame`,
    ///   syncs `HybridEncoder` hashes, and emits budgeted lossless 4:4:4 `SettleRefine` chunks
    ///   across subsequent ticks reusing the cached BGRA buffer until converged.
    pub fn tick_pending_settle(
        &mut self,
        last_frame: &CapturedFrame,
    ) -> StreamResult<Option<SendFrameReport>> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        if self.deferred_capture || self.retry_full_video || !self.has_pending_settle() {
            return Ok(None);
        }
        if last_frame.width != self.config.width || last_frame.height != self.config.height {
            return Ok(None);
        }
        let _ = self.poll_feedback();
        if self.should_defer_wan_non_keyframe(true) {
            // Let the WAN/QUIC pacer drain existing packets before emitting the next 4:4:4 settle
            // refinement batch so text converges cleanly without overflowing the TX queue.
            return Ok(None);
        }

        let settle_delay = self
            .hybrid
            .as_ref()
            .map_or(1, HybridEncoder::settle_delay_frames);

        if self.hybrid_prev_stale {
            self.settle_idle_ticks = self.settle_idle_ticks.saturating_add(1);
            if self.settle_idle_ticks < settle_delay {
                return Ok(None);
            }
            let needed = (last_frame.width as usize) * (last_frame.height as usize) * 4;
            if self.bgra_scratch.len() != needed {
                self.bgra_scratch.resize(needed, 0);
            }
            last_frame.surface.read_bgra_into(&mut self.bgra_scratch)?;
            let bgra_copy = std::mem::take(&mut self.bgra_scratch);
            let view = HybridFrameView::new(
                &bgra_copy,
                last_frame.width,
                last_frame.height,
                HybridPixelFormat::Bgra8,
            )
            .map_err(unbezel_stream_hybrid::HybridError::Tile)?;
            if let Some(hybrid) = self.hybrid.as_mut() {
                hybrid.sync_prev_frame(view);
                hybrid.mark_settle_ready_now();
            }
            self.hybrid_prev_stale = false;
            self.settled_bgra_valid = true;
            self.small_dirty_while_stale = 0;
            let res =
                self.send_desktop_frame_inner(view, &[], monotonic_now_us() as u32, None, None);
            self.bgra_scratch = bgra_copy;
            let rep = res?;
            return Ok((!rep.is_idle).then_some(rep));
        }

        let needed = (last_frame.width as usize) * (last_frame.height as usize) * 4;
        if !self.settled_bgra_valid || self.bgra_scratch.len() != needed {
            if self.bgra_scratch.len() != needed {
                self.bgra_scratch.resize(needed, 0);
            }
            last_frame.surface.read_bgra_into(&mut self.bgra_scratch)?;
            self.settled_bgra_valid = true;
        }
        let bgra_copy = std::mem::take(&mut self.bgra_scratch);
        let view = HybridFrameView::new(
            &bgra_copy,
            last_frame.width,
            last_frame.height,
            HybridPixelFormat::Bgra8,
        )
        .map_err(unbezel_stream_hybrid::HybridError::Tile)?;
        let res = self.send_desktop_frame_inner(view, &[], monotonic_now_us() as u32, None, None);
        self.bgra_scratch = bgra_copy;
        let rep = res?;
        Ok((!rep.is_idle).then_some(rep))
    }

    /// Drains all inbound `FeedbackAck` and `ControlSync` packets from the receiver, updating
    /// `UspCc` (bitrate + adaptive Cauchy FEC), `LtrController`, `VsyncPll`, and `MicrosecondPacer`.
    pub fn poll_feedback(&mut self) -> StreamResult<usize> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        self.rx_batch.clear();
        let n = self.transport.try_recv_batch(&mut self.rx_batch, 64)?;
        let now_us = monotonic_now_us();

        // Take packets out of `self.rx_batch` via `drain(..)` so we can call `&mut self` helpers.
        let mut drained = Vec::new();
        std::mem::swap(&mut drained, &mut self.rx_batch);
        let mut processed = 0usize;
        let nack_deadline = Instant::now() + HYBRID_RETX_SEND_BUDGET;
        let mut nack_budget_exhausted = false;

        for pkt in drained.drain(..) {
            let bytes = pkt.buf.as_slice();
            let Ok(hdr) = decode_header(bytes) else {
                continue;
            };
            if hdr.stream_id != self.config.stream_id {
                continue;
            }
            let payload = &bytes[HEADER_LEN..];
            match hdr.packet_type {
                PacketType::FeedbackAck => {
                    if let Ok(ack) = decode_feedback_ack(payload) {
                        self.handle_feedback_ack_for_stream(hdr.stream_id, ack, now_us);
                        self.feedback_acks_received += 1;
                        processed += 1;
                    }
                }
                PacketType::ControlSync => {
                    if let Ok(ctrl) = decode_control_sync(payload) {
                        self.handle_control_sync(
                            ctrl,
                            now_us,
                            nack_deadline,
                            &mut nack_budget_exhausted,
                        )?;
                        self.control_syncs_received += 1;
                        processed += 1;
                    }
                }
                _ => {}
            }
        }
        std::mem::swap(&mut drained, &mut self.rx_batch);
        let _ = n;
        // Process any queued ACK before expiring the timer. The capture loop
        // polls feedback even when idle and sends no visual frames.
        if !nack_budget_exhausted
            && self
                .resolution_retry
                .is_some_and(|retry| now_us >= retry.deadline_us)
        {
            let _ = self.emit_resolution_change_sync_inner(self.next_frame_id, Some(nack_deadline));
        }
        Ok(processed)
    }

    /// Encodes and transmits a packed BGRA8/RGBA8 desktop frame using the active `StreamMode`.
    ///
    /// - Static unchanged frames emit **0 bytes** on the wire (`report.is_idle == true`).
    /// - `SharpDesktop` emits pure 4:4:4 lossless `BlitOp` + `DamageTile` USP packets.
    /// - `HybridAdaptive` routes static/text/UI/scroll to 4:4:4 lossless and sustained motion
    ///   regions to the attached `HardwareVideoEncoder`.
    /// - `UltraLowLatencyVideo` wraps `frame` into a `CapturedFrame` and encodes via HW video.
    pub fn send_desktop_frame(
        &mut self,
        frame: HybridFrameView<'_>,
        move_hints: &[HybridMoveRect],
        capture_ts_us: u32,
    ) -> StreamResult<SendFrameReport> {
        self.settled_bgra_valid = false;
        self.send_desktop_frame_inner(frame, move_hints, capture_ts_us, None, None)
    }

    #[allow(clippy::too_many_lines)]
    fn send_desktop_frame_inner(
        &mut self,
        frame: HybridFrameView<'_>,
        move_hints: &[HybridMoveRect],
        capture_ts_us: u32,
        captured_gpu: Option<&CapturedFrame>,
        dirty_rects: Option<&[HybridRect]>,
    ) -> StreamResult<SendFrameReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let _ = self.poll_feedback();
        self.frames_submitted += 1;

        if frame.width != self.config.width || frame.height != self.config.height {
            let _ = self.reconfigure_resolution(frame.width, frame.height, None)?;
        }
        self.deferred_capture = false;
        if self.pending_resolution_sync && self.pending_hybrid_keyframe {
            let _ = self.emit_resolution_change_sync(self.next_frame_id);
        }

        if self.config.mode == StreamMode::UltraLowLatencyVideo {
            if self.active_hybrid_roi_sent {
                self.clear_video_region_roi(self.next_frame_id, capture_ts_us);
            }
            return match captured_gpu {
                Some(c) => self.send_video_captured_frame(c),
                None => self.send_view_as_video(frame, capture_ts_us),
            };
        }

        let now_ms = monotonic_now_us() / 1_000;
        let cpu_overloaded_bypass = self.config.mode == StreamMode::HybridAdaptive
            && self.video_encoder.is_some()
            && !self.pending_hybrid_keyframe
            && !self.hybrid_prev_stale
            && self
                .hybrid
                .as_ref()
                .is_some_and(|h| !h.has_pending_settle() && h.is_cpu_overloaded(now_ms));
        if cpu_overloaded_bypass || self.retry_full_video {
            if !self.retry_full_video
                && self
                    .hybrid
                    .as_ref()
                    .is_some_and(|h| h.is_frame_identical_to_prev(frame))
            {
                self.idle_frames += 1;
                return Ok(SendFrameReport {
                    is_idle: true,
                    ..SendFrameReport::default()
                });
            }
            if self.active_hybrid_roi_sent {
                self.clear_video_region_roi(self.next_frame_id, capture_ts_us);
            }
            let video_rep = match captured_gpu {
                Some(c) => self.send_video_captured_frame(c)?,
                None => self.send_view_as_video(frame, capture_ts_us)?,
            };
            // The inner video path can defer independently under WAN
            // backpressure, or buffer a frame without emitting packets.
            if video_rep.packets_sent == 0 {
                self.settled_bgra_valid = false;
                return Ok(video_rep);
            }
            self.retry_full_video = false;
            if let Some(hybrid) = self.hybrid.as_mut() {
                hybrid.sync_prev_frame(frame);
                hybrid.mark_video_fallback_for_settle();
            }
            return Ok(video_rep);
        }

        // Apply WAN backpressure BEFORE `hybrid.encode_frame()` mutates `prev_frame` and tile
        // hashes, so deferring a frame never causes sender/receiver reference-canvas drift.
        if !self.pending_hybrid_keyframe {
            let maybe_settle_only = self
                .hybrid
                .as_ref()
                .is_some_and(|h| h.has_pending_settle() && h.is_frame_identical_to_prev(frame));
            if self.should_defer_wan_non_keyframe(maybe_settle_only) {
                self.deferred_capture = true;
                self.settled_bgra_valid = false;
                return Ok(SendFrameReport {
                    is_idle: true,
                    ..SendFrameReport::default()
                });
            }
        }

        // A GPU bypass left no CPU copy of the transmitted pixels. The new
        // CPU capture is the target, not a valid baseline for its own delta.
        if self.hybrid_prev_stale {
            self.request_keyframe();
        }
        let start = Instant::now();
        let Some(hybrid) = self.hybrid.as_mut() else {
            return Err(StreamError::InvalidConfig("hybrid encoder not initialized"));
        };
        let encode_res = match dirty_rects {
            Some(rects) if !rects.is_empty() && move_hints.is_empty() => {
                hybrid.encode_frame_with_dirty_rects(frame, move_hints, rects)
            }
            _ => hybrid.encode_frame(frame, move_hints),
        };
        let plan = match encode_res {
            Ok(plan) => plan,
            Err(err) => {
                self.request_keyframe();
                return Err(err.into());
            }
        };
        let encode_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);

        match plan {
            FramePlan::Idle => {
                self.idle_frames += 1;
                Ok(SendFrameReport {
                    is_idle: true,
                    encode_us,
                    ..SendFrameReport::default()
                })
            }
            FramePlan::Update(update) => {
                let blit_count = update.blits().len();
                let damage_tile_count = update.damage_tile_count();
                let has_video_regions = !update.video_regions().is_empty();
                let is_settle_frame = update.settle_refine_count() > 0;
                self.hybrid_roi_buf.clear();
                self.hybrid_roi_buf
                    .extend(update.video_regions().iter().take(8).copied());

                if let Err(err) = encode_hybrid_blits(update.blits(), &mut self.blit_payload_buf)
                    .and_then(|_| encode_hybrid_tiles(update, &mut self.tile_payload_buf))
                {
                    self.request_keyframe();
                    return Err(err);
                }
                if let Some(hybrid) = self.hybrid.as_mut() {
                    let _ = hybrid.record_encode_pass(encode_us, damage_tile_count, now_ms);
                }

                let max_block_bytes = self
                    .packetizer
                    .max_frame_payload_bytes(self.transport.as_ref());

                // A single FEC block can occupy a slow WAN pacer for nearly a second.
                // Bound a moving lossless update to 25 ms of the current media budget,
                // while still allowing a small burst of text/scroll tiles at low rates.
                let motion_budget = if self.config.cc.profile == LinkProfile::WanRelay {
                    let bytes = usize::try_from(
                        self.media_budget.apply(self.cc.target_bitrate_bps()) / 320,
                    )
                    .unwrap_or(usize::MAX);
                    max_block_bytes.min(bytes.max(8192))
                } else {
                    max_block_bytes
                };
                // Never fall back on `SettleRefine` frames so post-video static text/UI converges
                // cleanly to exact 4:4:4 lossless (`0` pixel errors, `PSNR = inf`).
                if self.config.mode == StreamMode::HybridAdaptive
                    && self.video_encoder.is_some()
                    && !is_settle_frame
                    && self.tile_payload_buf.len() > motion_budget
                {
                    if let Some(hybrid) = self.hybrid.as_mut() {
                        hybrid.rollback_last_frame_history();
                    }
                    if self.active_hybrid_roi_sent {
                        self.clear_video_region_roi(self.next_frame_id, capture_ts_us);
                    }
                    let video_res = match captured_gpu {
                        Some(c) => self.send_video_captured_frame(c),
                        None => self.send_view_as_video(frame, capture_ts_us),
                    };
                    let mut video_rep = match video_res {
                        Ok(rep) => rep,
                        Err(err) => {
                            // `hybrid.encode_frame()` already updated `prev_frame`/hashes; force a
                            // clean keyframe resync so sender and receiver never drift.
                            self.request_keyframe();
                            return Err(err);
                        }
                    };
                    if video_rep.packets_sent == 0 {
                        self.recover_missing_hybrid_video();
                        video_rep.encode_us = video_rep.encode_us.saturating_add(encode_us);
                        return Ok(video_rep);
                    }
                    if captured_gpu.is_some_and(|c| c.surface.is_zero_copy_gpu()) {
                        // Engage the zero-copy GPU fast path on subsequent moving frames so high
                        // resolutions (e.g. 3342×2160 Mac Retina) do not repeat 28.8 MB CPU
                        // readbacks + full tile encodes + rollbacks on every frame of motion.
                        self.hybrid_prev_stale = true;
                        self.settled_bgra_valid = false;
                        self.settle_idle_ticks = 0;
                        self.small_dirty_while_stale = 0;
                    }
                    // Arm `HybridEncoder` settle refinement so once motion stops for
                    // `settle_delay_frames`, static pixels converge back to exact 4:4:4 lossless!
                    if let Some(hybrid) = self.hybrid.as_mut() {
                        hybrid.mark_video_fallback_for_settle();
                    }
                    video_rep.encode_us = video_rep.encode_us.saturating_add(encode_us);
                    return Ok(video_rep);
                }

                if !has_video_regions && self.active_hybrid_roi_sent {
                    self.clear_video_region_roi(self.next_frame_id, capture_ts_us);
                }

                let mut report = SendFrameReport {
                    blit_count,
                    damage_tile_count,
                    encode_us,
                    ..SendFrameReport::default()
                };
                if let Err(err) = self.transmit_staged_hybrid_buffers(capture_ts_us, &mut report) {
                    // `hybrid.encode_frame()` already mutated `prev_frame`/hashes (and a BlitOp
                    // may have been partially sent); reset hybrid state and force a keyframe resync
                    // so subsequent scrolls never copy misaligned pixels.
                    self.request_keyframe();
                    return Err(err);
                }

                if has_video_regions && self.video_encoder.is_some() {
                    self.emit_staged_video_region_roi(self.next_frame_id, capture_ts_us);
                    let video = match captured_gpu {
                        Some(c) => self.send_video_captured_frame(c),
                        None => self.send_view_as_video(frame, capture_ts_us),
                    };
                    // The tile planner has already retained the video regions.
                    // Without that video, the next delta would have a false base.
                    if !video.as_ref().is_ok_and(|rep| rep.packets_sent > 0) {
                        self.recover_missing_hybrid_video();
                    }
                    let video_rep = video?;
                    // Keep sender-side settle safety invariants intact while allowing capable
                    // receivers to preserve bit-exact 4:4:4 pixels outside `video_regions`!
                    if video_rep.packets_sent > 0
                        && let Some(hybrid) = self.hybrid.as_mut()
                    {
                        hybrid.mark_video_fallback_for_settle();
                    }
                    report.frame_id = video_rep.frame_id.or(report.frame_id);
                    report.packets_sent += video_rep.packets_sent;
                    report.parity_packets_sent += video_rep.parity_packets_sent;
                    report.payload_bytes += video_rep.payload_bytes;
                    report.wire_bytes += video_rep.wire_bytes;
                    report.is_keyframe |= video_rep.is_keyframe;
                }
                Ok(report)
            }
        }
    }

    fn recover_missing_hybrid_video(&mut self) {
        // Only the clean-skip path guarantees the encoder references are
        // intact. Errors, partial sends and recovery requests still need IDR.
        if self.deferred_capture
            && !self.pending_hybrid_keyframe
            && self.video_frames_sent > 0
            && self.last_video_clean_vbv_drop
        {
            self.retry_full_video = true;
            self.settled_bgra_valid = false;
        } else {
            self.request_keyframe();
        }
    }

    fn emit_staged_video_region_roi(&mut self, effective_frame_id: u32, capture_ts_us: u32) {
        if self.hybrid_roi_buf.is_empty() {
            return;
        }
        let tile_size = self.config.hybrid.tile_size.clamp(16, 256) as u16;
        let count = self.hybrid_roi_buf.len();
        let mut payload = [0u8; CONTROL_SYNC_LEN];
        let mut any_sent = false;
        for idx in 0..count {
            let rect = self.hybrid_roi_buf[idx];
            let msg = ControlSync::VideoRegionRect {
                reset_regions: idx == 0,
                clear_all: false,
                x: rect.x.min(u32::from(u16::MAX)) as u16,
                y: rect.y.min(u32::from(u16::MAX)) as u16,
                width: rect.width.min(u32::from(u16::MAX)) as u16,
                height: rect.height.min(u32::from(u16::MAX)) as u16,
                tile_size,
                effective_frame_id,
            };
            if encode_control_sync_into(&msg, &mut payload).is_err() {
                continue;
            }
            let (seq, _) = self.alloc_tx_seq();
            let hdr = PacketHeader::new(
                PacketType::ControlSync,
                PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
                self.config.stream_id,
                self.tx_key_epoch,
                0,
                CodecMode::RawControl,
                seq,
                effective_frame_id,
                0,
                1,
                0,
                capture_ts_us,
            );
            if send_usp_packet(self.transport.as_ref(), &hdr, &payload).is_ok() {
                any_sent = true;
            }
        }
        if any_sent {
            self.active_hybrid_roi_sent = true;
        }
    }

    fn clear_video_region_roi(&mut self, effective_frame_id: u32, capture_ts_us: u32) {
        self.active_hybrid_roi_sent = false;
        let msg = ControlSync::VideoRegionRect {
            reset_regions: true,
            clear_all: true,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            tile_size: self.config.hybrid.tile_size.clamp(16, 256) as u16,
            effective_frame_id,
        };
        let mut payload = [0u8; CONTROL_SYNC_LEN];
        if encode_control_sync_into(&msg, &mut payload).is_err() {
            return;
        }
        let (seq, _) = self.alloc_tx_seq();
        let hdr = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            self.config.stream_id,
            self.tx_key_epoch,
            0,
            CodecMode::RawControl,
            seq,
            effective_frame_id,
            0,
            1,
            0,
            capture_ts_us,
        );
        let _ = send_usp_packet(self.transport.as_ref(), &hdr, &payload);
    }

    #[allow(clippy::too_many_arguments)]
    fn send_hybrid_block_with_retx(
        &mut self,
        packet_type: PacketType,
        codec_mode: CodecMode,
        flags: PacketFlags,
        fid: u32,
        capture_ts_us: u32,
        parity_m: u8,
        payload: &[u8],
        report: &mut SendFrameReport,
    ) -> StreamResult<()> {
        let seq_before = self.next_packet_seq;
        let base_tx_seq = self.tx_seq_counter;
        let tx_key_epoch = self.tx_key_epoch;
        let transport_epoch_gen = self.transport.tx_key_epoch_generation();
        let res = self.packetizer.packetize_and_send_observing(
            self.transport.as_ref(),
            self.config.stream_id,
            packet_type,
            codec_mode,
            flags,
            fid,
            capture_ts_us,
            &mut self.next_packet_seq,
            &[payload],
            parity_m,
            |hdr, sym_payload| {
                let sym_tx_seq =
                    base_tx_seq.wrapping_add(u64::from(hdr.packet_seq.wrapping_sub(seq_before)));
                self.hybrid_retx_cache.insert(
                    hdr,
                    sym_payload,
                    sym_tx_seq,
                    tx_key_epoch,
                    transport_epoch_gen,
                );
            },
        );
        self.advance_tx_seq_counter_by_wrap(seq_before);
        let summary = res?;
        self.record_tx_summary(report, fid, capture_ts_us, summary);
        Ok(())
    }

    fn transmit_staged_hybrid_buffers(
        &mut self,
        capture_ts_us: u32,
        report: &mut SendFrameReport,
    ) -> StreamResult<()> {
        let has_blits = !self.blit_payload_buf.is_empty();
        let has_tiles = !self.tile_payload_buf.is_empty();

        if has_blits {
            let fid = self.alloc_frame_id();
            let flags = if has_tiles {
                PacketFlags::EMPTY
            } else {
                PacketFlags::END_OF_FRAME
            };
            let mut parity_m = self.select_parity_m(self.blit_payload_buf.len());
            // Scroll `BlitOp` payloads are tiny (typically 16–64 B, 1 packet), yet losing one
            // breaks the entire scroll frame. Protect them with >= 1 parity symbol on WAN relay.
            if self.config.cc.profile == LinkProfile::WanRelay && self.config.max_fec_parity_m > 0 {
                parity_m = parity_m.max(1);
            }
            let blit_buf = std::mem::take(&mut self.blit_payload_buf);
            let res = self.send_hybrid_block_with_retx(
                PacketType::BlitOp,
                CodecMode::BlitOps,
                flags,
                fid,
                capture_ts_us,
                parity_m,
                &blit_buf,
                report,
            );
            self.blit_payload_buf = blit_buf;
            res?;
        }

        if has_tiles {
            let max_block_bytes = self
                .packetizer
                .max_frame_payload_bytes(self.transport.as_ref());
            let tile_buf = std::mem::take(&mut self.tile_payload_buf);
            let batches_res = split_encoded_tiles_into_batches(&tile_buf, max_block_bytes);
            let batches = match batches_res {
                Ok(b) => b,
                Err(err) => {
                    self.tile_payload_buf = tile_buf;
                    return Err(err);
                }
            };
            let batch_count = batches.len();
            let is_kf = self.pending_hybrid_keyframe;
            let mut send_res = Ok(());
            for (idx, (start, end)) in batches.into_iter().enumerate() {
                let fid = self.alloc_frame_id();
                let parity_m = self.select_parity_m(end - start);
                let mut tile_flags = PacketFlags::EMPTY;
                if idx == 0 && is_kf {
                    tile_flags |= PacketFlags::KEYFRAME;
                }
                if idx + 1 == batch_count {
                    tile_flags |= PacketFlags::END_OF_FRAME;
                }
                send_res = self.send_hybrid_block_with_retx(
                    PacketType::DamageTile,
                    CodecMode::YCoCgRLossless,
                    tile_flags,
                    fid,
                    capture_ts_us,
                    parity_m,
                    &tile_buf[start..end],
                    report,
                );
                if send_res.is_err() {
                    break;
                }
            }
            self.tile_payload_buf = tile_buf;
            send_res?;
            if is_kf {
                self.desktop_keyframes_sent += 1;
                self.commit_keyframe();
                report.is_keyframe = true;
            }
        }

        if has_blits || has_tiles {
            self.hybrid_frames_sent += 1;
        }
        Ok(())
    }

    fn send_view_as_video(
        &mut self,
        frame: HybridFrameView<'_>,
        capture_ts_us: u32,
    ) -> StreamResult<SendFrameReport> {
        let needed = (frame.width as usize) * (frame.height as usize) * 4;
        if self.bgra_scratch.len() != needed {
            self.bgra_scratch.resize(needed, 0);
        }
        copy_view_to_bgra(frame, &mut self.bgra_scratch);
        let surface = Arc::new(CpuFrameSurface::from_bgra(
            frame.width,
            frame.height,
            self.bgra_scratch.clone(),
        )?);
        let captured = CapturedFrame {
            frame_id: u64::from(self.next_frame_id),
            capture_ts_us: u64::from(capture_ts_us),
            width: frame.width,
            height: frame.height,
            pixel_format: HwPixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        };
        self.send_video_captured_frame(&captured)
    }

    fn try_send_captured_gpu_fast_path(
        &mut self,
        frame: &CapturedFrame,
        needs_initial_frame: bool,
    ) -> StreamResult<Option<SendFrameReport>> {
        if self.config.mode != StreamMode::HybridAdaptive
            || self.retry_full_video
            || self.video_encoder.is_none()
            || !frame.surface.is_zero_copy_gpu()
        {
            return Ok(None);
        }

        let total_pixels = u64::from(frame.width) * u64::from(frame.height);
        let dirty_area = clamped_dirty_area(frame);
        let large_dirty =
            !frame.dirty_rects.is_empty() && dirty_area.saturating_mul(5) >= total_pixels;
        let now_ms = monotonic_now_us() / 1_000;
        let cpu_tripped = self
            .hybrid
            .as_ref()
            .is_some_and(|h| h.is_cpu_overloaded(now_ms));
        let initial_gpu_keyframe =
            (needs_initial_frame || self.pending_hybrid_keyframe) && total_pixels >= 1280 * 720;

        if !(initial_gpu_keyframe || large_dirty || cpu_tripped || self.hybrid_prev_stale) {
            return Ok(None);
        }

        if self.active_hybrid_roi_sent {
            self.clear_video_region_roi(self.next_frame_id, frame.capture_ts_us as u32);
        }
        let video_rep = self.send_video_captured_frame(frame)?;
        if video_rep.packets_sent == 0 {
            // Frame was deferred under WAN backpressure: never clear pending keyframe state or
            // sync `HybridEncoder::prev_frame` against an unsent frame.
            return Ok(Some(video_rep));
        }
        self.settle_idle_ticks = 0;

        // If only tiny regions have changed for >= `resync_threshold` consecutive frames while
        // staying on GPU video (e.g. continuous typing right after switching windows), sync
        // `HybridEncoder` once so subsequent tiny edits return to crisp 4:4:4 `DamageTile`s.
        //
        // When OS capture omits `dirty_rects` (common on macOS ScreenCaptureKit or CGDisplay),
        // also treat tiny non-keyframe P-frames as sparse updates so pure typing cannot stay
        // trapped in 4:2:0 video indefinitely.
        let low_motion_pframe_bytes = ((total_pixels / 512) as usize).clamp(2_048, 12_288);
        let is_small_dirty = !frame.dirty_rects.is_empty() && !large_dirty;
        let is_empty_dirty_low_motion = frame.dirty_rects.is_empty()
            && !video_rep.is_keyframe
            && video_rep.payload_bytes > 0
            && video_rep.payload_bytes <= low_motion_pframe_bytes;
        let is_sparse_update = is_small_dirty || is_empty_dirty_low_motion;
        let resync_threshold = if self.config.cc.profile == LinkProfile::WanRelay {
            5
        } else {
            12
        };
        let should_resync = self.hybrid_prev_stale
            && !cpu_tripped
            && !initial_gpu_keyframe
            && is_sparse_update
            && {
                self.small_dirty_while_stale = self.small_dirty_while_stale.saturating_add(1);
                self.small_dirty_while_stale >= resync_threshold
            };
        if !is_sparse_update {
            self.small_dirty_while_stale = 0;
        }

        if should_resync {
            let needed = (frame.width as usize) * (frame.height as usize) * 4;
            if self.bgra_scratch.len() != needed {
                self.bgra_scratch.resize(needed, 0);
            }
            if frame.surface.read_bgra_into(&mut self.bgra_scratch).is_ok()
                && let Ok(view) = HybridFrameView::new(
                    &self.bgra_scratch,
                    frame.width,
                    frame.height,
                    HybridPixelFormat::Bgra8,
                )
                && let Some(hybrid) = self.hybrid.as_mut()
            {
                hybrid.sync_prev_frame(view);
                hybrid.mark_video_fallback_for_settle();
                self.hybrid_prev_stale = false;
                self.settled_bgra_valid = true;
                self.small_dirty_while_stale = 0;
                return Ok(Some(video_rep));
            }
        }

        self.hybrid_prev_stale = true;
        self.settled_bgra_valid = false;
        if let Some(hybrid) = self.hybrid.as_mut() {
            hybrid.mark_video_fallback_for_settle();
        }
        Ok(Some(video_rep))
    }

    /// Encodes and transmits a zero-copy GPU/CPU [`CapturedFrame`] (e.g. macOS `IOSurface` NV12
    /// into `MacVideoToolboxEncoder` or DXGI surface into `WinMfVideoEncoder`).
    pub fn send_captured_frame(&mut self, frame: &CapturedFrame) -> StreamResult<SendFrameReport> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let _ = self.poll_feedback();
        self.frames_submitted += 1;

        if frame.width != self.config.width || frame.height != self.config.height {
            let _ = self.reconfigure_resolution(frame.width, frame.height, None)?;
        }

        // Never skip the initial keyframe even if OS desktop duplication reports `is_idle` on the
        // first static grab; while post-video settle refinement is pending, advance budgeted settle
        // chunks cleanly instead of stalling forever on pointer-only idle ticks.
        let needs_initial_frame = self.hybrid_frames_sent == 0 && self.video_frames_sent == 0;
        if frame.is_idle
            && !self.pending_hybrid_keyframe
            && !self.deferred_capture
            && !self.retry_full_video
            && !needs_initial_frame
        {
            if self.has_pending_settle()
                && let Some(rep) = self.tick_pending_settle(frame)?
            {
                self.frames_submitted = self.frames_submitted.saturating_sub(1);
                return Ok(rep);
            }
            self.idle_frames += 1;
            return Ok(SendFrameReport {
                is_idle: true,
                ..SendFrameReport::default()
            });
        }

        // Retain the request, including on static input. Do not encode deltas
        // or advance the planner while waiting to retry a WAN repair.
        if self.peer_requested_repair
            && self.pending_hybrid_keyframe
            && monotonic_now_us() < self.repair_retry_us
        {
            self.deferred_capture = true;
            return Ok(SendFrameReport {
                is_idle: true,
                ..SendFrameReport::default()
            });
        }
        // Reserve at most about one frame of queued media on a paced WAN.
        // Do this before reading dirty rects or submitting either half of a
        // hybrid frame. A later retry must read the complete latest surface.
        if self.config.cc.profile == LinkProfile::WanRelay
            && self.config.mode != StreamMode::SharpDesktop
            && !needs_initial_frame
            && !self.pending_hybrid_keyframe
            && !self.ltr.recovery_pending()
        {
            // The pacer drains at the path rate, even when local production
            // has backed off. Do not penalize the same bottleneck twice.
            let slots = (self.cc.target_bitrate_bps() / (8 * 1200 * 60)).clamp(4, 48);
            let queued = self.transport.tx_queue_len();
            self.media_budget.begin_capture(queued);
            if queued >= slots as usize {
                self.wan_queue_skips += 1;
                self.deferred_capture = true;
                self.settled_bgra_valid = false;
                return Ok(SendFrameReport {
                    is_idle: true,
                    ..SendFrameReport::default()
                });
            }
        }
        let was_deferred = self.deferred_capture || self.retry_full_video;
        self.deferred_capture = false;
        match self.config.mode {
            StreamMode::UltraLowLatencyVideo => self.send_video_captured_frame(frame),
            StreamMode::SharpDesktop | StreamMode::HybridAdaptive => {
                if let Some(video_rep) =
                    self.try_send_captured_gpu_fast_path(frame, needs_initial_frame)?
                {
                    return Ok(video_rep);
                }

                let use_partial =
                    self.read_captured_surface_bgra(frame, needs_initial_frame, was_deferred)?;
                self.settle_idle_ticks = 0;
                self.small_dirty_while_stale = 0;
                let mut hints = Vec::with_capacity(frame.move_rects.len());
                for m in &frame.move_rects {
                    hints.push(HybridMoveRect::new(
                        m.src_x, m.src_y, m.dst_x, m.dst_y, m.width, m.height,
                    ));
                }
                let bgra_copy = std::mem::take(&mut self.bgra_scratch);
                let dirty_copy = std::mem::take(&mut self.hybrid_dirty_rects_buf);
                let view = HybridFrameView::new(
                    &bgra_copy,
                    frame.width,
                    frame.height,
                    HybridPixelFormat::Bgra8,
                )
                .map_err(unbezel_stream_hybrid::HybridError::Tile)?;
                let res = self.send_desktop_frame_inner(
                    view,
                    &hints,
                    frame.capture_ts_us as u32,
                    Some(frame),
                    use_partial.then_some(dirty_copy.as_slice()),
                );
                self.bgra_scratch = bgra_copy;
                self.hybrid_dirty_rects_buf = dirty_copy;
                // Avoid double-counting frames_submitted.
                self.frames_submitted = self.frames_submitted.saturating_sub(1);
                res
            }
        }
    }

    /// Reads either only the clamped OS dirty rects (when `bgra_scratch` and `HybridEncoder`'s
    /// previous reference are both valid and clean) or the full BGRA surface into `bgra_scratch`.
    /// Returns `true` when a partial dirty-rect readback succeeded and `hybrid_dirty_rects_buf`
    /// holds the clamped rects to pass into `HybridEncoder::encode_frame_with_dirty_rects`.
    fn read_captured_surface_bgra(
        &mut self,
        frame: &CapturedFrame,
        needs_initial_frame: bool,
        was_deferred: bool,
    ) -> StreamResult<bool> {
        let needed = (frame.width as usize) * (frame.height as usize) * 4;
        self.hybrid_dirty_rects_buf.clear();
        let can_partial_readback = self.settled_bgra_valid
            && self.bgra_scratch.len() == needed
            && !self.hybrid_prev_stale
            && !needs_initial_frame
            && !self.pending_hybrid_keyframe
            && !was_deferred
            && frame.move_rects.is_empty()
            && !frame.dirty_rects.is_empty()
            && self
                .hybrid
                .as_ref()
                .is_some_and(HybridEncoder::has_prev_frame);
        if can_partial_readback {
            for r in &frame.dirty_rects {
                if let Some(clamped) = r.clamp_to(frame.width, frame.height) {
                    self.hybrid_dirty_rects_buf.push(HybridRect::new(
                        clamped.x,
                        clamped.y,
                        clamped.width,
                        clamped.height,
                    ));
                }
            }
        }
        if !self.hybrid_dirty_rects_buf.is_empty() {
            if let Err(err) = frame
                .surface
                .read_bgra_rects_into(&mut self.bgra_scratch, &frame.dirty_rects)
            {
                self.settled_bgra_valid = false;
                return Err(err.into());
            }
            return Ok(true);
        }
        if self.bgra_scratch.len() != needed {
            self.bgra_scratch.resize(needed, 0);
        }
        if let Err(err) = frame.surface.read_bgra_into(&mut self.bgra_scratch) {
            self.settled_bgra_valid = false;
            return Err(err.into());
        }
        self.settled_bgra_valid = true;
        Ok(false)
    }

    /// Evaluates WAN/QUIC queue-depth backpressure for a non-keyframe delta or settle frame.
    ///
    /// Returns `true` when the sender should defer emitting the frame so the paced TX queue
    /// drains without overflowing or evicting in-flight packets.
    #[must_use]
    pub fn should_defer_wan_frame(
        profile: LinkProfile,
        pending_keyframe: bool,
        is_settle_frame: bool,
        tx_queue_len: usize,
        tx_queue_capacity: usize,
    ) -> bool {
        if profile != LinkProfile::WanRelay || pending_keyframe {
            return false;
        }
        let half_cap = tx_queue_capacity > 0 && tx_queue_len.saturating_mul(2) >= tx_queue_capacity;
        if is_settle_frame {
            tx_queue_len > 48 || half_cap
        } else {
            tx_queue_len >= 96 || half_cap
        }
    }

    fn should_defer_wan_non_keyframe(&self, is_settle_frame: bool) -> bool {
        Self::should_defer_wan_frame(
            self.config.cc.profile,
            self.pending_hybrid_keyframe,
            is_settle_frame,
            self.transport.tx_queue_len(),
            self.transport.tx_queue_capacity(),
        )
    }

    fn send_video_captured_frame(
        &mut self,
        frame: &CapturedFrame,
    ) -> StreamResult<SendFrameReport> {
        self.last_video_clean_vbv_drop = false;
        if self.video_frames_sent > 0
            && !self.ltr.recovery_pending()
            && self.should_defer_wan_non_keyframe(false)
        {
            self.deferred_capture = true;
            // Skip encoding an intermediate P-frame while the WAN pacer is still draining a deep
            // queue so we never truncate a frame halfway or corrupt the encoder DPB reference chain.
            return Ok(SendFrameReport {
                is_idle: true,
                ..SendFrameReport::default()
            });
        }
        self.video_attempt(|tx| tx.encode_and_transmit_video(frame))
    }

    // The encoder and packetizer can fail after the LTR scheduler has
    // selected a reference. Commit that decision only after the last packet.
    // Never rewind packet or block IDs once a prefix could be in flight.
    fn video_attempt(
        &mut self,
        send: impl FnOnce(&mut Self) -> StreamResult<SendFrameReport>,
    ) -> StreamResult<SendFrameReport> {
        let previous = self.ltr.clone();
        let recovery = self.last_ltr_recovery;
        self.last_video_clean_vbv_drop = false;
        let result = send(self);
        let clean_vbv_drop = self.last_video_clean_vbv_drop;
        if let Ok(report) = &result
            && report.packets_sent > 0
        {
            self.video_frames_sent += 1;
            if report.is_keyframe {
                self.video_keyframes_sent += 1;
                self.commit_keyframe();
                if let Some(hybrid) = self.hybrid.as_mut() {
                    hybrid.reset_tile_history();
                }
            }
        } else if result.is_ok() && clean_vbv_drop {
            // Hardware rate control cleanly skipped a non-IDR, non-recovery P-frame without
            // corrupting the encoder/decoder DPB or LTR slots. Restore LTR scheduling state and
            // defer cleanly until the next capture instead of forcing an all-IDR keyframe storm.
            self.ltr = previous;
            self.last_ltr_recovery = recovery;
            self.deferred_capture = true;
        } else {
            self.ltr = previous;
            // A desktop keyframe may satisfy the viewer before the next video
            // attempt. The hardware DPB can no longer use the old LTR slots.
            self.ltr.on_decoder_feedback(
                DecoderFeedback {
                    decoder_reset: true,
                    ..DecoderFeedback::default()
                },
                monotonic_now_us(),
            );
            self.last_ltr_recovery = recovery;
            self.request_keyframe();
        }
        result
    }

    fn desired_video_bitrate(&self) -> u64 {
        let cc_snap = self.cc.snapshot();
        let base_target_bps = if self.config.mode == StreamMode::HybridAdaptive
            && self.config.cc.profile == LinkProfile::WanRelay
            && self.transport.kind() == unbezel_stream_transport::TransportKind::QuicDatagram
        {
            self.media_budget.hybrid_quic_video_target(
                cc_snap.target_bitrate_bps,
                self.config.cc.loss_tracker.max_overhead_ratio,
            )
        } else {
            self.media_budget.video_target(cc_snap.target_bitrate_bps)
        };
        let qp_modulated_bps = if cc_snap.suggested_qp_delta > 0 {
            let shave_pct = (u64::from(cc_snap.suggested_qp_delta as u8).saturating_mul(2)).min(15);
            base_target_bps.saturating_mul(100 - shave_pct) / 100
        } else {
            base_target_bps
        };
        qp_modulated_bps.clamp(
            self.config.cc.min_bitrate_bps.max(200_000),
            self.config.cc.max_bitrate_bps.min(150_000_000),
        )
    }

    fn encode_and_transmit_video(
        &mut self,
        frame: &CapturedFrame,
    ) -> StreamResult<SendFrameReport> {
        let now_us = monotonic_now_us();
        if self.pending_resolution_sync {
            let _ = self.emit_resolution_change_sync(self.next_frame_id);
        }
        self.sync_native_ltr_encoder_health();
        let fid = self.next_frame_id;
        let directive = self
            .ltr
            .on_encode_frame(fid, now_us, self.pending_hybrid_keyframe);

        // Apply bitrate updates from `UspCc` when delta exceeds 5%, modulating gently with
        // `suggested_qp_delta` during overuse so hardware rate controllers drain queues faster.
        let target_bps = self.desired_video_bitrate();
        let diff = target_bps.abs_diff(self.last_encoder_bitrate_bps);
        let should_update_bitrate = diff * 20 >= self.last_encoder_bitrate_bps.max(1);

        let Some(encoder) = self.video_encoder.as_mut() else {
            return Err(StreamError::MissingVideoEncoder);
        };
        if should_update_bitrate {
            let clamped_u32 = u32::try_from(target_bps).unwrap_or(u32::MAX);
            let _ = encoder.set_bitrate(clamped_u32);
            self.last_encoder_bitrate_bps = target_bps;
        }

        let (mut base_flags, is_ltr_recovery, used_intra_refresh, mark_ltr_slot, recover_ltr_slot) =
            apply_ltr_directive_to_encoder(
                encoder.as_mut(),
                directive,
                self.ltr_native_recovery,
                &mut self.last_ltr_recovery,
            );

        let start = Instant::now();
        let slices = if mark_ltr_slot.is_some() || recover_ltr_slot.is_some() {
            encoder.encode_frame_with_ltr(frame, mark_ltr_slot, recover_ltr_slot)?
        } else {
            encoder.encode_frame(frame)?
        };
        let encode_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let native_dropped = self.ltr_native_from_encoder
            && (!encoder.supports_native_ltr() || encoder.max_ltr_slots() == 0);
        if native_dropped {
            self.ltr_native_recovery = false;
            self.ltr_native_from_encoder = false;
        }
        let has_data = slices.iter().any(|s| !s.payload.is_empty());
        let is_keyframe = slices
            .iter()
            .any(|s| s.is_keyframe && !s.payload.is_empty());
        let must_start = matches!(directive, EncodeDirective::ForceIdr { .. })
            || (is_ltr_recovery && !self.ltr_native_recovery && !used_intra_refresh)
            || (native_dropped && recover_ltr_slot.is_some());
        let clean_vbv_drop =
            !has_data && !must_start && !native_dropped && encoder.last_encode_dropped_cleanly();
        if !has_data || (must_start && !is_keyframe) {
            self.last_video_clean_vbv_drop = clean_vbv_drop;
            self.clean_encoder_skips += u64::from(clean_vbv_drop);
            return Ok(SendFrameReport {
                is_idle: true,
                encode_us,
                ..SendFrameReport::default()
            });
        }

        let fid = self.alloc_frame_id();
        let is_ltr = slices.iter().any(|s| s.is_ltr && !s.payload.is_empty());
        self.reconcile_post_encode_ltr(
            fid,
            now_us,
            directive,
            mark_ltr_slot,
            is_keyframe,
            is_ltr,
            native_dropped,
            &mut base_flags,
        );

        let mut report = SendFrameReport {
            is_keyframe,
            is_ltr_recovery,
            encode_us,
            ..SendFrameReport::default()
        };

        self.packetize_video_slices(
            &slices,
            base_flags,
            fid,
            frame.capture_ts_us as u32,
            &mut report,
        )?;
        Ok(report)
    }

    fn sync_native_ltr_encoder_health(&mut self) {
        if !self.ltr_native_from_encoder {
            return;
        }
        let Some(encoder) = self.video_encoder.as_ref() else {
            return;
        };
        let live_slots = if encoder.supports_native_ltr() {
            encoder.max_ltr_slots()
        } else {
            0
        };
        if live_slots == 0 {
            self.ltr_native_recovery = false;
            self.ltr_native_from_encoder = false;
            self.ltr.invalidate_anchors_and_require_idr();
            self.pending_hybrid_keyframe = true;
        } else if live_slots < self.ltr.slots().len() {
            self.ltr.set_slot_count(live_slots);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_post_encode_ltr(
        &mut self,
        fid: u32,
        now_us: u64,
        directive: EncodeDirective,
        mark_ltr_slot: Option<u8>,
        is_keyframe: bool,
        is_ltr: bool,
        native_dropped: bool,
        base_flags: &mut PacketFlags,
    ) {
        if native_dropped {
            // Native hardware LTR failed output validation mid-encode: never advertise an
            // unconfirmed `LTR_CANDIDATE`, clear all LTR slots, and if this output was not already
            // a verified IDR, arm an unavoidable IDR on the very next frame.
            *base_flags = base_flags.without(PacketFlags::LTR_CANDIDATE);
            if is_keyframe {
                if matches!(directive, EncodeDirective::ForceIdr { .. }) {
                    self.ltr.clear_all_slots();
                } else {
                    self.ltr.on_unplanned_idr(fid, None, now_us);
                }
                *base_flags |= PacketFlags::KEYFRAME;
            } else {
                self.ltr.invalidate_anchors_and_require_idr();
                self.pending_hybrid_keyframe = true;
            }
        } else if is_keyframe {
            *base_flags |= PacketFlags::KEYFRAME;
            if matches!(directive, EncodeDirective::ForceIdr { .. }) {
                if self.ltr_native_recovery && mark_ltr_slot.is_some() && !is_ltr {
                    if let Some(slot) = mark_ltr_slot {
                        self.ltr.clear_pending_slot(slot, fid);
                    }
                    *base_flags = base_flags.without(PacketFlags::LTR_CANDIDATE);
                } else {
                    *base_flags |= PacketFlags::LTR_CANDIDATE;
                }
            } else {
                // A periodic IDR or hardware fallback replaces the DPB too.
                // Native encoders may retain only the slot actually marked.
                let retained = if self.ltr_native_recovery {
                    mark_ltr_slot.filter(|_| is_ltr)
                } else {
                    Some(0)
                };
                self.ltr.on_unplanned_idr(fid, retained, now_us);
                if retained.is_some() {
                    *base_flags |= PacketFlags::LTR_CANDIDATE;
                } else {
                    *base_flags = base_flags.without(PacketFlags::LTR_CANDIDATE);
                }
            }
        } else if mark_ltr_slot.is_some() && !is_ltr {
            // Encoder did not mark this non-keyframe as an LTR reference (e.g., Media Foundation
            // fallback or out-of-range slot); clear the candidate bit and pending LTR slot so
            // neither sender nor receiver retains a phantom anchor.
            if let Some(slot) = mark_ltr_slot {
                self.ltr.clear_pending_slot(slot, fid);
            }
            *base_flags = base_flags.without(PacketFlags::LTR_CANDIDATE);
        }
    }

    fn packetize_video_slices(
        &mut self,
        slices: &[unbezel_stream_hw::EncodedSlice],
        base_flags: PacketFlags,
        fid: u32,
        capture_ts_us: u32,
        report: &mut SendFrameReport,
    ) -> StreamResult<()> {
        let codec_mode = video_codec_to_wire(slices[0].codec);
        let max_chunk = self
            .packetizer
            .max_symbol_chunk_bytes(self.transport.as_ref())
            .max(1);
        let max_block_bytes = self
            .packetizer
            .max_frame_payload_bytes(self.transport.as_ref());
        let single_block_syms: usize = slices
            .iter()
            .filter(|s| !s.payload.is_empty())
            .map(|s| s.payload.len().div_ceil(max_chunk))
            .sum();

        if single_block_syms <= self.config.max_fec_data_k {
            // Fast single-block path (preserves 4-slice sub-frame FEC block pipelining).
            let total_slice_bytes: usize = slices.iter().map(|s| s.payload.len()).sum();
            let parity_m = self.select_parity_m(total_slice_bytes);
            let slice_refs: Vec<&[u8]> = slices.iter().map(|s| s.payload.as_slice()).collect();
            let seq_before = self.next_packet_seq;
            let res = self.packetizer.packetize_and_send(
                self.transport.as_ref(),
                self.config.stream_id,
                PacketType::VideoSlice,
                codec_mode,
                base_flags | PacketFlags::END_OF_FRAME,
                fid,
                capture_ts_us,
                &mut self.next_packet_seq,
                &slice_refs,
                parity_m,
            );
            self.advance_tx_seq_counter_by_wrap(seq_before);
            let summary = res?;
            self.record_tx_summary(report, fid, capture_ts_us, summary);
            report.blocks_sent = 1;
        } else {
            self.send_video_multi_block(
                slices,
                codec_mode,
                base_flags,
                fid,
                capture_ts_us,
                max_block_bytes,
                report,
            )?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn send_video_multi_block(
        &mut self,
        slices: &[unbezel_stream_hw::EncodedSlice],
        codec_mode: CodecMode,
        base_flags: PacketFlags,
        first_fid: u32,
        capture_ts_us: u32,
        max_block_bytes: usize,
        report: &mut SendFrameReport,
    ) -> StreamResult<()> {
        // Oversized video IDR / 4K / 3440x1440 multi-block splitting along Annex-B NALU /
        // chunk boundaries: `END_OF_FRAME` is emitted ONLY on the final block and
        // `END_OF_SLICE` ONLY on slice boundaries -> ZERO `FrameTooLarge`!
        self.video_chunk_plan.clear();
        for (s_idx, s) in slices.iter().enumerate() {
            if s.payload.is_empty() {
                continue;
            }
            if s.payload.len() <= max_block_bytes {
                self.video_chunk_plan
                    .push((s_idx, 0, s.payload.len(), true));
            } else {
                split_annexb_into_blocks(
                    &s.payload,
                    max_block_bytes,
                    &mut self.video_block_ranges,
                )?;
                let chunk_total = self.video_block_ranges.len();
                for (c_idx, &(start_off, end_off)) in self.video_block_ranges.iter().enumerate() {
                    self.video_chunk_plan.push((
                        s_idx,
                        start_off,
                        end_off,
                        c_idx + 1 == chunk_total,
                    ));
                }
            }
        }

        let total_blocks = self.video_chunk_plan.len();
        let chunk_plan = std::mem::take(&mut self.video_chunk_plan);
        for (block_idx, &(s_idx, start_off, end_off, is_slice_end)) in chunk_plan.iter().enumerate()
        {
            let block_fid = if block_idx == 0 {
                first_fid
            } else {
                self.alloc_frame_id()
            };
            let is_last_block = block_idx + 1 == total_blocks;
            let block_flags = if is_last_block {
                base_flags | PacketFlags::END_OF_FRAME
            } else {
                base_flags
            };
            // Block 0 always carries `slice_id = 0`; continuation blocks carry `>= 1` so the
            // receiver unambiguously identifies continuation blocks even under UDP reordering.
            let wire_slice_id = block_idx.min(13) as u8;
            let block_payload = &slices[s_idx].payload[start_off..end_off];
            let parity_m = self.select_parity_m(block_payload.len());
            let seq_before = self.next_packet_seq;
            let res = self.packetizer.packetize_and_send_block(
                self.transport.as_ref(),
                self.config.stream_id,
                PacketType::VideoSlice,
                codec_mode,
                block_flags,
                block_fid,
                capture_ts_us,
                &mut self.next_packet_seq,
                wire_slice_id,
                is_slice_end,
                block_payload,
                parity_m,
            );
            self.advance_tx_seq_counter_by_wrap(seq_before);
            let summary = res?;
            self.record_tx_summary(report, block_fid, capture_ts_us, summary);
        }
        self.video_chunk_plan = chunk_plan;
        report.frame_id = Some(first_fid);
        report.blocks_sent = total_blocks;
        self.video_multi_block_frames += 1;
        Ok(())
    }

    /// Returns a live telemetry snapshot of sender congestion control, FEC, LTR, PLL, and transport.
    pub fn stats(&self) -> SenderStats {
        let ltr_stats = self.ltr.stats();
        SenderStats {
            frames_submitted: self.frames_submitted,
            decode_backpressure_skips: self.decode_backpressure_skips,
            wan_queue_skips: self.wan_queue_skips,
            clean_encoder_skips: self.clean_encoder_skips,
            encoder_bitrate_bps: self.last_encoder_bitrate_bps,
            idle_frames: self.idle_frames,
            hybrid_frames_sent: self.hybrid_frames_sent,
            video_frames_sent: self.video_frames_sent,
            video_keyframes_sent: self.video_keyframes_sent,
            desktop_keyframes_sent: self.desktop_keyframes_sent,
            video_multi_block_frames: self.video_multi_block_frames,
            audio_frames_sent: self.audio_frames_sent,
            cursor_moves_sent: self.cursor_moves_sent,
            cursor_shapes_sent: self.cursor_shapes_sent,
            cursor_cache_hits: self.cursor_cache.hits(),
            packets_sent: self.packets_sent,
            fec_parity_packets_sent: self.fec_parity_packets_sent,
            payload_bytes_sent: self.payload_bytes_sent,
            wire_bytes_sent: self.wire_bytes_sent,
            feedback_acks_received: self.feedback_acks_received,
            control_syncs_received: self.control_syncs_received,
            target_bitrate_bps: self.cc.target_bitrate_bps(),
            last_fec_parity_m: self.last_fec_parity_m,
            ltr_recoveries: ltr_stats.ltr_recoveries,
            idr_fallbacks: ltr_stats.idr_fallbacks,
            ltr_confirmations: ltr_stats.ltr_confirmations,
            vsync_capture_interval_us: self.vsync_pll.snapshot().capture_interval_us,
            cc: self.cc.snapshot(),
            transport: self.transport.telemetry(),
        }
    }

    /// Cleanly shuts down the underlying UDP/QUIC transport and hardware video encoder.
    pub fn shutdown(&mut self) {
        if self.shutdown_called {
            return;
        }
        self.shutdown_called = true;
        if let Some(enc) = self.video_encoder.as_mut() {
            let _ = enc.flush();
        }
        self.transport.shutdown();
    }

    fn alloc_frame_id(&mut self) -> u32 {
        let fid = self.next_frame_id;
        self.next_frame_id = frame_id_wrapping_add(self.next_frame_id, 1);
        fid
    }

    fn select_parity_m(&mut self, payload_bytes: usize) -> u8 {
        let mtu_chunk = self
            .transport
            .max_datagram_payload()
            .saturating_sub(unbezel_stream_proto::FEC_SYMBOL_PREFIX_LEN)
            .max(64);
        let est_k = payload_bytes
            .max(1)
            .div_ceil(mtu_chunk)
            .clamp(1, self.config.max_fec_data_k) as u8;
        let rec = self.cc.recommend_fec(est_k);
        let parity_m = rec
            .parity_m
            .max(self.config.min_fec_parity_m)
            .min(self.config.max_fec_parity_m as u8);
        self.last_fec_parity_m = parity_m;
        parity_m
    }

    fn record_tx_summary(
        &mut self,
        report: &mut SendFrameReport,
        frame_id: u32,
        capture_ts_us: u32,
        summary: crate::packetizer::PacketizeSummary,
    ) {
        let pkts = usize::from(summary.data_k) + usize::from(summary.parity_m);
        if pkts > 0 {
            let start_seq = self.next_packet_seq.wrapping_sub(pkts as u16);
            self.twcc
                .record_range(start_seq, pkts, capture_ts_us, monotonic_now_us());
        }
        report.frame_id = Some(frame_id);
        report.packets_sent += pkts;
        report.parity_packets_sent += usize::from(summary.parity_m);
        report.payload_bytes += summary.payload_bytes;
        report.wire_bytes += summary.wire_bytes;
        report.blocks_sent += 1;

        self.packets_sent += pkts as u64;
        self.fec_parity_packets_sent += u64::from(summary.parity_m);
        self.payload_bytes_sent += summary.payload_bytes as u64;
        self.wire_bytes_sent += summary.wire_bytes as u64;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn handle_feedback_ack(&mut self, ack: FeedbackAck, now_us: u64) {
        self.handle_feedback_ack_for_stream(self.config.stream_id, ack, now_us);
    }

    #[allow(clippy::too_many_lines)]
    fn handle_feedback_ack_for_stream(&mut self, stream_id: u8, ack: FeedbackAck, now_us: u64) {
        if self.resolution_retry.is_some_and(|retry| {
            retry
                .attempts
                .into_iter()
                .flatten()
                .any(|seq| ack.is_acked(seq))
        }) {
            self.resolution_retry = None;
        }
        // 1. Feed exact SACK bitmap sequence observations into the sender's Gilbert-Elliott tracker
        //    and transport-plane UDP GSO probe controller.
        {
            let high = ack.highest_packet_seq;
            let jump = self
                .last_sack_high
                .map(|prev| unbezel_stream_core::seq_diff(high, prev));

            // Ignore ancient out-of-order FeedbackAcks entirely so we never rewind `last_sack_high`
            // or corrupt sequence-window state.
            if jump.is_none_or(|d| d >= -64) {
                self.transport
                    .on_gso_sack_feedback(stream_id, high, ack.sack_bitmap);
                let tracker = self.cc.loss_tracker_mut();
                if let Some(d) = jump
                    && d > 64
                    && let Some(prev) = self.last_sack_high
                {
                    let unseen_end = high.wrapping_sub(64);
                    let mut seq = prev.wrapping_add(1);
                    let steps = (d - 64).min(256);
                    for _ in 0..steps {
                        tracker.on_packet_seq(seq);
                        if seq == unseen_end {
                            break;
                        }
                        seq = seq.wrapping_add(1);
                    }
                }
                for back in (1u16..=64).rev() {
                    if ((ack.sack_bitmap >> (back - 1)) & 1) != 0 {
                        tracker.on_packet_seq(high.wrapping_sub(back));
                    }
                }
                tracker.on_packet_seq(high);

                if jump.is_none_or(|d| d > 0) {
                    self.last_sack_high = Some(high);
                }

                // If receiver explicitly signaled FEC recovery or unrecoverable loss before the
                // reorder window finalized a gap, record an immediate loss event so adaptive FEC
                // ramps immediately.
                let explicit_loss = ack.flags.contains(FeedbackFlags::FEC_RECOVERED)
                    || ack.flags.contains(FeedbackFlags::REQUEST_LTR_RECOVERY);
                if explicit_loss && tracker.estimated_loss_rate() < 0.01 {
                    tracker.observe_finalized(true);
                }
            }
        }

        // 2. Consume receiver decode-pipeline backpressure (`decode_queue_depth`) and calibrate
        //    OWD queuing delay with sender-side TWCC transmit timestamps + receiver-matched
        //    transport pacing wait (`0.85 * min_group_wait + 0.15 * latest_wait`, `0.30` EWMA)
        //    so MicrosecondPacer queueing never deadlocks WAN bitrate while genuine network
        //    congestion above pacing wait stays fully visible.
        // Several SACK checkpoints can report the same queued batch. Count
        // overload at most once per capture, but allow periodic clean ACKs
        // to restore full rate even while the desktop is static.
        if ack.decode_queue_depth <= 1
            || self
                .last_cc_feedback_sig
                .is_none_or(|(_, ts, ..)| ts != ack.echo_capture_ts_us)
        {
            self.cc.on_decode_queue_depth(ack.decode_queue_depth);
        }
        let rx_ctrl_interval_us = if self.config.cc.profile == LinkProfile::WanRelay {
            100_000
        } else {
            16_000
        };
        let transport = self.transport.as_ref();
        let twcc_cal = self.twcc.calibrate_feedback_with_tx_wait(
            ack.highest_packet_seq,
            ack.echo_capture_ts_us,
            f64::from(ack.owd_gradient_us.max(0)),
            rx_ctrl_interval_us,
            now_us,
            |seq| transport.tx_queue_wait_us(seq),
        );
        if let Some(rtt_us) = twcc_cal.tx_rtt_us {
            self.last_twcc_rtt_us = Some(rtt_us);
        }
        let queue_delay_us = twcc_cal.calibrated_queue_delay_us;
        let congestion_warning = ack.flags.contains(FeedbackFlags::CONGESTION_WARNING);
        self.last_raw_owd_us = ack.owd_gradient_us;
        self.last_cal_owd_us = queue_delay_us.round().clamp(0.0, f64::from(u32::MAX)) as u32;
        self.last_sender_jitter_us = twcc_cal.encode_jitter_us;
        self.last_recv_rate_kbps = ack.recv_rate_kbps;
        self.last_congestion_warning = congestion_warning;
        // When receiver raised `CONGESTION_WARNING` strictly from uncalibrated sender-side encode
        // or pacer wait (calibrated network queue well below target), suppress the synthetic
        // positive gradient so congestion control ramps freely on clean links.
        let pacer_explained_warning =
            twcc_cal.encode_jitter_us > 0 && queue_delay_us <= self.cc.target_queue_us() * 0.65;
        let delay_gradient = if congestion_warning && !pacer_explained_warning {
            0.12
        } else {
            0.0
        };
        let delivery_rate_bps = u64::from(ack.recv_rate_kbps).saturating_mul(1_000);
        // Only advance congestion control on fresh media feedback observations — periodic idle
        // heartbeats or 5 ms audio-only ACKs repeating the exact same frozen receiver CC metrics
        // (`echo_capture_ts_us`, `owd_gradient_us`, `recv_rate_kbps`, `CONGESTION_WARNING`) still
        // update SACK / decode backlog / LTR / keyframe above without re-triggering stale cuts
        // once `residual_pacer_us` ages out.
        let media_metrics = (
            ack.echo_capture_ts_us,
            ack.owd_gradient_us,
            ack.recv_rate_kbps,
            congestion_warning,
        );
        let is_fresh_media_feedback = match self.last_cc_feedback_sig {
            Some((prev_seq, prev_cap, prev_owd, prev_rate, prev_warn))
                if media_metrics == (prev_cap, prev_owd, prev_rate, prev_warn) =>
            {
                twcc_cal
                    .matched_media_seq
                    .is_some_and(|seq| prev_seq != Some(seq))
            }
            _ => true,
        };
        if is_fresh_media_feedback {
            if self.config.cc.profile == LinkProfile::WanRelay {
                self.media_budget.observe(
                    now_us,
                    delivery_rate_bps,
                    self.cc.target_bitrate_bps(),
                    self.config.cc.min_bitrate_bps,
                    (self.transport.kind()
                        == unbezel_stream_transport::TransportKind::EncryptedRelay)
                        .then_some(self.wire_bytes_sent),
                );
            }
            self.last_cc_feedback_sig = Some((
                twcc_cal.matched_media_seq,
                media_metrics.0,
                media_metrics.1,
                media_metrics.2,
                media_metrics.3,
            ));
            self.cc
                .on_rate_feedback(now_us, queue_delay_us, delay_gradient, delivery_rate_bps);
        }

        if let Some(pacer) = self.pacer.as_ref() {
            let headroom_pct = if self.config.cc.profile == LinkProfile::WanRelay {
                125
            } else {
                135
            };
            let paced = (self.cc.target_bitrate_bps() * headroom_pct) / 100;
            pacer.set_target_bps(paced);
        }

        // 3. Drive LtrController from receiver's LTR ACK / recovery flags.
        //    Never pass a bogus `last_good_frame_id: 0` when `LTR_ACK_VALID` is clear (which
        //    would falsely confirm PendingAck frame 0 even if the initial IDR was dropped!).
        let unrecoverable = if ack.flags.contains(FeedbackFlags::REQUEST_LTR_RECOVERY) {
            Some(frame_id_wrapping_sub(self.next_frame_id, 1))
        } else {
            None
        };
        let decoder_reset = ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME);
        if decoder_reset {
            if !self.pending_hybrid_keyframe {
                self.request_keyframe();
                self.peer_requested_repair = self.config.cc.profile == LinkProfile::WanRelay;
            }
            self.ltr.on_decoder_feedback(
                DecoderFeedback {
                    last_good_frame_id: ack.ltr_frame_id,
                    acked_ltr_frame_id: None,
                    unrecoverable_frame_id: unrecoverable,
                    decoder_reset: true,
                },
                now_us,
            );
        } else if ack.flags.contains(FeedbackFlags::LTR_ACK_VALID) {
            self.ltr.on_decoder_feedback(
                DecoderFeedback {
                    last_good_frame_id: ack.ltr_frame_id,
                    acked_ltr_frame_id: Some(ack.ltr_frame_id),
                    unrecoverable_frame_id: unrecoverable,
                    decoder_reset: false,
                },
                now_us,
            );
        } else if let Some(lost_id) = unrecoverable {
            self.ltr.on_unrecoverable_loss(lost_id);
        }
    }

    fn handle_control_sync(
        &mut self,
        ctrl: ControlSync,
        now_us: u64,
        nack_deadline: Instant,
        nack_budget_exhausted: &mut bool,
    ) -> StreamResult<()> {
        match ctrl {
            ControlSync::VsyncPhase { phase_error_us, .. } => {
                // Convert filtered phase error back into margin relative to target margin.
                let target_margin = self.config.vsync_pll.target_margin_us;
                self.vsync_pll
                    .update_margin_us(target_margin + f64::from(phase_error_us));
            }
            ControlSync::LtrRequest {
                force_idr,
                base_ltr_frame_id,
                ..
            } => {
                if force_idr {
                    self.request_keyframe();
                }
                self.ltr.on_decoder_feedback(
                    DecoderFeedback {
                        last_good_frame_id: base_ltr_frame_id,
                        acked_ltr_frame_id: Some(base_ltr_frame_id),
                        unrecoverable_frame_id: Some(frame_id_wrapping_sub(self.next_frame_id, 1)),
                        decoder_reset: force_idr,
                    },
                    now_us,
                );
            }
            ControlSync::MtuProbe {
                probe_id,
                probe_mtu,
                ..
            } => {
                if *nack_budget_exhausted {
                    return Ok(());
                }
                let reply = ControlSync::MtuProbeReply {
                    probe_id,
                    acked_mtu: probe_mtu,
                    rx_ts_us: now_us as u32,
                };
                let mut payload = [0u8; CONTROL_SYNC_LEN];
                encode_control_sync_into(&reply, &mut payload)?;
                let (seq, _) = self.alloc_tx_seq();
                let hdr = PacketHeader::new(
                    PacketType::ControlSync,
                    PacketFlags::EMPTY,
                    self.config.stream_id,
                    self.tx_key_epoch,
                    0,
                    CodecMode::RawControl,
                    seq,
                    self.next_frame_id,
                    0,
                    1,
                    0,
                    now_us as u32,
                );
                match send_usp_packet_until(self.transport.as_ref(), &hdr, &payload, nack_deadline)
                {
                    Ok(()) => {}
                    Err(StreamError::Transport(
                        unbezel_stream_transport::TransportError::QueueFull
                        | unbezel_stream_transport::TransportError::PoolExhausted,
                    )) => {
                        *nack_budget_exhausted = true;
                    }
                    Err(err) => return Err(err),
                }
            }
            ControlSync::Resume {
                request_keyframe: true,
                ..
            } => {
                self.request_keyframe();
            }
            ControlSync::Nack {
                frame_id,
                base_sym_idx,
                missing_mask_lo,
                missing_mask_hi,
            } => {
                let missing_mask = u64::from(missing_mask_lo) | (u64::from(missing_mask_hi) << 32);
                self.handle_hybrid_nack(
                    frame_id,
                    base_sym_idx,
                    missing_mask,
                    now_us,
                    nack_deadline,
                    nack_budget_exhausted,
                );
            }
            ControlSync::MtuProbeReply { .. }
            | ControlSync::Pause { .. }
            | ControlSync::Resume { .. }
            | ControlSync::KeyEpochRotate { .. }
            | ControlSync::ResolutionChange { .. }
            | ControlSync::VideoRegionRect { .. } => {}
        }
        Ok(())
    }

    fn handle_hybrid_nack(
        &mut self,
        frame_id: u32,
        base_sym_idx: u8,
        missing_mask: u64,
        now_us: u64,
        nack_deadline: Instant,
        nack_budget_exhausted: &mut bool,
    ) {
        let target_fid = frame_id & unbezel_stream_proto::FRAME_ID_MASK;
        let mut remaining = missing_mask;
        if remaining == 0 || *nack_budget_exhausted {
            return;
        }
        let total_slots = self.hybrid_retx_cache.meta.len();
        let start = self.hybrid_retx_cache.cursor;
        let current_epoch_gen = self.transport.tx_key_epoch_generation();
        let mut sent = 0usize;

        for step in 0..total_slots {
            if remaining == 0 || sent >= MAX_RETX_PER_NACK || *nack_budget_exhausted {
                break;
            }
            let idx = (start + step) % total_slots;
            let meta = self.hybrid_retx_cache.meta[idx];
            if !meta.valid || meta.frame_id != target_fid || meta.sym_idx < base_sym_idx {
                continue;
            }
            let rel = meta.sym_idx - base_sym_idx;
            if rel >= 64 {
                continue;
            }
            let bit = 1u64 << rel;
            if (remaining & bit) == 0 {
                continue;
            }
            remaining &= !bit;

            // SECURITY (RFC §3.3): Reject & invalidate entries from another key epoch, a prior
            // transport epoch rotation (`UdpMediaTransport::request_tx_epoch_rotation`), or whose
            // transmission distance across ALL traffic types reached >= 32,768 packets so 16-bit
            // `packet_seq` wraparound can NEVER collide a deterministic 12-byte AEAD nonce.
            if meta.key_epoch != self.tx_key_epoch
                || meta.transport_epoch_gen != current_epoch_gen
                || self.tx_seq_counter.saturating_sub(meta.inserted_tx_seq)
                    >= HYBRID_RETX_MAX_TX_SEQ_AGE
            {
                self.hybrid_retx_cache.meta[idx].valid = false;
                continue;
            }

            if meta.retx_count >= MAX_RETX_PER_SYMBOL {
                continue;
            }
            if meta.retx_count > 0
                && now_us.saturating_sub(meta.last_retx_ts_us) < MIN_RETX_INTERVAL_US
            {
                continue;
            }
            if sent > 0 && Instant::now() >= nack_deadline {
                *nack_budget_exhausted = true;
                break;
            }

            // Reserve & advance `packet_seq` / `tx_seq_counter` BEFORE handing to transport so
            // even a failed send never reuses a sequence number or AEAD nonce.
            let (fresh_seq, _) = self.alloc_tx_seq();
            let hdr = PacketHeader::new(
                meta.packet_type,
                meta.flags.without(PacketFlags::ENCRYPTED) | PacketFlags::RETRANSMIT_HINT,
                self.config.stream_id,
                self.tx_key_epoch,
                meta.slice_id,
                meta.codec_mode,
                fresh_seq,
                meta.frame_id,
                meta.sym_idx,
                meta.data_k,
                meta.parity_m,
                meta.capture_ts_us,
            );
            let payload = self.hybrid_retx_cache.payload(idx);
            let payload_len = payload.len();
            if send_usp_packet_until(self.transport.as_ref(), &hdr, payload, nack_deadline).is_err()
            {
                *nack_budget_exhausted = true;
                break;
            }
            self.hybrid_retx_cache.meta[idx].retx_count = meta.retx_count.saturating_add(1);
            self.hybrid_retx_cache.meta[idx].last_retx_ts_us = now_us;
            let wire_bytes = payload_len + MEDIA_OVERHEAD_LEN;
            self.packets_sent += 1;
            self.payload_bytes_sent += payload_len as u64;
            self.wire_bytes_sent += wire_bytes as u64;
            self.nack_retransmits_sent += 1;
            sent += 1;
        }
    }
}

impl Drop for UspSender {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_hybrid_encoder(
    config: &SenderConfig,
    has_video_encoder: bool,
    max_single_tile_area: u64,
) -> StreamResult<Option<HybridEncoder>> {
    match config.mode {
        StreamMode::UltraLowLatencyVideo => Ok(None),
        StreamMode::SharpDesktop => {
            let mut hcfg = config.hybrid;
            hcfg.enable_video_routing = false;
            hcfg.max_tile_merge_area = hcfg.max_tile_merge_area.min(max_single_tile_area);
            Ok(Some(HybridEncoder::new(
                config.width,
                config.height,
                config.hybrid_pixel_format,
                hcfg,
            )?))
        }
        StreamMode::HybridAdaptive => {
            let mut hcfg = config.hybrid;
            if !has_video_encoder {
                // Never drop MotionVideo pixels when no HW video encoder is attached.
                hcfg.enable_video_routing = false;
            }
            hcfg.max_tile_merge_area = hcfg.max_tile_merge_area.min(max_single_tile_area);
            Ok(Some(HybridEncoder::new(
                config.width,
                config.height,
                config.hybrid_pixel_format,
                hcfg,
            )?))
        }
    }
}

fn apply_ltr_directive_to_encoder(
    encoder: &mut dyn HardwareVideoEncoder,
    directive: EncodeDirective,
    ltr_native_recovery: bool,
    last_ltr_recovery: &mut Option<(u32, u8)>,
) -> (PacketFlags, bool, bool, Option<u8>, Option<u8>) {
    let mut base_flags = PacketFlags::EMPTY;
    let mut is_ltr_recovery = false;
    let mut used_intra_refresh = false;
    let mut mark_ltr_slot = None;
    let mut recover_ltr_slot = None;
    match directive {
        EncodeDirective::ForceIdr { mark_as_ltr_slot } => {
            encoder.force_keyframe();
            if mark_as_ltr_slot.is_some() {
                base_flags |= PacketFlags::LTR_CANDIDATE;
            }
            if ltr_native_recovery {
                mark_ltr_slot = mark_as_ltr_slot;
            }
        }
        EncodeDirective::RecoverFromLtr {
            reference_frame_id,
            reference_slot,
            mark_as_ltr_slot,
        } => {
            *last_ltr_recovery = Some((reference_frame_id, reference_slot));
            is_ltr_recovery = true;
            base_flags |= PacketFlags::RETRANSMIT_HINT;
            if mark_as_ltr_slot.is_some() {
                base_flags |= PacketFlags::LTR_CANDIDATE;
            }
            if ltr_native_recovery {
                mark_ltr_slot = mark_as_ltr_slot;
                recover_ltr_slot = Some(reference_slot);
            } else if encoder.request_intra_refresh(6) {
                // Smooth non-IDR intra-refresh recovery wave eliminates IDR bitrate spikes on
                // encoders without hardware LTR slots.
                used_intra_refresh = true;
            } else {
                encoder.force_keyframe();
            }
        }
        EncodeDirective::NormalPFrame { mark_as_ltr_slot } => {
            if mark_as_ltr_slot.is_some() {
                base_flags |= PacketFlags::LTR_CANDIDATE;
            }
            if ltr_native_recovery {
                mark_ltr_slot = mark_as_ltr_slot;
            }
        }
    }
    (
        base_flags,
        is_ltr_recovery,
        used_intra_refresh,
        mark_ltr_slot,
        recover_ltr_slot,
    )
}

fn validate_audio_frame_args(
    pcm_len: usize,
    channels: u8,
    sample_rate_hz: u32,
) -> StreamResult<(u8, u16)> {
    let ch = usize::from(channels);
    if ch == 0 || ch > MAX_AUDIO_CHANNELS {
        return Err(StreamError::InvalidConfig("audio channels must be 1 or 2"));
    }
    if sample_rate_hz == 0 || !sample_rate_hz.is_multiple_of(1_000) {
        return Err(StreamError::InvalidConfig(
            "audio sample_rate_hz must be a non-zero multiple of 1000 (e.g. 48000)",
        ));
    }
    let khz = if sample_rate_hz == AUDIO_SAMPLE_RATE_HZ {
        AUDIO_SAMPLE_RATE_KHZ
    } else {
        u8::try_from(sample_rate_hz / 1_000)
            .map_err(|_| StreamError::InvalidConfig("audio sample_rate_hz out of range"))?
    };
    if !pcm_len.is_multiple_of(ch) {
        return Err(StreamError::InvalidConfig(
            "audio PCM buffer length must be a multiple of channels",
        ));
    }
    let frame_samples = pcm_len / ch;
    if frame_samples == 0 || frame_samples > MAX_AUDIO_FRAME_SAMPLES {
        return Err(StreamError::InvalidConfig(
            "audio frame_samples must be in 1..=960",
        ));
    }
    Ok((khz, frame_samples as u16))
}

fn clamped_dirty_area(frame: &CapturedFrame) -> u64 {
    let total = u64::from(frame.width).saturating_mul(u64::from(frame.height));
    let mut area = 0u64;
    for r in &frame.dirty_rects {
        let x0 = r.x.min(frame.width);
        let y0 = r.y.min(frame.height);
        let x1 = r.x.saturating_add(r.width).min(frame.width);
        let y1 = r.y.saturating_add(r.height).min(frame.height);
        let w = u64::from(x1.saturating_sub(x0));
        let h = u64::from(y1.saturating_sub(y0));
        area = area.saturating_add(w.saturating_mul(h)).min(total);
        if area >= total {
            break;
        }
    }
    area
}

fn copy_view_to_bgra(frame: HybridFrameView<'_>, dst: &mut [u8]) {
    let row_bytes = (frame.width as usize) * 4;
    match frame.format {
        HybridPixelFormat::Bgra8 => {
            for y in 0..frame.height {
                let off = (y as usize) * row_bytes;
                dst[off..off + row_bytes].copy_from_slice(frame.row_bytes(y));
            }
        }
        HybridPixelFormat::Rgba8 => {
            for y in 0..frame.height {
                let src_row = frame.row_bytes(y);
                let off = (y as usize) * row_bytes;
                let dst_row = &mut dst[off..off + row_bytes];
                let (s_chunks, _) = src_row.as_chunks::<4>();
                let (d_chunks, _) = dst_row.as_chunks_mut::<4>();
                for (s, d) in s_chunks.iter().zip(d_chunks.iter_mut()) {
                    *d = [s[2], s[1], s[0], s[3]];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod commit;
    mod display;

    use super::*;
    use unbezel_stream_proto::MAX_FRAME_ID;
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
    };

    #[test]
    fn relay_rate_mismatch_limits_media_even_with_empty_local_queue() {
        let mut budget = WanMediaBudget::default();
        let target = 32_000_000;
        let mut bytes = 1_000_000;
        let mut sample = |now, increment| {
            bytes += increment;
            budget.observe(now, 4_000_000, target, 2_000_000, Some(bytes));
            budget.apply(target)
        };
        assert_eq!(sample(0, 0), target);
        // Fully delivered 4 Mbps, then a short burst and a pause.
        assert_eq!(sample(200_000, 100_000), target);
        assert_eq!(sample(400_000, 300_000), target);
        assert_eq!(sample(600_000, 0), target);
        assert_eq!(sample(800_000, 300_000), target);
        assert_eq!(sample(1_000_000, 300_000), 25_600_000);
        assert!(sample(1_200_000, 300_000) < 25_600_000);
        assert_eq!(sample(3_000_000, 0), target);
    }

    #[test]
    fn hybrid_quic_reserves_overhead_once_and_never_exceeds_cc() {
        let mut budget = WanMediaBudget {
            video_probe: Some(13_500_000),
            ..WanMediaBudget::default()
        };
        assert_eq!(
            budget.hybrid_quic_video_target(32_000_000, 0.35),
            10_000_000
        );
        assert_eq!(budget.video_target(32_000_000), 13_500_000);
        assert_eq!(budget.hybrid_quic_video_target(8_000_000, 0.35), 8_000_000);
        budget.limit = Some(5_000_000);
        assert_eq!(budget.hybrid_quic_video_target(32_000_000, 0.35), 5_000_000);
    }

    #[test]
    fn wan_video_only_probes_on_demonstrated_throughput() {
        let mut budget = WanMediaBudget {
            video_probe: Some(8_000_000),
            ..WanMediaBudget::default()
        };
        let target = 32_000_000;
        for n in 0..20 {
            budget.observe(n * 200_000, 1_500_000, target, 2_000_000, None);
        }
        assert_eq!(budget.video_target(target), 8_000_000);
        assert_eq!(budget.apply(target), target);
        for n in 20..50 {
            budget.observe(n * 200_000, target, target, 2_000_000, None);
            if n == 20 {
                assert_eq!(budget.video_target(target), 8_500_000);
            }
        }
        assert_eq!(budget.video_target(target), target);
        assert_eq!(budget.video_target(2_000_000), 2_000_000);
        assert_eq!(WanMediaBudget::default().video_target(target), target);
    }

    #[test]
    fn wan_media_budget_requires_sustained_backlog_and_recovers() {
        let mut budget = WanMediaBudget::default();
        let target = 32_000_000;
        let sample = |budget: &mut WanMediaBudget, now, queue, rate| {
            budget.begin_capture(queue);
            budget.observe(now, rate, target, 2_000_000, None);
            budget.apply(target)
        };
        // A low delivery rate alone can mean an easy-to-compress scene.
        for n in 0..10 {
            budget.observe(n * 250_000, 4_000_000, target, 2_000_000, None);
            assert_eq!(budget.apply(target), target);
        }
        let mut budget = WanMediaBudget::default();
        assert_eq!(sample(&mut budget, 0, 30, 8_000_000), target);
        assert_eq!(sample(&mut budget, 30_000, 30, 8_000_000), target);
        assert_eq!(sample(&mut budget, 250_000, 30, 8_000_000), 25_600_000);
        assert_eq!(budget.apply(2_000_000), 2_000_000);
        for n in 2..=7 {
            sample(&mut budget, n * 250_000, 30, 8_000_000);
        }
        assert_eq!(budget.apply(target), 7_200_000);
        assert!(sample(&mut budget, 2_000_000, 0, 8_000_000) > 7_200_000);
        assert_eq!(sample(&mut budget, 3_500_000, 0, 1_000), target);
        assert_eq!(sample(&mut budget, 3_750_000, 20, 1_000), target);
    }

    #[test]
    fn sack_checkpoints_for_one_capture_do_not_throttle_decode() {
        let (client, _server) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();
        for seq in 1..=5 {
            let ack = FeedbackAck {
                highest_packet_seq: seq * 32,
                decode_queue_depth: 6,
                flags: FeedbackFlags::NONE,
                echo_capture_ts_us: if seq < 5 { 1000 } else { 2000 },
                sack_bitmap: u64::MAX,
                owd_gradient_us: 0,
                ltr_frame_id: 0,
                ltr_slot_id: 0,
                recv_rate_kbps: 10_000,
            };
            sender.handle_feedback_ack(ack, 5_000 + u64::from(seq));
            assert_eq!(
                sender.recommended_fps_divisor(),
                if seq < 5 { 1 } else { 2 }
            );
        }
    }

    #[test]
    fn feedback_ack_recovery_wraps_24bit_frame_id_cleanly() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        // Simulate 24-bit wraparound: last transmitted frame was `0x00FF_FFFF`, so `next_frame_id`
        // wrapped to `0`.
        sender.next_frame_id = 0;
        let ack = FeedbackAck {
            highest_packet_seq: 10,
            decode_queue_depth: 0,
            flags: FeedbackFlags::LTR_ACK_VALID | FeedbackFlags::REQUEST_LTR_RECOVERY,
            echo_capture_ts_us: 1000,
            sack_bitmap: u64::MAX,
            owd_gradient_us: 0,
            ltr_frame_id: MAX_FRAME_ID - 5,
            ltr_slot_id: 0,
            recv_rate_kbps: 10_000,
        };
        // Prime an LTR slot first so recovery request is observed cleanly without wraparound bugs.
        let _ = sender.ltr.on_encode_frame(MAX_FRAME_ID - 5, 100, false);
        sender.handle_feedback_ack(ack, 200);
        assert_eq!(frame_id_wrapping_sub(sender.next_frame_id, 1), MAX_FRAME_ID);
        assert!(sender.ltr.recovery_pending());
    }

    #[test]
    fn fec_parity_ramps_on_loss_and_decays_to_zero_after_clean_sacks() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        cfg.cc.loss_tracker.clean_hold_packets = 200;
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        assert_eq!(sender.cc().recommend_fec(16).parity_m, 0);

        // Deliver seq 0..=20 with a 2-packet burst missing (seq 5 and 6 dropped).
        let mut sack_loss = (1u64 << 20) - 1;
        sack_loss &= !(1u64 << (20 - 5 - 1));
        sack_loss &= !(1u64 << (20 - 6 - 1));
        let ack_loss = FeedbackAck {
            highest_packet_seq: 20,
            decode_queue_depth: 0,
            flags: FeedbackFlags::FEC_RECOVERED,
            echo_capture_ts_us: 1_000,
            sack_bitmap: sack_loss,
            owd_gradient_us: 100,
            ltr_frame_id: 0,
            ltr_slot_id: 0xFF,
            recv_rate_kbps: 20_000,
        };
        sender.handle_feedback_ack(ack_loss, 10_000);
        assert!(
            sender.cc().recommend_fec(16).parity_m > 0,
            "parity_m must ramp immediately on SACK-reported burst loss"
        );

        // Deliver 560 clean packets across 35 consecutive FeedbackAcks (16 pkts each, matching
        // live per-frame ACKs). Verify `clean_streak` advances and parity decays all the way to 0!
        let mut high = 20u16;
        let mut ts = 20_000u64;
        for _ in 0..35 {
            high = high.wrapping_add(16);
            ts += 16_000;
            let clean_ack = FeedbackAck {
                highest_packet_seq: high,
                decode_queue_depth: 0,
                flags: FeedbackFlags::NONE,
                echo_capture_ts_us: ts as u32,
                sack_bitmap: u64::MAX,
                owd_gradient_us: 50,
                ltr_frame_id: 0,
                ltr_slot_id: 0xFF,
                recv_rate_kbps: 20_000,
            };
            sender.handle_feedback_ack(clean_ack, ts);
        }
        assert_eq!(
            sender.cc().recommend_fec(16).parity_m,
            0,
            "parity_m must decay cleanly back to 0 after >= clean_hold_packets clean SACKs"
        );
    }

    #[test]
    fn out_of_order_feedback_ack_never_rewinds_last_sack_high() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        let ack_new = FeedbackAck {
            highest_packet_seq: 200,
            sack_bitmap: u64::MAX,
            ..FeedbackAck::default()
        };
        sender.handle_feedback_ack(ack_new, 10_000);
        assert_eq!(sender.last_sack_high, Some(200));

        // Slightly delayed ACK (190 < 200) must not rewind `last_sack_high`.
        let ack_delayed = FeedbackAck {
            highest_packet_seq: 190,
            sack_bitmap: u64::MAX,
            ..FeedbackAck::default()
        };
        sender.handle_feedback_ack(ack_delayed, 11_000);
        assert_eq!(sender.last_sack_high, Some(200));

        // Ancient ACK (50, > 64 packets behind) must be ignored cleanly without rewinding.
        let ack_ancient = FeedbackAck {
            highest_packet_seq: 50,
            sack_bitmap: 0,
            ..FeedbackAck::default()
        };
        sender.handle_feedback_ack(ack_ancient, 12_000);
        assert_eq!(sender.last_sack_high, Some(200));
        assert_eq!(sender.cc().recommend_fec(16).parity_m, 0);
    }

    #[test]
    fn failed_send_cursor_shape_does_not_poison_lru_cache_or_accept_malformed_pixels() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        // 1. Seed a valid shape into the cache first.
        let valid_seed = CursorShape::new(8, 8, 0, 0, vec![0xAAu8; 8 * 8 * 4]).unwrap();
        let rep_seed = sender.send_cursor_shape(&valid_seed, 1_000).unwrap();
        assert!(rep_seed.sent && !rep_seed.cache_hit);
        assert!(sender.cursor_cache().contains(valid_seed.shape_id));

        // 2. Malformed CursorShape (pixel length != width * height * 4) must error AND NOT
        //    poison the LRU cache with `bad_id`.
        let bad_id = 0xBAD0_CAFE_u64;
        let malformed = CursorShape {
            shape_id: bad_id,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels: vec![0xFFu8; 16], // 16 bytes instead of 1024!
        };
        assert!(sender.send_cursor_shape(&malformed, 2_000).is_err());
        assert!(
            !sender.cursor_cache().contains(bad_id),
            "rejected malformed shape must NOT be inserted into cursor_cache"
        );

        // 3. Transport failure during send_cursor_shape must NOT poison the LRU cache!
        let (tx_b, _rx_b) = InMemoryQuicDatagramPair::connected(1, 1500);
        let tx_fail = Arc::new(QuicDatagramFallback::new(
            tx_b,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut fail_sender =
            UspSender::with_transport(cfg, Arc::clone(&tx_fail) as _, None, None).unwrap();
        let shape_retry = CursorShape::new(8, 8, 1, 1, vec![0x55u8; 8 * 8 * 4]).unwrap();
        // Shut down underlying transport so `send_usp_packet` fails cleanly before delivery.
        tx_fail.shutdown();
        assert!(fail_sender.send_cursor_shape(&shape_retry, 3_000).is_err());
        assert!(
            !fail_sender.cursor_cache().contains(shape_retry.shape_id),
            "transport-failed send_cursor_shape must NOT poison cursor_cache"
        );
        assert_eq!(fail_sender.cursor_cache().misses(), 0);
        assert_eq!(fail_sender.stats().cursor_shapes_sent, 0);

        // Now retrying with a healthy transport uploads the shape cleanly on first attempt!
        let rep_ok = sender.send_cursor_shape(&shape_retry, 4_000).unwrap();
        assert!(rep_ok.sent && !rep_ok.cache_hit);
        assert!(sender.cursor_cache().contains(shape_retry.shape_id));
        let rep_hit = sender.send_cursor_shape(&shape_retry, 5_000).unwrap();
        assert!(!rep_hit.sent && rep_hit.cache_hit && rep_hit.wire_bytes == 0);
    }

    #[test]
    fn failed_send_audio_frame_does_not_create_phantom_audio_seq_gap() {
        // Small 600B datagram ceiling: 5ms stereo Pcm16 (972 B) fails with FrameTooLarge,
        // while 2.5ms stereo ImaAdpcm (139 B) succeeds!
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 600);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        sender.set_audio_codec(AudioCodecTag::ImaAdpcm);
        let pcm_small = vec![1000i16; 120 * 2];
        let r0 = sender
            .send_audio_frame(&pcm_small, 2, AUDIO_SAMPLE_RATE_HZ, 10_000)
            .unwrap();
        assert_eq!(r0.seq, 0);

        // Attempt an oversized Pcm16 frame -> fails with FrameTooLarge.
        sender.set_audio_codec(AudioCodecTag::Pcm16);
        let pcm_large = vec![1000i16; 240 * 2];
        let err = sender.send_audio_frame(&pcm_large, 2, AUDIO_SAMPLE_RATE_HZ, 15_000);
        assert!(matches!(err, Err(StreamError::FrameTooLarge { .. })));

        // Next valid audio frame MUST carry contiguous `seq == 1` (zero phantom gap!).
        sender.set_audio_codec(AudioCodecTag::ImaAdpcm);
        let r1 = sender
            .send_audio_frame(&pcm_small, 2, AUDIO_SAMPLE_RATE_HZ, 20_000)
            .unwrap();
        assert_eq!(
            r1.seq, 1,
            "failed send_audio_frame must not advance audio_seq"
        );
    }

    #[derive(Debug)]
    struct MockGpuSurface {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
        read_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl unbezel_stream_hw::FrameSurface for MockGpuSurface {
        fn width(&self) -> u32 {
            self.width
        }
        fn height(&self) -> u32 {
            self.height
        }
        fn pixel_format(&self) -> HwPixelFormat {
            HwPixelFormat::Bgra8
        }
        fn native_handle(&self) -> unbezel_stream_hw::NativeSurfaceHandle {
            unbezel_stream_hw::NativeSurfaceHandle::MacOs {
                iosurface_id: 42,
                has_cv_pixel_buffer: true,
            }
        }
        fn read_bgra_into(&self, dst: &mut [u8]) -> unbezel_stream_hw::HwResult<()> {
            self.read_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            dst[..self.bgra.len()].copy_from_slice(&self.bgra);
            Ok(())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn gpu_oversized_delta_fallback_engages_gpu_fast_path_on_next_frame() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use unbezel_stream_hw::{EncodeConfig, SyntheticVideoEncoder, VideoCodec};

        let width = 320u32;
        let height = 180u32;
        // Small `max_fec_data_k` so a full-screen high-entropy delta exceeds one FEC block and
        // triggers AutoHybrid oversized-delta fallback without overflowing the in-memory queue.
        let (client_backend, server_backend) = InMemoryQuicDatagramPair::connected(2048, 1452);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let peer_rx = Arc::new(QuicDatagramFallback::new(
            server_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = SenderConfig::new(width, height, 60, StreamMode::HybridAdaptive);
        cfg.max_fec_data_k = 4;
        let enc = SyntheticVideoEncoder::new(EncodeConfig::low_latency(
            width,
            height,
            60,
            VideoCodec::Hevc,
        ))
        .unwrap();
        let mut sender =
            UspSender::with_transport(cfg, transport, None, Some(Box::new(enc))).unwrap();

        let read_calls = Arc::new(AtomicUsize::new(0));
        let make_frame = |fid: u64, seed: u32| -> CapturedFrame {
            let mut bgra = vec![0u8; (width * height) as usize * 4];
            if seed > 0 {
                let mut x = seed;
                for b in &mut bgra {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *b = (x >> 24) as u8;
                }
            }
            CapturedFrame {
                frame_id: fid,
                capture_ts_us: fid * 16_666,
                width,
                height,
                pixel_format: HwPixelFormat::Bgra8,
                dirty_rects: Vec::new(),
                move_rects: Vec::new(),
                surface: Arc::new(MockGpuSurface {
                    width,
                    height,
                    bgra,
                    read_calls: Arc::clone(&read_calls),
                }),
                is_idle: false,
            }
        };

        // Frame 0: solid black (< 720p) takes lossless hybrid keyframe path cleanly (1 CPU readback).
        sender.send_captured_frame(&make_frame(0, 0)).unwrap();
        assert_eq!(read_calls.load(Ordering::Relaxed), 1);
        assert_eq!(sender.stats().hybrid_frames_sent, 1);

        // Frame 1: high-entropy full-screen noise with empty dirty_rects triggers oversized-delta
        // fallback (1 hybrid readback + 1 SyntheticVideoEncoder readback) -> sends video frame AND
        // sets `hybrid_prev_stale = true`!
        let before_f1 = read_calls.load(Ordering::Relaxed);
        sender.send_captured_frame(&make_frame(1, 1)).unwrap();
        assert_eq!(read_calls.load(Ordering::Relaxed) - before_f1, 2);
        assert_eq!(sender.stats().video_frames_sent, 1);
        assert!(sender.hybrid_prev_stale);
        let mut drain_buf = Vec::new();
        while peer_rx.try_recv_batch(&mut drain_buf, 64).unwrap() > 0 {
            drain_buf.clear();
        }

        // Frame 2: subsequent moving frame MUST take `try_send_captured_gpu_fast_path` directly
        // without an extra hybrid CPU readback (only 1 readback from SyntheticVideoEncoder).
        let before_f2 = read_calls.load(Ordering::Relaxed);
        sender.send_captured_frame(&make_frame(2, 2)).unwrap();
        assert_eq!(sender.stats().video_frames_sent, 2);
        assert_eq!(sender.stats().hybrid_frames_sent, 1);
        assert_eq!(read_calls.load(Ordering::Relaxed) - before_f2, 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wan_relay_sender_defers_non_keyframe_under_tx_backpressure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use unbezel_stream_hw::{EncodeConfig, SyntheticVideoEncoder, VideoCodec};
        use unbezel_stream_transport::{
            PacketBuf, PacketPool, ReceivedPacket, TelemetrySnapshot, TransportError, TransportKind,
        };

        #[derive(Debug)]
        struct MockBackpressureTransport {
            pool: PacketPool,
            queued: AtomicUsize,
            capacity: usize,
            sent: AtomicUsize,
        }

        impl MediaDatagramTransport for MockBackpressureTransport {
            fn kind(&self) -> TransportKind {
                TransportKind::EncryptedRelay
            }
            fn pool(&self) -> &PacketPool {
                &self.pool
            }
            fn max_datagram_payload(&self) -> usize {
                1128
            }
            fn active_mtu(&self) -> usize {
                1160
            }
            fn send_packet(&self, _packet: PacketBuf) -> Result<(), TransportError> {
                self.sent.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            fn tx_queue_len(&self) -> usize {
                self.queued.load(Ordering::Relaxed)
            }
            fn tx_queue_capacity(&self) -> usize {
                self.capacity
            }
            fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
                Ok(None)
            }
            fn recv_packet_timeout(
                &self,
                _timeout: std::time::Duration,
            ) -> Result<Option<ReceivedPacket>, TransportError> {
                Ok(None)
            }
            fn try_recv_batch(
                &self,
                _out: &mut Vec<ReceivedPacket>,
                _max: usize,
            ) -> Result<usize, TransportError> {
                Ok(0)
            }
            fn telemetry(&self) -> TelemetrySnapshot {
                TelemetrySnapshot::default()
            }
            fn shutdown(&self) {}
        }

        let transport = Arc::new(MockBackpressureTransport {
            pool: PacketPool::new(64, 1500),
            queued: AtomicUsize::new(0),
            capacity: 2048,
            sent: AtomicUsize::new(0),
        });
        let mut cfg = SenderConfig::new(128, 128, 30, StreamMode::UltraLowLatencyVideo);
        cfg.cc.profile = LinkProfile::WanRelay;
        let enc =
            SyntheticVideoEncoder::new(EncodeConfig::low_latency(128, 128, 30, VideoCodec::Hevc))
                .unwrap();
        let mut sender = UspSender::with_transport(
            cfg,
            Arc::clone(&transport) as Arc<dyn MediaDatagramTransport>,
            None,
            Some(Box::new(enc)),
        )
        .unwrap();

        let make_frame = |fid: u64| CapturedFrame {
            frame_id: fid,
            capture_ts_us: fid * 33_333,
            width: 128,
            height: 128,
            pixel_format: HwPixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: Arc::new(
                CpuFrameSurface::from_bgra(128, 128, vec![0x42u8; 128 * 128 * 4]).unwrap(),
            ),
            is_idle: false,
        };

        // Initial IDR must always transmit even if queue is empty.
        let r0 = sender.send_captured_frame(&make_frame(0)).unwrap();
        assert!(!r0.is_idle);
        assert_eq!(sender.stats().video_frames_sent, 1);

        // Under deep WAN TX backlog (>= 192 queued packets), intermediate P-frames are deferred
        // cleanly BEFORE encoding so no half-frame truncation or DPB desync occurs.
        transport.queued.store(250, Ordering::Relaxed);
        let sent_before = transport.sent.load(Ordering::Relaxed);
        let r1 = sender.send_captured_frame(&make_frame(1)).unwrap();
        assert!(r1.is_idle);
        assert_eq!(sender.stats().video_frames_sent, 1);
        assert_eq!(transport.sent.load(Ordering::Relaxed), sent_before);

        // Once queue drains, normal video transmission resumes cleanly.
        transport.queued.store(16, Ordering::Relaxed);
        let r2 = sender.send_captured_frame(&make_frame(2)).unwrap();
        assert!(!r2.is_idle);
        assert_eq!(sender.stats().video_frames_sent, 2);

        // CPU bypass also delegates to the video path. Its idle response must
        // not synchronize the hybrid reference to pixels never put on the wire.
        let mut cfg = SenderConfig::new(128, 128, 30, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.hybrid.cpu_overload.strike_limit = 1;
        let enc =
            SyntheticVideoEncoder::new(EncodeConfig::low_latency(128, 128, 30, VideoCodec::Hevc))
                .unwrap();
        let mut hybrid =
            UspSender::with_transport(cfg, transport.clone(), None, Some(Box::new(enc))).unwrap();
        let before = [1, 2, 3, 255].repeat(128 * 128);
        let after = [4, 5, 6, 255].repeat(128 * 128);
        let v0 = HybridFrameView::new(&before, 128, 128, HybridPixelFormat::Bgra8).unwrap();
        let v1 = HybridFrameView::new(&after, 128, 128, HybridPixelFormat::Bgra8).unwrap();
        hybrid.send_desktop_frame(v0, &[], 1000).unwrap();
        hybrid.video_frames_sent = 1;
        hybrid
            .hybrid
            .as_mut()
            .unwrap()
            .record_encode_pass(100_000, 1, monotonic_now_us() / 1000);
        transport.queued.store(250, Ordering::Relaxed);
        assert!(hybrid.send_desktop_frame(v1, &[], 2000).unwrap().is_idle);
        assert!(
            hybrid
                .hybrid
                .as_ref()
                .unwrap()
                .is_frame_identical_to_prev(v0)
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wan_relay_hybrid_backpressure_defer_preserves_prev_frame_and_scroll_parity() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use unbezel_stream_transport::{
            PacketBuf, PacketPool, ReceivedPacket, TelemetrySnapshot, TransportError, TransportKind,
        };

        #[derive(Debug)]
        struct BackpressureWrapperTransport {
            inner: Arc<dyn MediaDatagramTransport>,
            queued: AtomicUsize,
            capacity: usize,
        }

        impl MediaDatagramTransport for BackpressureWrapperTransport {
            fn kind(&self) -> TransportKind {
                TransportKind::EncryptedRelay
            }
            fn pool(&self) -> &PacketPool {
                self.inner.pool()
            }
            fn max_datagram_payload(&self) -> usize {
                self.inner.max_datagram_payload()
            }
            fn active_mtu(&self) -> usize {
                self.inner.active_mtu()
            }
            fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
                self.inner.send_packet(packet)
            }
            fn tx_queue_len(&self) -> usize {
                self.queued.load(Ordering::Relaxed)
            }
            fn tx_queue_capacity(&self) -> usize {
                self.capacity
            }
            fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
                self.inner.try_recv_packet()
            }
            fn recv_packet_timeout(
                &self,
                timeout: std::time::Duration,
            ) -> Result<Option<ReceivedPacket>, TransportError> {
                self.inner.recv_packet_timeout(timeout)
            }
            fn try_recv_batch(
                &self,
                out: &mut Vec<ReceivedPacket>,
                max: usize,
            ) -> Result<usize, TransportError> {
                self.inner.try_recv_batch(out, max)
            }
            fn telemetry(&self) -> TelemetrySnapshot {
                self.inner.telemetry()
            }
            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }

        let (tx_backend, rx_backend) = InMemoryQuicDatagramPair::connected(256, 1500);
        let tx_inner = Arc::new(QuicDatagramFallback::new(
            tx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let tx_transport = Arc::new(BackpressureWrapperTransport {
            inner: tx_inner,
            queued: AtomicUsize::new(0),
            capacity: 2048,
        });
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));

        let (w, h) = (256u32, 256u32);
        let mut s_cfg = SenderConfig::new(w, h, 30, StreamMode::SharpDesktop);
        s_cfg.cc.profile = LinkProfile::WanRelay;
        let mut r_cfg = crate::ReceiverConfig::new(w, h, 30, StreamMode::SharpDesktop);
        r_cfg.cc.profile = LinkProfile::WanRelay;

        let mut sender = UspSender::with_transport(
            s_cfg,
            Arc::clone(&tx_transport) as Arc<dyn MediaDatagramTransport>,
            None,
            None,
        )
        .unwrap();
        let mut receiver = crate::UspReceiver::with_transport(
            r_cfg,
            rx_transport as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        let render_scrolled = |scroll_y: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                let row_id = y + scroll_y;
                for x in 0..w {
                    let off = ((y * w + x) * 4) as usize;
                    // Distinct per-row high-contrast pattern so ScrollDetector emits a real BlitOp.
                    let stripe = if ((x / 8) ^ (row_id / 4)) & 1 == 0 {
                        0xD0u8
                    } else {
                        0x20u8
                    };
                    buf[off] = (row_id.wrapping_mul(7) & 0xFF) as u8;
                    buf[off + 1] = stripe;
                    buf[off + 2] = (row_id.wrapping_mul(13) & 0xFF) as u8;
                    buf[off + 3] = 0xFF;
                }
            }
            buf
        };

        // Frame 0: initial full desktop frame.
        let f0 = render_scrolled(0);
        let v0 = HybridFrameView::new(&f0, w, h, HybridPixelFormat::Bgra8).unwrap();
        let rep0 = sender.send_desktop_frame(v0, &[], 1_000).unwrap();
        assert!(!rep0.is_idle);
        let rx0 = receiver
            .poll_frame(std::time::Duration::from_millis(500))
            .unwrap();
        assert!(rx0.is_some());
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f0.as_slice());

        // Frame 1: scroll by 32 px while WAN TX queue is deeply backlogged (>= 192 packets).
        // Must defer BEFORE mutating `HybridEncoder::prev_frame`!
        tx_transport.queued.store(250, Ordering::Relaxed);
        let f1 = render_scrolled(32);
        let v1 = HybridFrameView::new(&f1, w, h, HybridPixelFormat::Bgra8).unwrap();
        let rep1 = sender.send_desktop_frame(v1, &[], 34_000).unwrap();
        assert!(
            rep1.is_idle,
            "hybrid frame must defer cleanly under deep WAN TX queue"
        );

        // Frame 2: queue drains; scroll another 32 px (64 px cumulative from Frame 0).
        // Because Frame 1 did NOT corrupt `prev_frame`, Frame 2 diffs directly against Frame 0
        // and reconstructs bit-identically with >= 1 FEC parity packet protecting the BlitOp!
        tx_transport.queued.store(0, Ordering::Relaxed);
        let f2 = render_scrolled(64);
        let v2 = HybridFrameView::new(&f2, w, h, HybridPixelFormat::Bgra8).unwrap();
        let rep2 = sender.send_desktop_frame(v2, &[], 67_000).unwrap();
        assert!(!rep2.is_idle);
        assert!(
            rep2.blit_count >= 1,
            "cumulative scroll after deferred frame should emit a BlitOp"
        );
        assert!(
            rep2.parity_packets_sent >= 1,
            "WanRelay BlitOp scroll must carry >= 1 FEC parity symbol"
        );

        let rx2 = receiver
            .poll_frame(std::time::Duration::from_millis(500))
            .unwrap();
        assert!(rx2.is_some());
        assert_eq!(
            receiver.compositor().unwrap().framebuffer(),
            f2.as_slice(),
            "receiver compositor must match Frame 2 bit-identically after a WAN-deferred scroll"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn mid_stream_resolution_change_grow_shrink_dpi_and_wan_backoff_preserve_bit_exact_parity() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use unbezel_stream_transport::{
            PacketBuf, PacketPool, ReceivedPacket, TelemetrySnapshot, TransportError, TransportKind,
        };

        #[derive(Debug)]
        struct BackpressureTransport {
            inner: Arc<dyn MediaDatagramTransport>,
            queued: AtomicUsize,
            capacity: usize,
        }

        impl MediaDatagramTransport for BackpressureTransport {
            fn kind(&self) -> TransportKind {
                TransportKind::EncryptedRelay
            }
            fn pool(&self) -> &PacketPool {
                self.inner.pool()
            }
            fn max_datagram_payload(&self) -> usize {
                self.inner.max_datagram_payload()
            }
            fn active_mtu(&self) -> usize {
                self.inner.active_mtu()
            }
            fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
                self.inner.send_packet(packet)
            }
            fn tx_queue_len(&self) -> usize {
                self.queued.load(Ordering::Relaxed)
            }
            fn tx_queue_capacity(&self) -> usize {
                self.capacity
            }
            fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
                self.inner.try_recv_packet()
            }
            fn recv_packet_timeout(
                &self,
                timeout: std::time::Duration,
            ) -> Result<Option<ReceivedPacket>, TransportError> {
                self.inner.recv_packet_timeout(timeout)
            }
            fn try_recv_batch(
                &self,
                out: &mut Vec<ReceivedPacket>,
                max: usize,
            ) -> Result<usize, TransportError> {
                self.inner.try_recv_batch(out, max)
            }
            fn telemetry(&self) -> TelemetrySnapshot {
                self.inner.telemetry()
            }
            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }

        let (tx_backend, rx_backend) = InMemoryQuicDatagramPair::connected(512, 1500);
        let tx_inner = Arc::new(QuicDatagramFallback::new(
            tx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let tx_transport = Arc::new(BackpressureTransport {
            inner: tx_inner,
            queued: AtomicUsize::new(0),
            capacity: 2048,
        });
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));

        let mut s_cfg = SenderConfig::new(256, 256, 30, StreamMode::SharpDesktop);
        s_cfg.cc.profile = LinkProfile::WanRelay;
        let mut r_cfg = crate::ReceiverConfig::new(256, 256, 30, StreamMode::SharpDesktop);
        r_cfg.cc.profile = LinkProfile::WanRelay;

        let mut sender = UspSender::with_transport(
            s_cfg,
            Arc::clone(&tx_transport) as Arc<dyn MediaDatagramTransport>,
            None,
            None,
        )
        .unwrap();
        let mut receiver = crate::UspReceiver::with_transport(
            r_cfg,
            rx_transport as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        let render = |w: u32, h: u32, scroll_y: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                let row_id = y + scroll_y;
                for x in 0..w {
                    let off = ((y * w + x) * 4) as usize;
                    let stripe = if ((x / 8) ^ (row_id / 4)) & 1 == 0 {
                        0xCC
                    } else {
                        0x28
                    };
                    buf[off] = (row_id.wrapping_mul(9) & 0xFF) as u8;
                    buf[off + 1] = stripe;
                    buf[off + 2] = (x.wrapping_mul(5) & 0xFF) as u8;
                    buf[off + 3] = 0xFF;
                }
            }
            buf
        };

        // 1. Initial 256x256 keyframe.
        let f0 = render(256, 256, 0);
        let rep0 = sender
            .send_desktop_frame(
                HybridFrameView::new(&f0, 256, 256, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                1_000,
            )
            .unwrap();
        assert!(rep0.is_keyframe);
        assert!(
            receiver
                .poll_frame(std::time::Duration::from_millis(500))
                .unwrap()
                .is_some()
        );
        assert_eq!(receiver.resolution(), (256, 256));
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f0.as_slice());

        // 2. Grow mid-stream to 384x320 @ 2.0x DPI scale.
        assert!(sender.reconfigure_resolution(384, 320, Some(2.0)).unwrap());
        assert_eq!(sender.resolution(), (384, 320));
        assert!((sender.source_scale_factor() - 2.0).abs() < 0.01);

        let f1 = render(384, 320, 0);
        let rep1 = sender
            .send_desktop_frame(
                HybridFrameView::new(&f1, 384, 320, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                20_000,
            )
            .unwrap();
        assert!(
            rep1.is_keyframe,
            "first frame after resize must be a keyframe"
        );
        assert_eq!(
            rep1.blit_count, 0,
            "first frame after resize must emit 0 BlitOps"
        );

        assert!(
            receiver
                .poll_frame(std::time::Duration::from_millis(500))
                .unwrap()
                .is_some()
        );
        assert_eq!(receiver.resolution(), (384, 320));
        assert!((receiver.source_scale_factor() - 2.0).abs() < 0.01);
        assert_eq!(receiver.resolution_changes_applied(), 1);
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f1.as_slice());

        // 3. Verify WAN congestion backoff AFTER resize still runs before mutating `prev_frame`.
        tx_transport.queued.store(250, Ordering::Relaxed);
        let f2_deferred = render(384, 320, 32);
        let rep2 = sender
            .send_desktop_frame(
                HybridFrameView::new(&f2_deferred, 384, 320, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                40_000,
            )
            .unwrap();
        assert!(rep2.is_idle);

        tx_transport.queued.store(0, Ordering::Relaxed);
        let f3 = render(384, 320, 64);
        let rep3 = sender
            .send_desktop_frame(
                HybridFrameView::new(&f3, 384, 320, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                60_000,
            )
            .unwrap();
        assert!(rep3.blit_count >= 1);
        assert!(
            receiver
                .poll_frame(std::time::Duration::from_millis(500))
                .unwrap()
                .is_some()
        );
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f3.as_slice());

        // 4. Implicit shrink mid-stream to 192x160 directly via `send_desktop_frame`.
        let f4 = render(192, 160, 0);
        let rep4 = sender
            .send_desktop_frame(
                HybridFrameView::new(&f4, 192, 160, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                80_000,
            )
            .unwrap();
        assert!(rep4.is_keyframe);
        assert_eq!(sender.resolution(), (192, 160));
        assert!(
            receiver
                .poll_frame(std::time::Duration::from_millis(500))
                .unwrap()
                .is_some()
        );
        assert_eq!(receiver.resolution(), (192, 160));
        assert_eq!(receiver.resolution_changes_applied(), 2);
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f4.as_slice());

        // 5. Scroll at the shrunk 192x160 resolution -> bit-exact match.
        let f5 = render(192, 160, 24);
        let rep5 = sender
            .send_desktop_frame(
                HybridFrameView::new(&f5, 192, 160, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                100_000,
            )
            .unwrap();
        assert!(!rep5.is_idle);
        assert!(
            receiver
                .poll_frame(std::time::Duration::from_millis(500))
                .unwrap()
                .is_some()
        );
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f5.as_slice());
    }

    #[test]
    fn mid_stream_resolution_change_in_hybrid_adaptive_reconfigures_video_encoder() {
        use unbezel_stream_hw::{
            DecodeConfig, EncodeConfig, SyntheticVideoDecoder, SyntheticVideoEncoder, VideoCodec,
        };

        let (tx_backend, rx_backend) = InMemoryQuicDatagramPair::connected(512, 1500);
        let tx_transport = Arc::new(QuicDatagramFallback::new(
            tx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));

        let s_cfg = SenderConfig::new(128, 128, 60, StreamMode::HybridAdaptive);
        let r_cfg = crate::ReceiverConfig::new(128, 128, 60, StreamMode::HybridAdaptive);
        let enc =
            SyntheticVideoEncoder::new(EncodeConfig::low_latency(128, 128, 60, VideoCodec::Hevc))
                .unwrap();
        let dec = SyntheticVideoDecoder::new(DecodeConfig::low_latency(128, 128, VideoCodec::Hevc))
            .unwrap();

        let mut sender = UspSender::with_transport(
            s_cfg,
            tx_transport as Arc<dyn MediaDatagramTransport>,
            None,
            Some(Box::new(enc)),
        )
        .unwrap();
        let mut receiver = crate::UspReceiver::with_transport(
            r_cfg,
            rx_transport as Arc<dyn MediaDatagramTransport>,
            Some(Box::new(dec)),
        )
        .unwrap();

        let make_captured = |w: u32, h: u32, fill: [u8; 4], ts: u64| -> CapturedFrame {
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            for px in pixels.as_chunks_mut::<4>().0 {
                *px = fill;
            }
            let surface = Arc::new(CpuFrameSurface::from_bgra(w, h, pixels).unwrap());
            CapturedFrame {
                frame_id: ts,
                capture_ts_us: ts,
                width: w,
                height: h,
                pixel_format: HwPixelFormat::Bgra8,
                dirty_rects: Vec::new(),
                move_rects: Vec::new(),
                surface,
                is_idle: false,
            }
        };

        // Frame 0 at 128x128.
        let c0 = make_captured(128, 128, [0x10, 0x40, 0x80, 0xFF], 1_000);
        sender.send_captured_frame(&c0).unwrap();
        assert!(
            receiver
                .poll_frame(std::time::Duration::from_millis(500))
                .unwrap()
                .is_some()
        );
        assert_eq!(receiver.resolution(), (128, 128));

        // Frame 1 dynamically changes to 256x192 (even if capture flags `is_idle = true`, must still reconfigure & transmit!).
        let mut c1 = make_captured(256, 192, [0x20, 0xB0, 0x50, 0xFF], 20_000);
        c1.is_idle = true;
        let rep1 = sender.send_captured_frame(&c1).unwrap();
        assert!(!rep1.is_idle);
        assert_eq!(sender.resolution(), (256, 192));

        let rx1 = receiver
            .poll_frame(std::time::Duration::from_millis(500))
            .unwrap();
        assert!(rx1.is_some());
        assert_eq!(receiver.resolution(), (256, 192));
        assert_eq!(
            &receiver.compositor().unwrap().framebuffer()[0..4],
            &[0x20, 0xB0, 0x50, 0xFF]
        );
    }

    #[test]
    fn hybrid_adaptive_does_not_swallow_hw_encoder_resize_error() {
        use unbezel_stream_hw::{
            EncodeConfig, EncodedSlice, HardwareVideoEncoder, HwResult, VideoCodec,
        };

        #[derive(Debug)]
        struct NoResizeEncoder {
            cfg: EncodeConfig,
        }

        impl HardwareVideoEncoder for NoResizeEncoder {
            fn config(&self) -> &EncodeConfig {
                &self.cfg
            }
            fn is_hardware_accelerated(&self) -> bool {
                true
            }
            fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
                self.cfg.bitrate_bps = bitrate_bps;
                Ok(())
            }
            fn force_keyframe(&mut self) {}
            fn encode_frame(&mut self, _frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
                Ok(Vec::new())
            }
            fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
                Ok(Vec::new())
            }
        }

        let (tx_backend, _rx_backend) = InMemoryQuicDatagramPair::connected(128, 1500);
        let tx_transport = Arc::new(QuicDatagramFallback::new(
            tx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let enc = NoResizeEncoder {
            cfg: EncodeConfig::low_latency(128, 128, 60, VideoCodec::Hevc),
        };
        let mut sender = UspSender::with_transport(
            SenderConfig::new(128, 128, 60, StreamMode::HybridAdaptive),
            tx_transport as Arc<dyn MediaDatagramTransport>,
            None,
            Some(Box::new(enc)),
        )
        .unwrap();

        let err = sender.reconfigure_resolution(256, 192, Some(1.5));
        assert!(
            err.is_err(),
            "HybridAdaptive must propagate HW encoder resize failure rather than diverging dimensions"
        );
        assert_eq!(sender.resolution(), (128, 128));
    }

    #[test]
    fn send_preencoded_video_frame_reemits_pending_resolution_sync() {
        use unbezel_stream_hw::VideoCodec;
        use unbezel_stream_proto::{
            ControlSync, HEADER_LEN, PacketType, decode_control_sync, decode_header,
        };

        let (tx_backend, rx_backend) = InMemoryQuicDatagramPair::connected(128, 1500);
        let tx_transport = Arc::new(QuicDatagramFallback::new(
            tx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));

        let mut sender = UspSender::with_transport(
            SenderConfig::new(128, 128, 60, StreamMode::HybridAdaptive),
            tx_transport as Arc<dyn MediaDatagramTransport>,
            None,
            None,
        )
        .unwrap();

        assert!(sender.reconfigure_resolution(320, 240, Some(2.0)).unwrap());
        // Drain initial ResolutionChange emitted by reconfigure_resolution.
        let mut drained = Vec::new();
        let _ = rx_transport.try_recv_batch(&mut drained, 16).unwrap();
        drained.clear();

        // Simulate receiver REQUEST_KEYFRAME arming pending_resolution_sync.
        sender.request_keyframe();
        assert!(sender.pending_resolution_sync);

        let annex_b = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84];
        sender
            .send_preencoded_video_frame(VideoCodec::H264, &annex_b, true, 50_000)
            .unwrap();
        assert!(!sender.pending_resolution_sync);

        let _ = rx_transport.try_recv_batch(&mut drained, 16).unwrap();
        let saw_res_sync = drained.iter().any(|p| {
            let b = p.buf.as_slice();
            decode_header(b).is_ok_and(|h| h.packet_type == PacketType::ControlSync)
                && decode_control_sync(&b[HEADER_LEN..]).is_ok_and(|c| {
                    matches!(
                        c,
                        ControlSync::ResolutionChange {
                            width: 320,
                            height: 240,
                            scale_factor_x100: 200,
                            ..
                        }
                    )
                })
        });
        assert!(
            saw_res_sync,
            "send_preencoded_video_frame must re-emit pending ControlSync::ResolutionChange"
        );
    }

    #[test]
    fn non_ltr_encoder_uses_gradual_intra_refresh_instead_of_idr_spike_on_recovery() {
        let mut enc_cfg = unbezel_stream_hw::EncodeConfig::low_latency(
            64,
            64,
            60,
            unbezel_stream_hw::VideoCodec::Hevc,
        );
        enc_cfg.intra_refresh = true;
        let mut encoder = unbezel_stream_hw::SyntheticVideoEncoder::new(enc_cfg).unwrap();
        let mut last_rec = None;

        let (flags, is_ltr_rec, used_ir, mark, recover) = apply_ltr_directive_to_encoder(
            &mut encoder,
            EncodeDirective::RecoverFromLtr {
                reference_frame_id: 10,
                reference_slot: 0,
                mark_as_ltr_slot: Some(1),
            },
            false,
            &mut last_rec,
        );
        assert!(is_ltr_rec);
        assert!(
            used_ir,
            "non-LTR encoder with intra_refresh must use gradual intra-refresh"
        );
        assert!(flags.contains(PacketFlags::RETRANSMIT_HINT));
        assert!(mark.is_none());
        assert!(recover.is_none());
        assert_eq!(encoder.intra_refresh_requests(), 1);
    }

    #[test]
    fn hybrid_nack_handler_rate_limits_and_bounds_amplification() {
        use unbezel_stream_transport::QuicDatagramBackend;

        let (tx_backend, rx_backend) = InMemoryQuicDatagramPair::connected(512, 1452);
        let transport = Arc::new(QuicDatagramFallback::new(
            tx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = SenderConfig::new(256, 256, 60, StreamMode::SharpDesktop);
        cfg.max_fec_parity_m = 0;
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        // Generate a high-entropy desktop keyframe spanning > MAX_RETX_PER_NACK (32) source symbols.
        let mut pixels = vec![0u8; 256 * 256 * 4];
        let mut x = 0x1357_9BDFu32;
        for px in pixels.as_chunks_mut::<4>().0 {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            px.copy_from_slice(&x.to_le_bytes());
            px[3] = 255;
        }
        let view = HybridFrameView::new(&pixels, 256, 256, HybridPixelFormat::Bgra8).unwrap();
        let rep = sender.send_desktop_frame(view, &[], 1_000).unwrap();
        assert!(rep.packets_sent > MAX_RETX_PER_NACK);

        // Find the first frame_id emitted and drain initial wire packets.
        let mut first_fid = None;
        let mut max_initial_seq = 0u16;
        while let Some(pkt) = rx_backend.try_recv_datagram().unwrap() {
            let hdr = decode_header(&pkt).unwrap();
            if first_fid.is_none() {
                first_fid = Some(hdr.frame_id);
            }
            max_initial_seq = hdr.packet_seq;
        }
        let fid = first_fid.expect("at least one hybrid packet sent");

        // 1. Amplification cap: an all-ones mask (64 bits) must send at most MAX_RETX_PER_NACK (32) packets.
        let mut exhausted = false;
        sender.handle_hybrid_nack(
            fid,
            0,
            u64::MAX,
            10_000,
            Instant::now() + Duration::from_secs(1),
            &mut exhausted,
        );
        assert!(!exhausted);
        let mut burst = 0usize;
        while let Some(pkt) = rx_backend.try_recv_datagram().unwrap() {
            let hdr = decode_header(&pkt).unwrap();
            assert!(hdr.flags.contains(PacketFlags::RETRANSMIT_HINT));
            assert!(
                unbezel_stream_proto::seq_is_newer(hdr.packet_seq, max_initial_seq),
                "retransmit must carry a strictly fresh monotonic packet_seq"
            );
            max_initial_seq = hdr.packet_seq;
            burst += 1;
        }
        assert_eq!(burst, MAX_RETX_PER_NACK);

        // 2. Immediate duplicate NACK (< MIN_RETX_INTERVAL_US) for sym 0 must be suppressed.
        sender.handle_hybrid_nack(
            fid,
            0,
            1,
            10_500,
            Instant::now() + Duration::from_secs(1),
            &mut exhausted,
        );
        assert!(rx_backend.try_recv_datagram().unwrap().is_none());

        // 3. Retry after MIN_RETX_INTERVAL_US succeeds (attempt #2), then attempt #3 is capped!
        sender.handle_hybrid_nack(
            fid,
            0,
            1,
            10_000 + MIN_RETX_INTERVAL_US,
            Instant::now() + Duration::from_secs(1),
            &mut exhausted,
        );
        let retry_pkt = rx_backend
            .try_recv_datagram()
            .unwrap()
            .expect("2nd attempt after interval must transmit");
        let retry_hdr = decode_header(&retry_pkt).unwrap();
        assert_eq!(retry_hdr.sym_idx, 0);
        assert!(unbezel_stream_proto::seq_is_newer(
            retry_hdr.packet_seq,
            max_initial_seq
        ));

        // 3rd attempt exceeds MAX_RETX_PER_SYMBOL (2) -> suppressed even long after!
        sender.handle_hybrid_nack(
            fid,
            0,
            1,
            1_000_000,
            Instant::now() + Duration::from_secs(1),
            &mut exhausted,
        );
        assert!(rx_backend.try_recv_datagram().unwrap().is_none());
    }

    #[test]
    fn hybrid_nack_evicts_before_seq_wraparound_and_advances_seq_on_failure() {
        use unbezel_stream_transport::QuicDatagramBackend;

        let (tx_backend, rx_backend) = InMemoryQuicDatagramPair::connected(512, 1452);
        let transport = Arc::new(QuicDatagramFallback::new(
            tx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        cfg.max_fec_parity_m = 0;
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        let pixels = vec![0x42u8; 64 * 64 * 4];
        let view = HybridFrameView::new(&pixels, 64, 64, HybridPixelFormat::Bgra8).unwrap();
        let rep = sender.send_desktop_frame(view, &[], 1_000).unwrap();
        assert!(rep.packets_sent >= 1);

        let first_pkt = rx_backend.try_recv_datagram().unwrap().unwrap();
        let first_hdr = decode_header(&first_pkt).unwrap();
        let fid = first_hdr.frame_id;
        let orig_seq = first_hdr.packet_seq;
        while rx_backend.try_recv_datagram().unwrap().is_some() {}

        // Send 65,536 intervening non-hybrid cursor packets so the 16-bit `packet_seq` wraps all
        // the way back around past `orig_seq` under the same `key_epoch`.
        for i in 0..65_536u32 {
            sender
                .send_cursor_move((i & 0x3F) as i16, 10, true, 1, 2_000 + i)
                .unwrap();
            if (i & 0xFF) == 0xFF {
                while rx_backend.try_recv_datagram().unwrap().is_some() {}
            }
        }
        while rx_backend.try_recv_datagram().unwrap().is_some() {}

        // Verify 16-bit `next_packet_seq` wrapped past the original seq, while `tx_seq_counter`
        // recorded >= 65,536 packets!
        assert!(sender.tx_seq_counter >= 65_536);

        // NACK for the pre-wraparound cached hybrid symbol MUST be rejected & invalidated so
        // AEAD nonces can NEVER collide after 16-bit `packet_seq` wraparound (Codex #1).
        let mut exhausted = false;
        sender.handle_hybrid_nack(
            fid,
            0,
            1,
            100_000,
            Instant::now() + Duration::from_secs(1),
            &mut exhausted,
        );
        assert!(
            rx_backend.try_recv_datagram().unwrap().is_none(),
            "stale hybrid symbol past 32,768 tx packets must NEVER be retransmitted (orig_seq={orig_seq})"
        );
        assert_eq!(sender.nack_retransmits_sent(), 0);

        // Send a fresh desktop frame, then verify key_epoch mismatch also rejects retransmission.
        let pixels2 = vec![0x99u8; 64 * 64 * 4];
        let view2 = HybridFrameView::new(&pixels2, 64, 64, HybridPixelFormat::Bgra8).unwrap();
        sender.send_desktop_frame(view2, &[], 200_000).unwrap();
        let pkt2 = rx_backend.try_recv_datagram().unwrap().unwrap();
        let fid2 = decode_header(&pkt2).unwrap().frame_id;
        while rx_backend.try_recv_datagram().unwrap().is_some() {}

        sender.tx_key_epoch = 1;
        sender.handle_hybrid_nack(
            fid2,
            0,
            1,
            250_000,
            Instant::now() + Duration::from_secs(1),
            &mut exhausted,
        );
        assert!(
            rx_backend.try_recv_datagram().unwrap().is_none(),
            "cached symbol from prior key_epoch must NEVER be retransmitted under a new epoch"
        );

        // Send another fresh desktop frame under epoch 1, then saturate the TX queue so the
        // retransmit attempt fails: `next_packet_seq` and `tx_seq_counter` MUST STILL advance so
        // the failed sequence number is never reused!
        let pixels3 = vec![0x11u8; 64 * 64 * 4];
        let view3 = HybridFrameView::new(&pixels3, 64, 64, HybridPixelFormat::Bgra8).unwrap();
        sender.send_desktop_frame(view3, &[], 300_000).unwrap();
        let pkt3 = rx_backend.try_recv_datagram().unwrap().unwrap();
        let fid3 = decode_header(&pkt3).unwrap().frame_id;
        while rx_backend.try_recv_datagram().unwrap().is_some() {}

        // Shut down underlying transport so `send_usp_packet_until` fails immediately.
        sender.transport.shutdown();
        let seq_before_fail = sender.next_packet_seq;
        let tx_counter_before_fail = sender.tx_seq_counter;
        let mut fail_exhausted = false;
        sender.handle_hybrid_nack(fid3, 0, 1, 350_000, Instant::now(), &mut fail_exhausted);
        assert!(fail_exhausted);
        assert_eq!(
            sender.next_packet_seq,
            seq_before_fail.wrapping_add(1),
            "failed retransmit send must still consume packet_seq so it can never be reused"
        );
        assert_eq!(sender.tx_seq_counter, tx_counter_before_fail + 1);
    }

    #[derive(Debug)]
    struct MockLtrCapEncoder {
        cfg: unbezel_stream_hw::EncodeConfig,
        native_supported: bool,
        max_slots: usize,
        force_next_idr: bool,
        drop_native_on_next_mark: bool,
        drop_native_on_next_recover: bool,
        skip_mark_once: bool,
        seen_marks: Vec<u8>,
        seen_recovers: Vec<u8>,
        frame_counter: u64,
    }

    impl MockLtrCapEncoder {
        fn new(max_slots: usize) -> Self {
            Self {
                cfg: unbezel_stream_hw::EncodeConfig::low_latency(
                    64,
                    64,
                    60,
                    unbezel_stream_hw::VideoCodec::H264,
                ),
                native_supported: max_slots > 0,
                max_slots,
                force_next_idr: true,
                drop_native_on_next_mark: false,
                drop_native_on_next_recover: false,
                skip_mark_once: false,
                seen_marks: Vec::new(),
                seen_recovers: Vec::new(),
                frame_counter: 0,
            }
        }
    }

    impl unbezel_stream_hw::HardwareVideoEncoder for MockLtrCapEncoder {
        fn config(&self) -> &unbezel_stream_hw::EncodeConfig {
            &self.cfg
        }
        fn is_hardware_accelerated(&self) -> bool {
            true
        }
        fn set_bitrate(&mut self, bitrate_bps: u32) -> unbezel_stream_hw::HwResult<()> {
            self.cfg.bitrate_bps = bitrate_bps;
            Ok(())
        }
        fn force_keyframe(&mut self) {
            self.force_next_idr = true;
        }
        fn supports_native_ltr(&self) -> bool {
            self.native_supported
        }
        fn max_ltr_slots(&self) -> usize {
            if self.native_supported {
                self.max_slots
            } else {
                0
            }
        }
        fn encode_frame(
            &mut self,
            frame: &CapturedFrame,
        ) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
            self.encode_frame_with_ltr(frame, None, None)
        }
        fn encode_frame_with_ltr(
            &mut self,
            frame: &CapturedFrame,
            mark_ltr_slot: Option<u8>,
            recover_ltr_slot: Option<u8>,
        ) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
            self.frame_counter += 1;
            if let Some(m) = mark_ltr_slot {
                assert!(
                    usize::from(m) < self.max_slots,
                    "sender passed out-of-range mark_ltr_slot {m} for max_slots={}",
                    self.max_slots
                );
                self.seen_marks.push(m);
            }
            if let Some(r) = recover_ltr_slot {
                assert!(
                    usize::from(r) < self.max_slots,
                    "sender passed out-of-range recover_ltr_slot {r} for max_slots={}",
                    self.max_slots
                );
                self.seen_recovers.push(r);
            }
            let is_idr = self.force_next_idr;
            self.force_next_idr = false;

            if recover_ltr_slot.is_some() && self.drop_native_on_next_recover {
                self.drop_native_on_next_recover = false;
                self.native_supported = false;
                self.max_slots = 0;
                // Simulate broken MFT output failing upper-16-bit use_ltr validation on a non-IDR.
                return Ok(vec![unbezel_stream_hw::EncodedSlice {
                    frame_id: frame.frame_id,
                    slice_id: 0,
                    slice_count: 1,
                    codec: self.cfg.codec,
                    format: unbezel_stream_hw::BitstreamFormat::AnnexB,
                    is_keyframe: false,
                    is_ltr: false,
                    capture_ts_us: frame.capture_ts_us,
                    encode_done_ts_us: frame.capture_ts_us,
                    encode_latency_us: 10,
                    payload: vec![0, 0, 0, 1, 0x41, 0xAA],
                    parameter_sets: None,
                }]);
            }

            if mark_ltr_slot.is_some() && self.drop_native_on_next_mark {
                self.drop_native_on_next_mark = false;
                self.native_supported = false;
                self.max_slots = 0;
                return Ok(vec![unbezel_stream_hw::EncodedSlice {
                    frame_id: frame.frame_id,
                    slice_id: 0,
                    slice_count: 1,
                    codec: self.cfg.codec,
                    format: unbezel_stream_hw::BitstreamFormat::AnnexB,
                    is_keyframe: is_idr,
                    is_ltr: false,
                    capture_ts_us: frame.capture_ts_us,
                    encode_done_ts_us: frame.capture_ts_us,
                    encode_latency_us: 10,
                    payload: vec![0, 0, 0, 1, if is_idr { 0x65 } else { 0x41 }, 0xBB],
                    parameter_sets: None,
                }]);
            }

            let is_ltr = if mark_ltr_slot.is_some() && self.skip_mark_once {
                self.skip_mark_once = false;
                false
            } else {
                mark_ltr_slot.is_some()
            };

            Ok(vec![unbezel_stream_hw::EncodedSlice {
                frame_id: frame.frame_id,
                slice_id: 0,
                slice_count: 1,
                codec: self.cfg.codec,
                format: unbezel_stream_hw::BitstreamFormat::AnnexB,
                is_keyframe: is_idr,
                is_ltr,
                capture_ts_us: frame.capture_ts_us,
                encode_done_ts_us: frame.capture_ts_us,
                encode_latency_us: 10,
                payload: vec![0, 0, 0, 1, if is_idr { 0x65 } else { 0x41 }, 0xCC],
                parameter_sets: None,
            }])
        }
        fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
            Ok(Vec::new())
        }
    }

    fn dummy_video_captured_frame(id: u64) -> CapturedFrame {
        let surface =
            Arc::new(CpuFrameSurface::from_bgra(64, 64, vec![0x33u8; 64 * 64 * 4]).unwrap());
        CapturedFrame {
            frame_id: id,
            capture_ts_us: id * 16_666,
            width: 64,
            height: 64,
            pixel_format: HwPixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        }
    }

    #[test]
    fn native_ltr_caps_slots_for_1slot_and_2slot_hardware_across_lost_promotions() {
        for physical_slots in [1usize, 2usize] {
            let (tx_backend, _rx_backend) = InMemoryQuicDatagramPair::connected(256, 1452);
            let transport = Arc::new(QuicDatagramFallback::new(
                tx_backend,
                QuicDatagramConfig::default(),
                None,
            ));
            let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
            cfg.ltr.slot_count = 4; // Larger logical default than hardware physical slots!
            cfg.ltr.refresh_interval_frames = 2;
            cfg.max_fec_parity_m = 0;

            let mut sender = UspSender::with_transport(
                cfg,
                transport,
                None,
                Some(Box::new(MockLtrCapEncoder::new(physical_slots))),
            )
            .unwrap();
            assert!(sender.ltr_native_recovery);
            assert_eq!(
                sender.ltr.slots().len(),
                physical_slots,
                "sender must constrain LtrController pool to encoder max_ltr_slots={physical_slots}"
            );

            // Frame 0: initial IDR marks slot 0; decoder confirms slot 0.
            let r0 = sender
                .send_captured_frame(&dummy_video_captured_frame(0))
                .unwrap();
            assert!(r0.is_keyframe);
            let fid0 = r0.frame_id.unwrap();
            sender.ltr.on_decoder_ack(fid0, Some(fid0), 10_000);
            assert_eq!(sender.ltr.confirmed_count(), 1);

            // Frame 1: for 1-slot HW, does NOT overwrite slot 0; for 2-slot HW, promotes into slot 1.
            let r1 = sender
                .send_captured_frame(&dummy_video_captured_frame(1))
                .unwrap();
            assert!(!r1.is_keyframe);
            let fid1 = r1.frame_id.unwrap();

            // Simulate losing frame 1 (the promotion frame on 2-slot HW)!
            sender.ltr.on_unrecoverable_loss(fid1);

            // Frame 2: MUST recover cleanly via non-IDR LTR referencing confirmed slot 0 (no aliasing!).
            let r2 = sender
                .send_captured_frame(&dummy_video_captured_frame(2))
                .unwrap();
            assert!(r2.is_ltr_recovery);
            assert!(!r2.is_keyframe);
            assert_eq!(sender.last_ltr_recovery(), Some((fid0, 0)));
            assert_eq!(
                sender.ltr.slots()[0].state,
                unbezel_stream_core::LtrSlotState::Confirmed
            );
            if physical_slots == 2 {
                assert_eq!(
                    sender.ltr.slots()[1].state,
                    unbezel_stream_core::LtrSlotState::PendingAck
                );
            }
        }
    }

    #[test]
    fn native_ltr_dropout_and_unhonored_mark_invalidate_anchors_and_force_verified_idr() {
        use unbezel_stream_transport::QuicDatagramBackend;

        // Subtest A: transient unhonored mark + mid-encode native LTR dropout on `mark_ltr`.
        {
            let (tx_backend, rx_backend) = InMemoryQuicDatagramPair::connected(256, 1452);
            let transport = Arc::new(QuicDatagramFallback::new(
                tx_backend,
                QuicDatagramConfig::default(),
                None,
            ));
            let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
            cfg.ltr.slot_count = 4;
            cfg.ltr.refresh_interval_frames = 1;
            cfg.max_fec_parity_m = 0;

            let mut enc = MockLtrCapEncoder::new(2);
            enc.skip_mark_once = false;
            let mut sender =
                UspSender::with_transport(cfg, transport, None, Some(Box::new(enc))).unwrap();

            // Confirm initial IDR slot 0.
            let r0 = sender
                .send_captured_frame(&dummy_video_captured_frame(0))
                .unwrap();
            assert!(r0.is_keyframe);
            let fid0 = r0.frame_id.unwrap();
            while rx_backend.try_recv_datagram().unwrap().is_some() {}
            sender.ltr.on_decoder_ack(fid0, Some(fid0), 10_000);

            // Force encoder to drop native LTR on the next mark_ltr (slot 1).
            sender.video_encoder = Some(Box::new({
                let mut e = MockLtrCapEncoder::new(2);
                e.force_next_idr = false;
                e.drop_native_on_next_mark = true;
                e
            }));
            let r1 = sender
                .send_captured_frame(&dummy_video_captured_frame(1))
                .unwrap();
            assert!(!r1.is_keyframe);
            let pkt1 = rx_backend.try_recv_datagram().unwrap().unwrap();
            let hdr1 = decode_header(&pkt1).unwrap();
            assert!(
                !hdr1.flags.contains(PacketFlags::LTR_CANDIDATE),
                "unconfirmed mark on dropped native LTR must NOT advertise LTR_CANDIDATE"
            );
            assert!(!sender.ltr_native_recovery);
            assert_eq!(sender.ltr.confirmed_count(), 0);
            assert!(sender.has_pending_keyframe());

            // Very next frame MUST force a verified IDR!
            let r2 = sender
                .send_captured_frame(&dummy_video_captured_frame(2))
                .unwrap();
            assert!(
                r2.is_keyframe,
                "native LTR dropout during mark_ltr must force a verified IDR on the next frame"
            );
        }

        // Subtest B: mid-encode native LTR dropout during `recover_ltr` (non-IDR returned) MUST
        // reject the unverified P-frame, invalidate anchors, disable native LTR, and force IDR!
        {
            let (tx_backend, _rx_backend) = InMemoryQuicDatagramPair::connected(256, 1452);
            let transport = Arc::new(QuicDatagramFallback::new(
                tx_backend,
                QuicDatagramConfig::default(),
                None,
            ));
            let mut cfg = SenderConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
            cfg.ltr.slot_count = 2;
            cfg.max_fec_parity_m = 0;

            let mut sender = UspSender::with_transport(
                cfg,
                transport,
                None,
                Some(Box::new(MockLtrCapEncoder::new(2))),
            )
            .unwrap();

            let r0 = sender
                .send_captured_frame(&dummy_video_captured_frame(0))
                .unwrap();
            let fid0 = r0.frame_id.unwrap();
            sender.ltr.on_decoder_ack(fid0, Some(fid0), 10_000);
            sender.ltr.on_unrecoverable_loss(fid0);

            sender.video_encoder = Some(Box::new({
                let mut e = MockLtrCapEncoder::new(2);
                e.force_next_idr = false;
                e.drop_native_on_next_recover = true;
                e
            }));
            let r1 = sender
                .send_captured_frame(&dummy_video_captured_frame(1))
                .unwrap();
            assert!(
                r1.is_idle && r1.packets_sent == 0,
                "unverified non-IDR recovery after native LTR dropout must be suppressed"
            );
            assert!(!sender.ltr_native_recovery);
            assert_eq!(sender.ltr.confirmed_count(), 0);
            assert!(sender.has_pending_keyframe());

            let r2 = sender
                .send_captured_frame(&dummy_video_captured_frame(2))
                .unwrap();
            assert!(
                r2.is_keyframe && r2.packets_sent > 0,
                "following frame after native LTR recovery dropout must emit a verified IDR"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gpu_fast_path_exits_stale_on_low_motion_empty_dirty_rects_typing() {
        use std::any::Any;
        use unbezel_stream_hw::{
            BitstreamFormat, EncodeConfig, EncodedSlice, FrameSurface, HwError, HwResult,
            NativeSurfaceHandle, PixelFormat as HwPixelFormat, VideoCodec,
        };
        use unbezel_stream_transport::QuicDatagramBackend;

        #[derive(Debug)]
        struct TinyPFrameGpuSurface {
            width: u32,
            height: u32,
            bgra: Vec<u8>,
        }
        impl FrameSurface for TinyPFrameGpuSurface {
            fn width(&self) -> u32 {
                self.width
            }
            fn height(&self) -> u32 {
                self.height
            }
            fn pixel_format(&self) -> HwPixelFormat {
                HwPixelFormat::Bgra8
            }
            fn is_zero_copy_gpu(&self) -> bool {
                true
            }
            fn native_handle(&self) -> NativeSurfaceHandle {
                NativeSurfaceHandle::CpuBuffer
            }
            fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
                if dst.len() != self.bgra.len() {
                    return Err(HwError::InvalidConfig(
                        "mismatched bgra readback buffer length".to_owned(),
                    ));
                }
                dst.copy_from_slice(&self.bgra);
                Ok(())
            }
            fn as_any(&self) -> &(dyn Any + 'static) {
                self
            }
        }

        #[derive(Debug)]
        struct TinyTypingMockEncoder {
            cfg: EncodeConfig,
            frame_idx: u64,
        }
        impl HardwareVideoEncoder for TinyTypingMockEncoder {
            fn config(&self) -> &EncodeConfig {
                &self.cfg
            }
            fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
                let is_keyframe = self.frame_idx == 0;
                self.frame_idx += 1;
                // Initial IDR is large; subsequent typing P-frames are tiny (~512 B).
                let payload_len = if is_keyframe { 16_384 } else { 512 };
                let mut payload = vec![0x22u8; payload_len];
                payload[0..4].copy_from_slice(&[0, 0, 0, 1]);
                Ok(vec![EncodedSlice {
                    frame_id: frame.frame_id,
                    slice_id: 0,
                    slice_count: 1,
                    codec: self.cfg.codec,
                    format: BitstreamFormat::AnnexB,
                    is_keyframe,
                    is_ltr: is_keyframe,
                    capture_ts_us: frame.capture_ts_us,
                    encode_done_ts_us: frame.capture_ts_us,
                    encode_latency_us: 100,
                    payload,
                    parameter_sets: None,
                }])
            }
            fn force_keyframe(&mut self) {}
            fn set_bitrate(&mut self, bps: u32) -> HwResult<()> {
                self.cfg.bitrate_bps = bps;
                Ok(())
            }
            fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
                Ok(Vec::new())
            }
            fn is_hardware_accelerated(&self) -> bool {
                true
            }
        }

        let width = 1280u32;
        let height = 720u32;
        let (tx_ep, rx_ep) = InMemoryQuicDatagramPair::connected(512, 1452);
        let transport = Arc::new(QuicDatagramFallback::new(
            tx_ep,
            QuicDatagramConfig {
                pool_capacity: 512,
                pool_buf_size: 2048,
            },
            None,
        ));
        let mut cfg = SenderConfig::new(width, height, 60, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.max_fec_parity_m = 0;
        let enc = TinyTypingMockEncoder {
            cfg: EncodeConfig::low_latency(width, height, 60, VideoCodec::H264),
            frame_idx: 0,
        };
        let mut sender =
            UspSender::with_transport(cfg, transport, None, Some(Box::new(enc))).unwrap();

        let mut bgra = vec![0x20u8; (width as usize) * (height as usize) * 4];
        let make_frame = |fid: u64, pixels: &[u8]| CapturedFrame {
            frame_id: fid,
            capture_ts_us: fid * 16_666,
            width,
            height,
            pixel_format: HwPixelFormat::Bgra8,
            dirty_rects: Vec::new(), // Simulates macOS SCK omitting dirty_rects during typing.
            move_rects: Vec::new(),
            surface: Arc::new(TinyPFrameGpuSurface {
                width,
                height,
                bgra: pixels.to_vec(),
            }),
            is_idle: false,
        };

        // Frame 0: initial 720p+ keyframe takes GPU fast path -> sets `hybrid_prev_stale = true`.
        let r0 = sender.send_captured_frame(&make_frame(0, &bgra)).unwrap();
        assert!(r0.is_keyframe);
        assert!(sender.hybrid_prev_stale);
        while rx_ep.try_recv_datagram().unwrap().is_some() {}

        // Frames 1..=5: 5 low-motion typing P-frames with empty `dirty_rects` exit stale GPU mode.
        for fid in 1..=5u64 {
            bgra[(fid as usize) * 4] ^= 0xFF;
            let rep = sender.send_captured_frame(&make_frame(fid, &bgra)).unwrap();
            assert!(!rep.is_idle);
            while rx_ep.try_recv_datagram().unwrap().is_some() {}
        }
        assert!(
            !sender.hybrid_prev_stale,
            "low-motion typing with empty dirty_rects must exit stale GPU 4:2:0 fast path"
        );

        // Frame 6: next typed character routes through lossless 4:4:4 DamageTile!
        bgra[64] ^= 0xAA;
        let r6 = sender.send_captured_frame(&make_frame(6, &bgra)).unwrap();
        assert!(
            r6.damage_tile_count > 0,
            "post-resync typing frame must emit crisp 4:4:4 DamageTiles"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wan_pacer_queue_wait_does_not_poison_cc_into_min_bitrate_deadlock() {
        #[derive(Debug)]
        struct MockPacedTransport {
            inner: Arc<QuicDatagramFallback<InMemoryQuicDatagramPair>>,
            wait_us: std::sync::atomic::AtomicU32,
        }
        impl MediaDatagramTransport for MockPacedTransport {
            fn kind(&self) -> unbezel_stream_transport::TransportKind {
                self.inner.kind()
            }
            fn pool(&self) -> &unbezel_stream_transport::PacketPool {
                self.inner.pool()
            }
            fn max_datagram_payload(&self) -> usize {
                self.inner.max_datagram_payload()
            }
            fn active_mtu(&self) -> usize {
                self.inner.active_mtu()
            }
            fn send_packet(
                &self,
                packet: unbezel_stream_transport::PacketBuf,
            ) -> Result<(), unbezel_stream_transport::TransportError> {
                self.inner.send_packet(packet)
            }
            fn tx_queue_wait_us(&self, _packet_seq: u16) -> Option<u32> {
                Some(self.wait_us.load(std::sync::atomic::Ordering::Relaxed))
            }
            fn try_recv_packet(
                &self,
            ) -> Result<
                Option<unbezel_stream_transport::ReceivedPacket>,
                unbezel_stream_transport::TransportError,
            > {
                self.inner.try_recv_packet()
            }
            fn recv_packet_timeout(
                &self,
                timeout: Duration,
            ) -> Result<
                Option<unbezel_stream_transport::ReceivedPacket>,
                unbezel_stream_transport::TransportError,
            > {
                self.inner.recv_packet_timeout(timeout)
            }
            fn try_recv_batch(
                &self,
                out: &mut Vec<unbezel_stream_transport::ReceivedPacket>,
                max: usize,
            ) -> Result<usize, unbezel_stream_transport::TransportError> {
                self.inner.try_recv_batch(out, max)
            }
            fn telemetry(&self) -> unbezel_stream_transport::TelemetrySnapshot {
                self.inner.telemetry()
            }
            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }

        let (tx_ep, _rx_ep) = InMemoryQuicDatagramPair::connected(64, 1500);
        let inner = Arc::new(QuicDatagramFallback::new(
            tx_ep,
            QuicDatagramConfig::default(),
            None,
        ));
        let mock = Arc::new(MockPacedTransport {
            inner,
            wait_us: std::sync::atomic::AtomicU32::new(120_000),
        });
        let mut cfg = SenderConfig::new(1280, 720, 60, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.cc.min_bitrate_bps = 2_000_000;
        cfg.cc.initial_bitrate_bps = 2_500_000;
        cfg.cc.max_bitrate_bps = 32_000_000;
        cfg.cc.control_interval_us = 250_000;
        cfg.cc.probe_gain_per_sec = 0.35;
        let mut sender = UspSender::with_transport(
            cfg,
            Arc::clone(&mock) as Arc<dyn MediaDatagramTransport>,
            None,
            None,
        )
        .unwrap();

        // Simulate 12 consecutive frames where the sender's MicrosecondPacer held packets for
        // 120 ms (causing the uncalibrated receiver to report EWMA-smoothed OWD +
        // CONGESTION_WARNING) on a clean 12 ms RTT link, followed by tiny frames (0 ms pacer wait)
        // whose receiver EWMA still carries residual 0.7x/step memory, plus contiguous AudioFrame
        // advancing seq + 1!
        let mut seq = 10u16;
        let mut now_us = 1_000_000u64;
        let mut rx_smoothed_owd = 0.0_f64;
        for step in 0..12u64 {
            let cap_ts = (now_us.saturating_sub(5_000)) as u32;
            sender.twcc.record_send(seq, cap_ts, now_us);
            let pacer_wait_us = if step < 8 { 120_000 } else { 0 };
            mock.wait_us
                .store(pacer_wait_us, std::sync::atomic::Ordering::Relaxed);
            // Exact receiver estimator (`0.30` EWMA of `pacer_wait_us` on clean link).
            rx_smoothed_owd += 0.30 * (f64::from(pacer_wait_us) - rx_smoothed_owd);
            // On odd steps, advance `highest_packet_seq` by +1 to simulate a contiguous urgent
            // AudioFrame arriving right after the media packet while `echo_capture_ts_us` still
            // references `seq`.
            let ack_high = if step % 2 == 1 {
                seq.wrapping_add(1)
            } else {
                seq
            };
            let ack_ts = now_us + u64::from(pacer_wait_us) + 12_000;
            sender.handle_feedback_ack(
                FeedbackAck {
                    highest_packet_seq: ack_high,
                    flags: FeedbackFlags::CONGESTION_WARNING,
                    echo_capture_ts_us: cap_ts,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: rx_smoothed_owd.round() as i32,
                    recv_rate_kbps: 2_500,
                    ..FeedbackAck::default()
                },
                ack_ts,
            );
            assert_eq!(
                sender.last_twcc_rtt_us(),
                Some(12_000),
                "true wire RTT must exclude sender pacer wait even when AudioFrame advances seq"
            );
            seq = seq.wrapping_add(4);
            now_us += 300_000;
        }

        assert!(
            sender.cc.target_bitrate_bps() > 3_500_000,
            "sender-side pacer wait must NOT deadlock WAN bitrate at 2 Mbps; got {} bps",
            sender.cc.target_bitrate_bps()
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn pacing_calibration_preserves_real_network_congestion_and_handles_over_1024_packets() {
        #[derive(Debug)]
        struct PerSeqWaitTransport {
            inner: Arc<QuicDatagramFallback<InMemoryQuicDatagramPair>>,
            waits: std::sync::Mutex<std::collections::HashMap<u16, u32>>,
        }
        impl MediaDatagramTransport for PerSeqWaitTransport {
            fn kind(&self) -> unbezel_stream_transport::TransportKind {
                self.inner.kind()
            }
            fn pool(&self) -> &unbezel_stream_transport::PacketPool {
                self.inner.pool()
            }
            fn max_datagram_payload(&self) -> usize {
                self.inner.max_datagram_payload()
            }
            fn active_mtu(&self) -> usize {
                self.inner.active_mtu()
            }
            fn send_packet(
                &self,
                packet: unbezel_stream_transport::PacketBuf,
            ) -> Result<(), unbezel_stream_transport::TransportError> {
                self.inner.send_packet(packet)
            }
            fn tx_queue_wait_us(&self, packet_seq: u16) -> Option<u32> {
                self.waits.lock().unwrap().get(&packet_seq).copied()
            }
            fn try_recv_packet(
                &self,
            ) -> Result<
                Option<unbezel_stream_transport::ReceivedPacket>,
                unbezel_stream_transport::TransportError,
            > {
                self.inner.try_recv_packet()
            }
            fn recv_packet_timeout(
                &self,
                timeout: Duration,
            ) -> Result<
                Option<unbezel_stream_transport::ReceivedPacket>,
                unbezel_stream_transport::TransportError,
            > {
                self.inner.recv_packet_timeout(timeout)
            }
            fn try_recv_batch(
                &self,
                out: &mut Vec<unbezel_stream_transport::ReceivedPacket>,
                max: usize,
            ) -> Result<usize, unbezel_stream_transport::TransportError> {
                self.inner.try_recv_batch(out, max)
            }
            fn telemetry(&self) -> unbezel_stream_transport::TelemetrySnapshot {
                self.inner.telemetry()
            }
            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }

        let (tx_ep, _rx_ep) = InMemoryQuicDatagramPair::connected(64, 1500);
        let inner = Arc::new(QuicDatagramFallback::new(
            tx_ep,
            QuicDatagramConfig::default(),
            None,
        ));
        let mock = Arc::new(PerSeqWaitTransport {
            inner,
            waits: std::sync::Mutex::new(std::collections::HashMap::new()),
        });
        let mut cfg = SenderConfig::new(1280, 720, 60, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.cc.min_bitrate_bps = 2_000_000;
        cfg.cc.initial_bitrate_bps = 12_000_000;
        cfg.cc.max_bitrate_bps = 32_000_000;
        cfg.cc.control_interval_us = 150_000;
        let mut sender = UspSender::with_transport(
            cfg,
            Arc::clone(&mock) as Arc<dyn MediaDatagramTransport>,
            None,
            None,
        )
        .unwrap();

        // 1. Burst into an empty pacer (`group_start_wait = 0 ms`, `tail_wait = 120 ms`) PLUS a
        //    genuine 50 ms network queue (`group_min = 50 ms`, `latest = 170 ms` -> receiver obs =
        //    `0.85*50 + 0.15*170 = 68 ms`), WITH a real intermediate mid-block ACK sent 20 ms
        //    before block EOF (must NOT double-step sender EWMA). Sender must subtract only the
        //    pacer's true `18 ms` contribution so the genuine 50 ms network queue cuts bitrate!
        let mut seq = 0u16;
        let mut now_us = 1_000_000u64;
        let mut rx_smoothed = 0.0_f64;
        for _ in 0..8 {
            let cap_ts = (now_us - 4_000) as u32;
            let start_seq = seq;
            let mid_seq = seq.wrapping_add(31);
            let tail_seq = seq.wrapping_add(39);
            sender.twcc.record_range(start_seq, 40, cap_ts, now_us);
            {
                let mut w = mock.waits.lock().unwrap();
                for off in 0u16..40 {
                    let wait = if off == 39 {
                        120_000
                    } else {
                        u32::from(off) * 3_000
                    };
                    w.insert(start_seq.wrapping_add(off), wait);
                }
            }
            // Intermediate 32-pkt ACK before block EOF (receiver did not step on EOF yet).
            sender.handle_feedback_ack(
                FeedbackAck {
                    highest_packet_seq: mid_seq,
                    flags: FeedbackFlags::NONE,
                    echo_capture_ts_us: cap_ts,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: rx_smoothed.round() as i32,
                    recv_rate_kbps: 7_000,
                    ..FeedbackAck::default()
                },
                now_us + 108_000,
            );
            let obs_rx = 0.85 * 50_000.0 + 0.15 * 170_000.0; // 68 ms
            rx_smoothed += 0.30 * (obs_rx - rx_smoothed);
            sender.handle_feedback_ack(
                FeedbackAck {
                    highest_packet_seq: tail_seq,
                    flags: FeedbackFlags::CONGESTION_WARNING,
                    echo_capture_ts_us: cap_ts,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: rx_smoothed.round() as i32,
                    recv_rate_kbps: 7_000,
                    ..FeedbackAck::default()
                },
                now_us + 132_000,
            );
            seq = seq.wrapping_add(40);
            now_us += 200_000;
        }
        assert!(
            sender.cc.target_bitrate_bps() < 10_000_000,
            "genuine 50ms network queue behind empty-pacer 120ms tail burst must cut bitrate; got {} bps",
            sender.cc.target_bitrate_bps()
        );

        // 2. Real receiver `UspCc` driven packet-by-packet across a 3-block (3 x 128 = 384 pkt)
        //    multi-block keyframe sharing one `capture_ts_us`, paced at 4 ms/packet on a clean
        //    12 ms RTT link with intermediate 32-pkt ACKs: sender's per-block control-window
        //    tracking must mirror the receiver's `frame_changed` window resets so bitrate ramps
        //    up instead of collapsing!
        let mut wan_cfg = SenderConfig::new(2560, 1440, 60, StreamMode::HybridAdaptive);
        wan_cfg.cc.profile = LinkProfile::WanRelay;
        wan_cfg.cc.min_bitrate_bps = 2_000_000;
        wan_cfg.cc.initial_bitrate_bps = 2_500_000;
        wan_cfg.cc.max_bitrate_bps = 32_000_000;
        wan_cfg.cc.control_interval_us = 150_000;
        wan_cfg.cc.probe_gain_per_sec = 0.35;
        let (tx_ep2, _rx_ep2) = InMemoryQuicDatagramPair::connected(64, 1500);
        let inner2 = Arc::new(QuicDatagramFallback::new(
            tx_ep2,
            QuicDatagramConfig::default(),
            None,
        ));
        let mock2 = Arc::new(PerSeqWaitTransport {
            inner: inner2,
            waits: std::sync::Mutex::new(std::collections::HashMap::new()),
        });
        let mut mb_sender = UspSender::with_transport(
            wan_cfg,
            Arc::clone(&mock2) as Arc<dyn MediaDatagramTransport>,
            None,
            None,
        )
        .unwrap();
        let rx_cc_cfg = unbezel_stream_core::UspCcConfig {
            profile: LinkProfile::WanRelay,
            control_interval_us: 100_000,
            ..unbezel_stream_core::UspCcConfig::default()
        };
        let mut real_rx_cc = UspCc::new(rx_cc_cfg);

        // Prime baseline OWD on a clean 1-packet frame first (wait = 0 ms).
        let t_base = 1_000_000u64;
        mb_sender
            .twcc
            .record_range(0, 1, (t_base - 4_000) as u32, t_base);
        mock2.waits.lock().unwrap().insert(0, 0);
        real_rx_cc.on_packet_received(
            unbezel_stream_core::PacketMeta {
                packet_seq: 0,
                frame_id: 0,
                slice_id: 0,
                sym_idx: 0,
                data_k: 1,
                parity_m: 0,
                flags: unbezel_stream_transport::FLAG_END_OF_FRAME,
                capture_ts_us: (t_base - 4_000) as u32,
            },
            t_base + 6_000,
            1200,
        );

        // Now send a 3-block (3 x 128 = 384 pkts) multi-block keyframe sharing `kf_cap_ts`,
        // paced at 4 ms/pkt across `frame_id` 1, 2, 3, emitting intermediate ACKs every 32 pkts
        // plus block-EOF ACKs.
        let kf_enq = t_base + 150_000;
        let kf_cap_ts = (kf_enq - 4_000) as u32;
        for blk in 0u32..3 {
            let blk_start = 1u16 + (blk as u16) * 128;
            mb_sender
                .twcc
                .record_range(blk_start, 128, kf_cap_ts, kf_enq);
            for offset in 0u16..128 {
                let s = blk_start.wrapping_add(offset);
                let global_idx = blk * 128 + u32::from(offset);
                let wait_us = global_idx * 4_000;
                mock2.waits.lock().unwrap().insert(s, wait_us);
                let rx_ts = kf_enq + u64::from(wait_us) + 6_000;
                let flags = if offset == 127 {
                    unbezel_stream_transport::FLAG_END_OF_FRAME
                } else {
                    0
                };
                real_rx_cc.on_packet_received(
                    unbezel_stream_core::PacketMeta {
                        packet_seq: s,
                        frame_id: 1 + blk,
                        slice_id: 0,
                        sym_idx: offset as u8,
                        data_k: 128,
                        parity_m: 0,
                        flags,
                        capture_ts_us: kf_cap_ts,
                    },
                    rx_ts,
                    1200,
                );
                if (offset + 1) % 32 == 0 {
                    let snap = real_rx_cc.snapshot();
                    let mut fb_flags = FeedbackFlags::NONE;
                    if snap.state == unbezel_stream_core::BandwidthState::Overusing {
                        fb_flags |= FeedbackFlags::CONGESTION_WARNING;
                    }
                    mb_sender.handle_feedback_ack(
                        FeedbackAck {
                            highest_packet_seq: s,
                            flags: fb_flags,
                            echo_capture_ts_us: kf_cap_ts,
                            sack_bitmap: u64::MAX,
                            owd_gradient_us: snap.smoothed_queue_us.round() as i32,
                            recv_rate_kbps: 2_500,
                            ..FeedbackAck::default()
                        },
                        rx_ts + 6_000,
                    );
                }
            }
        }
        assert!(
            mb_sender.cc.target_bitrate_bps() >= 2_500_000,
            "clean 3-block paced keyframe with real UspCc receiver must not collapse bitrate; got {} bps",
            mb_sender.cc.target_bitrate_bps()
        );

        // 3. Ring capacity (>1024 packets in a large multi-block keyframe) must retain slot 0's
        //    timestamp & block_start_seq without wrap-around overwrite!
        let big_start = 10_000u16;
        let big_cap = 9_999_000u32;
        sender
            .twcc
            .record_range(big_start, 1_500, big_cap, 10_000_000);
        assert_eq!(
            sender.twcc.resolve_matching_group(big_start, big_cap),
            Some((big_start, big_start))
        );
        assert_eq!(
            sender
                .twcc
                .resolve_matching_group(big_start.wrapping_add(1_499), big_cap),
            Some((big_start.wrapping_add(1_499), big_start))
        );
    }

    #[test]
    fn mixed_slow_damage_tile_and_fast_video_does_not_collapse_wan_bitrate() {
        let (tx_ep, _rx_ep) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            tx_ep,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = SenderConfig::new(2560, 1440, 60, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.cc.min_bitrate_bps = 2_000_000;
        cfg.cc.initial_bitrate_bps = 12_000_000;
        cfg.cc.max_bitrate_bps = 32_000_000;
        cfg.cc.control_interval_us = 150_000;
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        let mut real_rx_cc = UspCc::new(unbezel_stream_core::UspCcConfig {
            profile: LinkProfile::WanRelay,
            control_interval_us: 100_000,
            ..unbezel_stream_core::UspCcConfig::default()
        });

        // Prime fast 2 ms NVENC video baseline, then alternate 35 ms CPU DamageTile readback
        // bursts and fast 2 ms GPU frames across 4 seconds (> 2 s legacy baseline window!) on a
        // clean 12 ms RTT link. Unified EWMA calibration must absorb the 33 ms encode jitter tail
        // so WAN bitrate never collapses.
        let mut now_us = 1_000_000u64;
        let mut seq = 0u16;
        for frame_idx in 0u32..24 {
            let encode_us = if frame_idx == 0 || frame_idx % 4 == 3 {
                2_000
            } else {
                35_000
            };
            let cap_ts = now_us as u32;
            let tx_ts = now_us + encode_us;
            let pkts = 16u16;
            sender
                .twcc
                .record_range(seq, usize::from(pkts), cap_ts, tx_ts);
            for off in 0..pkts {
                let s = seq.wrapping_add(off);
                let flags = if off + 1 == pkts {
                    unbezel_stream_transport::FLAG_END_OF_FRAME
                } else {
                    0
                };
                real_rx_cc.on_packet_received(
                    unbezel_stream_core::PacketMeta {
                        packet_seq: s,
                        frame_id: frame_idx,
                        slice_id: 0,
                        sym_idx: off as u8,
                        data_k: pkts as u8,
                        parity_m: 0,
                        flags,
                        capture_ts_us: cap_ts,
                    },
                    tx_ts + 6_000,
                    1100,
                );
            }
            let snap = real_rx_cc.snapshot();
            let mut flags = FeedbackFlags::NONE;
            if snap.state == unbezel_stream_core::BandwidthState::Overusing {
                flags |= FeedbackFlags::CONGESTION_WARNING;
            }
            sender.handle_feedback_ack(
                FeedbackAck {
                    highest_packet_seq: seq.wrapping_add(pkts - 1),
                    flags,
                    echo_capture_ts_us: cap_ts,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: snap.smoothed_queue_us.round() as i32,
                    recv_rate_kbps: 2_500,
                    ..FeedbackAck::default()
                },
                tx_ts + 12_000,
            );
            seq = seq.wrapping_add(pkts);
            now_us += 170_000;
        }

        assert!(
            sender.cc.target_bitrate_bps() >= 11_000_000,
            "mixed 35ms DamageTile and 2ms GPU frames on a clean WAN must not collapse bitrate; got {} bps",
            sender.cc.target_bitrate_bps()
        );
    }

    #[test]
    fn audio_only_idle_acks_beyond_residual_window_never_trigger_stale_cc_cuts() {
        let (tx_ep, _rx_ep) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            tx_ep,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = SenderConfig::new(2560, 1440, 60, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.cc.min_bitrate_bps = 2_000_000;
        cfg.cc.initial_bitrate_bps = 12_000_000;
        cfg.cc.max_bitrate_bps = 32_000_000;
        cfg.cc.control_interval_us = 150_000;
        let mut sender = UspSender::with_transport(cfg, transport, None, None).unwrap();

        // Prime a baseline frame, then a paced/slow media frame that raised `CONGESTION_WARNING`
        // on the receiver strictly due to sender delay (`calibrated == 0`).
        let t0 = 1_000_000u64;
        sender.twcc.record_range(0, 1, (t0 - 2_000) as u32, t0);
        sender.handle_feedback_ack(
            FeedbackAck {
                highest_packet_seq: 0,
                flags: FeedbackFlags::NONE,
                echo_capture_ts_us: (t0 - 2_000) as u32,
                sack_bitmap: u64::MAX,
                owd_gradient_us: 0,
                recv_rate_kbps: 10_000,
                ..FeedbackAck::default()
            },
            t0 + 12_000,
        );

        let t1 = t0 + 200_000;
        let media_cap_ts = (t1 - 120_000) as u32;
        sender.twcc.record_range(1, 1, media_cap_ts, t1);
        sender.handle_feedback_ack(
            FeedbackAck {
                highest_packet_seq: 1,
                flags: FeedbackFlags::CONGESTION_WARNING,
                echo_capture_ts_us: media_cap_ts,
                sack_bitmap: u64::MAX,
                owd_gradient_us: 35_400,
                recv_rate_kbps: 2_500,
                ..FeedbackAck::default()
            },
            t1 + 12_000,
        );
        let bitrate_after_media = sender.cc.target_bitrate_bps();
        assert!(bitrate_after_media >= 11_000_000);

        // Now deliver 2.5 seconds of 5 ms audio-only ACKs (500 packets advancing
        // `highest_packet_seq` past the 16-packet TWCC lookback and past the 1 s residual window)
        // while `echo_capture_ts_us`, `owd_gradient_us`, `recv_rate_kbps`, and `CONGESTION_WARNING`
        // stay frozen on the idle receiver. Bitrate must NOT budge!
        for audio_idx in 1u16..=500 {
            let ack_ts = t1 + 12_000 + u64::from(audio_idx) * 5_000;
            sender.handle_feedback_ack(
                FeedbackAck {
                    highest_packet_seq: 1u16.wrapping_add(audio_idx),
                    flags: FeedbackFlags::CONGESTION_WARNING,
                    echo_capture_ts_us: media_cap_ts,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: 35_400,
                    recv_rate_kbps: 2_500,
                    ..FeedbackAck::default()
                },
                ack_ts,
            );
        }
        assert_eq!(
            sender.cc.target_bitrate_bps(),
            bitrate_after_media,
            "audio-only idle ACKs repeating frozen receiver CC metrics must never cut WAN bitrate"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn clean_rate_control_vbv_drop_does_not_trigger_forced_idr_spiral() {
        use unbezel_stream_hw::{EncodeConfig, VideoCodec};
        use unbezel_stream_transport::{
            InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
        };

        #[derive(Debug)]
        struct DropFrameOneEncoder {
            cfg: EncodeConfig,
            force_kf: bool,
            last_clean_drop: bool,
        }
        impl HardwareVideoEncoder for DropFrameOneEncoder {
            fn config(&self) -> &EncodeConfig {
                &self.cfg
            }
            fn is_hardware_accelerated(&self) -> bool {
                true
            }
            fn set_bitrate(&mut self, bitrate_bps: u32) -> unbezel_stream_hw::HwResult<()> {
                self.cfg.bitrate_bps = bitrate_bps;
                Ok(())
            }
            fn force_keyframe(&mut self) {
                self.force_kf = true;
            }
            fn encode_frame(
                &mut self,
                frame: &CapturedFrame,
            ) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
                self.last_clean_drop = false;
                if frame.frame_id == 1 && !self.force_kf {
                    self.last_clean_drop = true;
                    return Ok(Vec::new());
                }
                let is_kf = std::mem::take(&mut self.force_kf);
                Ok(vec![unbezel_stream_hw::EncodedSlice {
                    frame_id: frame.frame_id,
                    slice_id: 0,
                    slice_count: 1,
                    codec: self.cfg.codec,
                    format: unbezel_stream_hw::BitstreamFormat::AnnexB,
                    is_keyframe: is_kf,
                    is_ltr: false,
                    capture_ts_us: frame.capture_ts_us,
                    encode_done_ts_us: frame.capture_ts_us + 500,
                    encode_latency_us: 500,
                    payload: vec![
                        0x00,
                        0x00,
                        0x00,
                        0x01,
                        if is_kf { 0x65 } else { 0x41 },
                        0xAA,
                    ],
                    parameter_sets: None,
                }])
            }
            fn last_encode_dropped_cleanly(&self) -> bool {
                self.last_clean_drop
            }
            fn flush(
                &mut self,
            ) -> unbezel_stream_hw::HwResult<Vec<unbezel_stream_hw::EncodedSlice>> {
                Ok(Vec::new())
            }
        }

        let make_frame = |id: u64| CapturedFrame {
            frame_id: id,
            capture_ts_us: monotonic_now_us(),
            width: 320,
            height: 180,
            pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: Arc::new(
                unbezel_stream_hw::CpuFrameSurface::from_bgra(320, 180, vec![0u8; 320 * 180 * 4])
                    .unwrap(),
            ),
            is_idle: false,
        };

        for mode in [StreamMode::UltraLowLatencyVideo, StreamMode::HybridAdaptive] {
            let (tx_pair, _rx_pair) = InMemoryQuicDatagramPair::connected(128, 1500);
            let transport = Arc::new(QuicDatagramFallback::new(
                tx_pair,
                QuicDatagramConfig::default(),
                None,
            ));
            let mut sender = UspSender::with_transport(
                SenderConfig::new(320, 180, 60, mode),
                transport as Arc<dyn MediaDatagramTransport>,
                None,
                Some(Box::new(DropFrameOneEncoder {
                    cfg: EncodeConfig::low_latency(320, 180, 60, VideoCodec::H264),
                    force_kf: true,
                    last_clean_drop: false,
                })),
            )
            .unwrap();

            let f0 = sender.send_video_captured_frame(&make_frame(0)).unwrap();
            assert!(f0.is_keyframe && f0.packets_sent > 0);
            let f1 = sender.send_video_captured_frame(&make_frame(1)).unwrap();
            assert_eq!(f1.packets_sent, 0);
            assert!(
                sender.deferred_capture,
                "clean VBV skip must arm deferred_capture"
            );
            assert!(
                !sender.pending_hybrid_keyframe,
                "clean VBV skip must NOT force pending_hybrid_keyframe"
            );
            let f2 = if mode == StreamMode::HybridAdaptive {
                sender.recover_missing_hybrid_video();
                assert!(sender.retry_full_video);
                // Even a stationary capture must repair the missing video first.
                let mut next = make_frame(2);
                next.is_idle = true;
                let report = sender.send_captured_frame(&next).unwrap();
                assert!(!sender.retry_full_video);
                assert!(sender.has_pending_settle());
                report
            } else {
                sender.send_video_captured_frame(&make_frame(2)).unwrap()
            };
            assert!(f2.packets_sent > 0);
            assert!(
                !f2.is_keyframe,
                "frame after clean VBV skip must encode as normal P-frame, not IDR spiral"
            );
            assert_eq!(sender.stats().video_keyframes_sent, 1);
            assert_eq!(sender.stats().desktop_keyframes_sent, 0);
        }
    }
}
