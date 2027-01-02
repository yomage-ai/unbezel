//! Production USP v1 [`UspReceiver`] composing 0-RTT AEAD UDP reception,
//! [`FrameRingReassembler`] (0-RTT Cauchy RS FEC recovery + incremental slice pipelining),
//! [`Compositor`] (4:4:4 `BlitOp` + `DamageTile` framebuffer), [`HardwareVideoDecoder`],
//! `UspCc` feedback telemetry, and `VsyncPll`.

use std::collections::VecDeque;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use unbezel_stream_core::{
    BandwidthState, CompletedFrame, FrameRingReassembler, IngestEvent, LinkProfile, PacketMeta,
    ReassemblerConfig, UspCc, VsyncPll, VsyncPllSample, VsyncPllSnapshot, frame_id_diff,
    frame_id_wrapping_add, seq_diff,
};
use unbezel_stream_hw::{
    BitstreamFormat, DecodedFrame, EncodedSlice, FrameSurface, HardwareVideoDecoder, HwError,
    monotonic_now_us,
};
use unbezel_stream_hybrid::{
    compositor::{Compositor, CursorCache, CursorShape, CursorState, CursorUpdate},
    tile::{PixelFormat as HybridPixelFormat, Rect as HybridRect},
};
use unbezel_stream_proto::{
    CONTROL_SYNC_LEN, CodecMode, ControlSync, FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags,
    HEADER_LEN, PacketFlags, PacketHeader, PacketType, StreamMode, decode_control_sync,
    decode_header, encode_control_sync_into, encode_feedback_ack_into,
};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MediaDatagramTransport, MtuConfig, ReceivedPacket, SessionRole,
    TxPriority, UdpMediaTransport, UdpTransportConfig, classify_usp_packet_priority,
};

use crate::audio::{
    AUDIO_FLAG_HAS_RED, AUDIO_FLAG_NONE, AUDIO_FRAME_HDR_LEN, AUDIO_RED_SUBHDR_LEN, AudioCodec,
    AudioCodecTag, AudioFrameHeader, AudioJitterBuffer, AudioJitterConfig, AvSyncTracker,
    ImaAdpcmAudioCodec, MAX_AUDIO_FRAME_SAMPLES, MAX_AUDIO_PCM_LEN, OpusAudioCodec,
    Pcm16AudioCodec, decode_audio_header, decode_audio_red_subhdr,
};
use crate::cursor::{
    CursorPacket, DEFAULT_CURSOR_CACHE_CAPACITY, decode_cursor_packet, decompress_cursor_bgra_into,
};
use crate::desktop::{Admission, DesktopCommit};
use crate::error::{StreamError, StreamResult};
use crate::packetizer::{
    decode_and_apply_hybrid_blits, decode_and_apply_hybrid_tiles, reconstruct_frame_payload,
    send_usp_packet, send_usp_packet_until,
};
use crate::session::{ReceiverConfig, ReceiverStats, SessionCredentials, wire_to_video_codec};

/// Completed frame output emitted by [`UspReceiver::poll_frame`].
#[derive(Debug)]
pub enum ReceivedFrame {
    /// Persistent 4:4:4 desktop compositor updated with all `BlitOp` and `DamageTile` patches
    /// for `frame_id`. Read the updated pixels zero-copy via [`UspReceiver::compositor`].
    Desktop {
        /// 24-bit wire `frame_id` of the completing desktop packet.
        frame_id: u32,
        /// The entire committed image starts a new reference chain.
        is_keyframe: bool,
        /// Sender capture timestamp (microseconds) carried on the USP header.
        capture_ts_us: u32,
        /// Receiver monotonic completion timestamp (microseconds).
        complete_ts_us: u64,
        /// Number of missing source symbols recovered via 0-RTT Cauchy RS FEC (`0` if clean).
        recovered_symbols: usize,
        /// Number of `BlitOp` records applied for this desktop frame.
        blits_applied: usize,
        /// Number of lossless `DamageTile` patches applied for this desktop frame.
        tiles_applied: usize,
    },
    /// Hardware-decoded (or synthetic-decoded) video frame backed by a zero-copy GPU/CPU surface.
    Video {
        /// 24-bit wire `frame_id`.
        frame_id: u32,
        /// The entire committed image starts a new reference chain.
        is_keyframe: bool,
        /// Sender capture timestamp (microseconds) carried on the USP header.
        capture_ts_us: u32,
        /// Receiver monotonic completion timestamp (microseconds) after decode.
        decode_done_ts_us: u64,
        /// Number of missing source symbols recovered via 0-RTT Cauchy RS FEC (`0` if clean).
        recovered_symbols: usize,
        /// Decoded frame carrying the zero-copy `IOSurface` / D3D11 / CPU surface.
        decoded: DecodedFrame,
    },
    /// Decoded low-latency 48 kHz audio frame (or deterministic PLC frame after packet drop).
    Audio {
        /// 16-bit wrapping audio sequence number.
        seq: u16,
        /// Sender capture timestamp (microseconds).
        capture_ts_us: u32,
        /// Receiver monotonic arrival/playout timestamp (microseconds).
        recv_ts_us: u64,
        /// Channel count (`1` = mono, `2` = stereo).
        channels: u8,
        /// Sample rate in Hz (`48_000`).
        sample_rate_hz: u32,
        /// Samples per channel (`120` = 2.5 ms, `240` = 5 ms).
        frame_samples: u16,
        /// `true` if synthesized by deterministic PLC after an audio packet drop.
        is_plc: bool,
        /// Interleaved 16-bit signed PCM samples (`frame_samples * channels`).
        pcm: Vec<i16>,
    },
    /// Decoupled hardware cursor move or shape update (touches zero video/tile state).
    Cursor {
        /// Sender capture timestamp (microseconds).
        capture_ts_us: u32,
        /// Receiver monotonic arrival timestamp (microseconds).
        recv_ts_us: u64,
        /// Cursor X position in framebuffer pixels.
        x: i32,
        /// Cursor Y position in framebuffer pixels.
        y: i32,
        /// Whether the cursor is currently visible.
        visible: bool,
        /// Active 64-bit cursor shape cache ID (`0` if unspecified).
        shape_id: u64,
        /// Newly decoded cursor shape bitmap when a shape packet arrived (`None` on 16B moves).
        shape: Option<CursorShape>,
    },
}

#[derive(Debug, Clone, Copy)]
struct SlotMeta {
    frame_id: u32,
    codec_mode: CodecMode,
    is_keyframe: bool,
    is_ltr: bool,
    is_retransmit_hint: bool,
    end_of_frame: bool,
    block_end_of_slice: bool,
    min_slice_id: u8,
    max_slice_id: u8,
    slice_end_sym: [Option<u8>; 16],
    partial_since: Option<Instant>,
    // Selective NACK state for incomplete hybrid desktop blocks (`BlitOp` / `DamageTile`):
    capture_ts_us: u32,
    data_k: u8,
    parity_m: u8,
    present_data_bits: [u64; 2],
    max_data_sym_seen: u8,
    nacked_mask: [u64; 2],
    nack_attempts: u8,
    nack_packets_sent: u8,
    last_nack_at: Option<Instant>,
}

impl Default for SlotMeta {
    fn default() -> Self {
        Self {
            frame_id: u32::MAX,
            codec_mode: CodecMode::Hevc,
            is_keyframe: false,
            is_ltr: false,
            is_retransmit_hint: false,
            end_of_frame: false,
            block_end_of_slice: false,
            min_slice_id: 0,
            max_slice_id: 0,
            slice_end_sym: [None; 16],
            partial_since: None,
            capture_ts_us: 0,
            data_k: 0,
            parity_m: 0,
            present_data_bits: [0; 2],
            max_data_sym_seen: 0,
            nacked_mask: [0; 2],
            nack_attempts: 0,
            nack_packets_sent: 0,
            last_nack_at: None,
        }
    }
}

/// Short stall timer before sending a NACK for an incomplete hybrid desktop block whose tail
/// stopped arriving (fires well before the 15 ms LAN / 40 ms WAN desync fallback).
const HYBRID_NACK_STALL_DELAY: Duration = Duration::from_millis(3);
/// Minimum spacing between NACK retry rounds for the same hybrid desktop block.
const HYBRID_NACK_RETRY_INTERVAL: Duration = Duration::from_millis(3);
/// Bounded NACK retry rounds per hybrid desktop block before falling back to desync + keyframe.
const MAX_HYBRID_NACK_ATTEMPTS: u8 = 2;
/// Hard per-block NACK packet ceiling (at most 2 mask halves per round × 2 rounds = 4 packets).
const MAX_HYBRID_NACK_PACKETS_PER_BLOCK: u8 = MAX_HYBRID_NACK_ATTEMPTS * 2;
/// Total TX queue/pool backpressure budget shared across a single receiver NACK recovery round.
const HYBRID_NACK_SEND_BUDGET: Duration = Duration::from_millis(2);

#[derive(Debug, Clone)]
struct PendingVideoBlock {
    frame_id: u32,
    codec_mode: CodecMode,
    capture_ts_us: u32,
    complete_ts_us: u64,
    min_slice_id: u8,
    is_keyframe: bool,
    is_ltr: bool,
    is_retransmit_hint: bool,
    end_of_slice: bool,
    end_of_frame: bool,
    recovered_symbols: usize,
    payload: Vec<u8>,
}

#[derive(Debug, Clone)]
struct PendingHybridFrame {
    frame_id: u32,
    codec_mode: CodecMode,
    is_keyframe: bool,
    end_of_frame: bool,
    capture_ts_us: u32,
    complete_ts_us: u64,
    recovered_symbols: usize,
    received_at: Instant,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct VideoMeta {
    frame_id: u32,
    end_fid: u32,
    capture_ts_us: u32,
    recovered_symbols: usize,
    is_ltr_anchor: bool,
    is_keyframe: bool,
    /// Decodable without the frames before it: a keyframe or a recovery frame.
    is_resync: bool,
}

/// How long recovery frames may keep failing before only a keyframe will do.
const VIDEO_RECOVERY_LIMIT: Duration = Duration::from_secs(1);

// Retire the resize stamp on frame progress, never on wall clock alone.
const RESOLUTION_HISTORY_FRAMES: i32 = 4096;

// A decoder can outlive its receiver. A local ticket must not alias a reused
// 24-bit frame ID, even across a flush or two sessions with identical timestamps.
fn next_decode_ticket() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

enum VideoFeedOutcome {
    Decoded(DecodedFrame),
    Queued,
    RecoveredError,
}

#[derive(Debug, Clone)]
struct PendingRoiBatch {
    effective_frame_id: u32,
    clear_all: bool,
    tile_size: u32,
    /// Announced number of regions, `0` if unknown.
    region_count: u8,
    regions: Vec<HybridRect>,
}

impl PendingRoiBatch {
    /// Showing video in only some of its regions would leave old pixels in the others.
    fn is_usable(&self) -> bool {
        !self.clear_all
            && !self.regions.is_empty()
            && (self.region_count == 0 || self.regions.len() == usize::from(self.region_count))
    }
}

/// Unified USP v1 media receiver supporting `HybridAdaptive`, `UltraLowLatencyVideo`, and
/// `SharpDesktop` modes with 0-RTT Cauchy RS FEC recovery and continuous `FeedbackAck` loop.
pub struct UspReceiver {
    config: ReceiverConfig,
    transport: Arc<dyn MediaDatagramTransport>,
    udp: Option<Arc<UdpMediaTransport>>,
    local_addr: Option<SocketAddr>,
    reassembler: FrameRingReassembler,
    slot_meta: Vec<SlotMeta>,
    compositor: Option<Compositor>,
    video_decoder: Option<Box<dyn HardwareVideoDecoder>>,
    cc: UspCc,
    vsync_pll: VsyncPll,

    // Ordered hybrid desktop state:
    desktop: DesktopCommit,
    // The last in-order block can be missing its successor even with an empty reorder queue.
    open_progress: Option<Instant>,
    pending_hybrid: Vec<PendingHybridFrame>,
    pending_blits_for_frame: usize,
    desktop_keyframe: bool,
    pending_tiles_for_frame: usize,
    /// Set when a hybrid `BlitOp`/`DamageTile` is genuinely lost or corrupted; suppresses
    /// subsequent non-keyframe deltas until a clean Hybrid Keyframe or Video IDR resynchronizes
    /// the persistent framebuffer and `tile_history` cache.
    hybrid_desynced: bool,
    last_desync_keyframe_req_us: u64,
    /// Tracks bounded NACK attempts for an unseen missing hybrid block
    /// `(frame_id, attempts, packets_sent, last_at)` so budget carries over if symbols arrive.
    missing_block_nack: Option<(u32, u8, u8, Instant)>,
    /// Shared per-`poll_frame` bounded send budget `(deadline, exhausted)` covering intermediate
    /// `FeedbackAck`, `MtuProbeReply`, and `ControlSync::Nack` emissions so saturated TX queues or
    /// exhausted `PacketPool`s never stall polling for 200 ms.
    poll_control_budget: Option<(Instant, bool)>,
    last_completed_media_was_video: bool,
    ready_frames: VecDeque<ReceivedFrame>,

    // Oversized multi-block video reassembly & video gap detection:
    pending_video_blocks: Vec<PendingVideoBlock>,
    last_video_block_fid: Option<u32>,
    /// Each local decode ticket owns the original first and final wire IDs.
    /// Only a matching output can advance the desktop chain.
    pending_video_meta: VecDeque<(u64, VideoMeta)>,
    /// Tracks whether `compositor` has been seeded by either a hybrid keyframe or a decoded video
    /// frame (prevents applying partial `SettleRefine` tiles onto an all-black uninitialized canvas).
    compositor_has_base: bool,
    /// Tracks whether `compositor` currently holds a valid sharp 4:4:4 base outside active hybrid
    /// video ROI regions (cleared on resize, desync, or full-screen video replacement).
    compositor_sharp_valid: bool,
    /// Active source DPI scale factor in hundredths (`100` = 1.0x, `200` = 2.0x).
    source_scale_x100: u16,
    /// Watermark `effective_frame_id` of the most recent resolution change; any older late-arriving
    /// hybrid/video packets (`frame_id < min_resolution_frame_id`) are dropped immediately so
    /// pre-resize `BlitOp`s can never corrupt the resized canvas. Cleared as soon as a post-resize
    /// frame is applied so 24-bit `frame_id` wraparound after ~4.6h can never drop fresh frames.
    min_resolution_frame_id: Option<u32>,
    /// Ordered by 24-bit effective frame, then 16-bit packet sequence.
    /// A size inferred from video has no sequence and may still receive DPI.
    last_resolution_change: Option<(u32, Option<u16>)>,
    /// Set after resizing `compositor` until a clean Hybrid Keyframe or Video IDR at the new
    /// resolution seeds the framebuffer.
    awaiting_resolution_keyframe: bool,
    /// Number of mid-stream resolution changes applied by this receiver.
    resolution_changes_applied: u64,
    last_pixel_resize: u64,

    // Region-level hybrid ROI compositing state (0 = sharp 4:4:4 Compositor, 1 = hardware Video):
    hybrid_video_regions: Vec<HybridRect>,
    hybrid_roi_tile_size: u32,
    hybrid_roi_mask: Vec<u8>,
    hybrid_roi_mask_dims: (u32, u32),
    hybrid_roi_active: bool,
    pending_roi_batches: Vec<PendingRoiBatch>,
    compositor_generation: u64,

    // Low-latency audio track + adaptive jitter buffer + A/V sync tracker:
    audio_pcm_codec: Pcm16AudioCodec,
    audio_adpcm_codec: ImaAdpcmAudioCodec,
    audio_opus_codec: OpusAudioCodec,
    audio_red_recovered: u64,
    audio_jitter: AudioJitterBuffer,
    av_sync: AvSyncTracker,
    audio_pcm_scratch: Vec<i16>,

    // Decoupled hardware cursor state (works in both Compositor and pure Video modes):
    fallback_cursor_cache: CursorCache,
    fallback_cursor_state: CursorState,
    cursor_pixels_scratch: Vec<u8>,
    pending_cursor_fid: Option<u32>,
    pending_cursor_data_k: u8,
    pending_cursor_received: u8,
    pending_cursor_chunks: Vec<Option<Vec<u8>>>,
    pending_cursor_assembled: Vec<u8>,

    // Continuous FeedbackAck / ControlSync state:
    last_feedback_sent_us: u64,
    packets_since_feedback: u32,
    last_echo_capture_ts_us: u32,
    /// Zero-alloc parking table for non-bulk priority packets (`AudioFrame`, `CursorShape`,
    /// `VideoRegionRect`, `BlitOp`, small interactive `DamageTile`) that jumped ahead of
    /// still-paced bulk media packets. Holding them until bulk `packet_seq` catches up (or
    /// expires after 1.5 s) prevents `GilbertElliottTracker` from falsely marking 100+ in-flight
    /// bulk packets lost.
    deferred_urgent_seqs: [(u16, u64); 256],
    deferred_urgent_len: usize,
    /// Last `highest_packet_seq` actually transmitted in a `FeedbackAck` so long deferred-seq
    /// drains emit overlapping <=32-step SACK checkpoints instead of skipping past the 64-bit SACK
    /// window and hiding real static-desktop audio loss from the sender.
    last_acked_highest_seq: Option<u16>,
    /// Zero-alloc FIFO of intermediate `(highest_packet_seq, sack_bitmap)` checkpoints captured
    /// when a deferred-seq drain advances >=32 packets while control TX is temporarily saturated.
    /// Drained in FIFO order ahead of newer live snapshots once control TX clears so the sender's
    /// 64-bit SACK window never skips over genuine lost packets.
    pending_sack_checkpoints: [(u16, u64); 16],
    pending_sack_head: usize,
    pending_sack_len: usize,
    last_ltr_frame_id: Option<u32>,
    last_ltr_slot_id: u8,
    fec_recovered_pending: bool,
    unrecoverable_pending: bool,
    keyframe_requested_pending: bool,
    /// When the decoder last lost its reference, until it decodes a frame it can resync on.
    video_recovery_since: Option<Instant>,
    feedback_seq: u16,
    feedback_frame_id: u32,
    vblank_seq: u32,
    shutdown_called: bool,

    // Reusable scratch buffers:
    rx_batch: Vec<ReceivedPacket>,
    frame_scratch: Vec<u8>,
    /// Last decoded hardware video surface deferred from eager 19.8 MB BGRA readback in
    /// `HybridAdaptive` mode; materialized lazily into `compositor` only when a subsequent
    /// non-keyframe `BlitOp`/`DamageTile` arrives.
    deferred_video_surface: Option<(u32, u32, Arc<dyn FrameSurface>)>,
    video_sync_scratch: Vec<u8>,

    // Telemetry counters:
    packets_received: u64,
    frames_completed: u64,
    hybrid_frames_applied: u64,
    video_frames_decoded: u64,
    video_multi_block_frames_reassembled: u64,
    audio_frames_received: u64,
    cursor_updates_received: u64,
    feedback_acks_sent: u64,
    control_syncs_sent: u64,
    nack_requests_sent: u64,
}

impl fmt::Debug for UspReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UspReceiver")
            .field("mode", &self.config.mode)
            .field("width", &self.config.width)
            .field("height", &self.config.height)
            .field("stream_id", &self.config.stream_id)
            .field("local_addr", &self.local_addr)
            .field("frames_completed", &self.frames_completed)
            .finish_non_exhaustive()
    }
}

impl UspReceiver {
    /// Performs 0-RTT HKDF-SHA256 key derivation from `creds`, binds a tuned raw UDP socket at
    /// `bind_addr` targeting `peer_addr`, and builds a ready-to-receive [`UspReceiver`].
    pub fn bind_udp(
        config: ReceiverConfig,
        creds: &SessionCredentials,
        bind_addr: SocketAddr,
        peer_addr: SocketAddr,
        video_decoder: Option<Box<dyn HardwareVideoDecoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        let cipher = creds.derive_cipher(SessionRole::Responder)?;
        let mut udp_cfg = UdpTransportConfig::new(bind_addr, peer_addr);
        udp_cfg.poll_mode = config.poll_mode;
        udp_cfg.pool_capacity = config.pool_capacity;
        udp_cfg.tx_queue_capacity = udp_cfg.tx_queue_capacity.max(config.pool_capacity);
        udp_cfg.rx_queue_capacity = udp_cfg.rx_queue_capacity.max(config.pool_capacity);
        udp_cfg.pool_buf_size = config.max_symbol_bytes.max(LAN_JUMBO_MTU_BYTES);
        udp_cfg.mtu = MtuConfig::default();

        let udp = Arc::new(UdpMediaTransport::bind(udp_cfg, cipher)?);
        let local_addr = udp.local_addr();
        let transport: Arc<dyn MediaDatagramTransport> =
            Arc::clone(&udp) as Arc<dyn MediaDatagramTransport>;
        let mut receiver = Self::with_transport(config, transport, video_decoder)?;
        receiver.udp = Some(udp);
        receiver.local_addr = Some(local_addr);
        Ok(receiver)
    }

    /// Constructs a [`UspReceiver`] over any pre-bound [`MediaDatagramTransport`].
    #[allow(clippy::too_many_lines)]
    pub fn with_transport(
        config: ReceiverConfig,
        transport: Arc<dyn MediaDatagramTransport>,
        video_decoder: Option<Box<dyn HardwareVideoDecoder>>,
    ) -> StreamResult<Self> {
        config.validate()?;
        if config.mode == StreamMode::UltraLowLatencyVideo && video_decoder.is_none() {
            return Err(StreamError::MissingVideoDecoder);
        }

        let reassembler = FrameRingReassembler::new(ReassemblerConfig {
            slot_count: config.reassembler_slots,
            max_data_k: config.max_fec_data_k,
            max_parity_m: config.max_fec_parity_m,
            max_symbol_bytes: config.max_symbol_bytes,
        })?;

        let compositor = match config.mode {
            StreamMode::UltraLowLatencyVideo => None,
            StreamMode::SharpDesktop | StreamMode::HybridAdaptive => Some(Compositor::new(
                config.width,
                config.height,
                config.compositor_pixel_format,
            )?),
        };

        let mut cc_cfg = config.cc;
        let max_reorder = if cc_cfg.profile == LinkProfile::WanRelay {
            64
        } else {
            12
        };
        cc_cfg.loss_tracker.reorder_window = cc_cfg.loss_tracker.reorder_window.min(max_reorder);

        Ok(Self {
            slot_meta: vec![SlotMeta::default(); config.reassembler_slots],
            config,
            transport,
            udp: None,
            local_addr: None,
            reassembler,
            compositor,
            video_decoder,
            cc: UspCc::new(cc_cfg),
            vsync_pll: VsyncPll::new(config.vsync_pll),
            desktop: DesktopCommit::default(),
            open_progress: None,
            pending_hybrid: Vec::with_capacity(8),
            pending_blits_for_frame: 0,
            desktop_keyframe: false,
            pending_tiles_for_frame: 0,
            hybrid_desynced: false,
            last_desync_keyframe_req_us: 0,
            missing_block_nack: None,
            poll_control_budget: None,
            last_completed_media_was_video: false,
            ready_frames: VecDeque::with_capacity(16),
            pending_video_blocks: Vec::with_capacity(8),
            last_video_block_fid: None,
            pending_video_meta: VecDeque::with_capacity(8),
            compositor_has_base: false,
            compositor_sharp_valid: false,
            source_scale_x100: 100,
            min_resolution_frame_id: None,
            last_resolution_change: None,
            awaiting_resolution_keyframe: false,
            resolution_changes_applied: 0,
            last_pixel_resize: 0,
            hybrid_video_regions: Vec::with_capacity(8),
            hybrid_roi_tile_size: 64,
            hybrid_roi_mask: Vec::new(),
            hybrid_roi_mask_dims: (0, 0),
            hybrid_roi_active: false,
            pending_roi_batches: Vec::with_capacity(8),
            compositor_generation: 0,
            audio_pcm_codec: Pcm16AudioCodec,
            audio_adpcm_codec: ImaAdpcmAudioCodec::new(),
            audio_opus_codec: OpusAudioCodec::default(),
            audio_red_recovered: 0,
            audio_jitter: AudioJitterBuffer::new(AudioJitterConfig::default()),
            av_sync: AvSyncTracker::new(),
            audio_pcm_scratch: vec![0i16; MAX_AUDIO_PCM_LEN],
            fallback_cursor_cache: CursorCache::new(DEFAULT_CURSOR_CACHE_CAPACITY),
            fallback_cursor_state: CursorState::default(),
            cursor_pixels_scratch: Vec::with_capacity(4096),
            pending_cursor_fid: None,
            pending_cursor_data_k: 0,
            pending_cursor_received: 0,
            pending_cursor_chunks: Vec::new(),
            pending_cursor_assembled: Vec::with_capacity(4096),
            last_feedback_sent_us: 0,
            packets_since_feedback: 0,
            last_echo_capture_ts_us: 0,
            deferred_urgent_seqs: [(0, 0); 256],
            deferred_urgent_len: 0,
            last_acked_highest_seq: None,
            pending_sack_checkpoints: [(0, 0); 16],
            pending_sack_head: 0,
            pending_sack_len: 0,
            last_ltr_frame_id: None,
            last_ltr_slot_id: 0xFF,
            fec_recovered_pending: false,
            unrecoverable_pending: false,
            keyframe_requested_pending: false,
            video_recovery_since: None,
            feedback_seq: 0,
            feedback_frame_id: 0,
            vblank_seq: 0,
            shutdown_called: false,
            rx_batch: Vec::with_capacity(64),
            frame_scratch: Vec::with_capacity(262_144),
            deferred_video_surface: None,
            video_sync_scratch: Vec::new(),
            packets_received: 0,
            frames_completed: 0,
            hybrid_frames_applied: 0,
            video_frames_decoded: 0,
            video_multi_block_frames_reassembled: 0,
            audio_frames_received: 0,
            cursor_updates_received: 0,
            feedback_acks_sent: 0,
            control_syncs_sent: 0,
            nack_requests_sent: 0,
        })
    }

    /// Returns the bound UDP socket address when created via [`Self::bind_udp`].
    #[inline]
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Updates the remote sender UDP socket address when backed by `UdpMediaTransport`.
    pub fn set_peer_addr(&self, addr: SocketAddr) {
        if let Some(udp) = self.udp.as_ref() {
            udp.set_peer_addr(addr);
        }
    }

    /// Returns a reference to the underlying datagram transport.
    #[inline]
    pub fn transport(&self) -> &Arc<dyn MediaDatagramTransport> {
        &self.transport
    }

    /// Returns a read-only reference to the persistent 4:4:4 desktop [`Compositor`] when active.
    #[inline]
    pub const fn compositor(&self) -> Option<&Compositor> {
        self.compositor.as_ref()
    }

    /// Returns a mutable reference to the persistent 4:4:4 desktop [`Compositor`] when active.
    #[inline]
    pub fn compositor_mut(&mut self) -> Option<&mut Compositor> {
        self.compositor.as_mut()
    }

    /// Returns the active negotiated/adapted framebuffer `(width, height)` in pixels.
    #[inline]
    pub const fn resolution(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// Returns the active source display DPI scale factor (e.g. `1.0`, `1.5`, `2.0`).
    #[inline]
    pub fn source_scale_factor(&self) -> f32 {
        f32::from(self.source_scale_x100) / 100.0
    }

    /// Returns the currently active hybrid video ROI rectangles advertised by the sender.
    #[inline]
    pub fn hybrid_video_regions(&self) -> &[HybridRect] {
        &self.hybrid_video_regions
    }

    /// Monotonically incremented whenever the persistent CPU `Compositor` framebuffer is mutated
    /// (desktop commit, deferred video flush, or resize) so presentation scratch buffers never
    /// reuse stale sharp-layer pixels.
    #[inline]
    pub const fn compositor_generation(&self) -> u64 {
        self.compositor_generation
    }

    /// Returns `(mask, cols, rows, tile_size)` for GPU/CPU region-level hybrid compositing
    /// (`0` = bit-exact 4:4:4 `Compositor` tile, `1` = hardware decoded video tile) when a valid
    /// compositor base exists and active video regions cover a strict subset of the display.
    #[inline]
    pub fn hybrid_roi_mask(&self) -> Option<(&[u8], u32, u32, u32)> {
        if !self.compositor_sharp_valid || !self.hybrid_roi_active || self.compositor.is_none() {
            return None;
        }
        let (cols, rows) = self.hybrid_roi_mask_dims;
        let expected = (cols as usize).saturating_mul(rows as usize);
        if expected == 0 || self.hybrid_roi_mask.len() != expected {
            return None;
        }
        Some((&self.hybrid_roi_mask, cols, rows, self.hybrid_roi_tile_size))
    }

    /// Counts actual mid-stream changes to pixel dimensions or source DPI.
    #[inline]
    pub const fn resolution_changes_applied(&self) -> u64 {
        self.resolution_changes_applied
    }

    /// Whether a previously displayed frame can be presented again at the
    /// current DPI. Pass its snapshot of [`Self::resolution_changes_applied`].
    /// Even a round trip to the original size invalidates the old pixels.
    #[inline]
    pub const fn can_reuse_pixels(&self, revision: u64) -> bool {
        revision >= self.last_pixel_resize && revision <= self.resolution_changes_applied
    }

    /// Explicitly reconfigures the receiver for a new source resolution / DPI scale factor,
    /// resizing `compositor`, clearing stale pre-resize buffers, and awaiting a clean keyframe.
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
        let scale_x100 = match scale_factor {
            Some(s) if s.is_finite() && s > 0.0 => (s.clamp(0.5, 4.0) * 100.0).round() as u16,
            _ => 0,
        };
        let dims_changed = width != self.config.width || height != self.config.height;
        let scale_changed = scale_x100 > 0 && scale_x100 != self.source_scale_x100;
        if !dims_changed && !scale_changed {
            return Ok(false);
        }
        let effective_fid = self.desktop.next.unwrap_or(0);
        self.apply_resolution_change(width, height, scale_x100, effective_fid, None)?;
        Ok(true)
    }

    /// Returns a read-only reference to the receiver's `UspCc` controller.
    #[inline]
    pub const fn cc(&self) -> &UspCc {
        &self.cc
    }

    /// Returns the formatted `Debug` description of the attached hardware video decoder, if any.
    pub fn video_decoder_debug(&self) -> Option<String> {
        self.video_decoder.as_ref().map(|d| format!("{d:?}"))
    }

    /// Returns a read-only reference to the receiver's adaptive [`AudioJitterBuffer`].
    #[inline]
    pub const fn audio_jitter(&self) -> &AudioJitterBuffer {
        &self.audio_jitter
    }

    /// Returns a mutable reference to the receiver's adaptive [`AudioJitterBuffer`].
    #[inline]
    pub fn audio_jitter_mut(&mut self) -> &mut AudioJitterBuffer {
        &mut self.audio_jitter
    }

    /// Returns a read-only reference to the receiver's [`AvSyncTracker`].
    #[inline]
    pub const fn av_sync(&self) -> &AvSyncTracker {
        &self.av_sync
    }

    /// Returns the active hardware cursor state (works in both Desktop/Hybrid and Video modes).
    #[inline]
    pub fn cursor_state(&self) -> CursorState {
        self.compositor
            .as_ref()
            .map_or(self.fallback_cursor_state, Compositor::cursor_state)
    }

    /// Returns read-only access to the receiver's LRU cursor shape cache.
    #[inline]
    pub fn cursor_cache(&self) -> &CursorCache {
        self.compositor
            .as_ref()
            .map_or(&self.fallback_cursor_cache, Compositor::cursor_cache)
    }

    /// Polls the transport up to `timeout` until the next complete desktop or video frame is
    /// ready (running 0-RTT Cauchy RS FEC recovery and emitting `FeedbackAck` packets automatically).
    pub fn poll_frame(&mut self, timeout: Duration) -> StreamResult<Option<ReceivedFrame>> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        if let Some(frame) = self.ready_frames.pop_front() {
            return Ok(Some(frame));
        }

        self.poll_control_budget = Some((Instant::now() + HYBRID_NACK_SEND_BUDGET, false));
        let res = self.poll_frame_inner(timeout);
        self.poll_control_budget = None;
        res
    }

    #[inline]
    fn refresh_poll_control_deadline(&mut self) {
        if let Some((dl, exhausted)) = &mut self.poll_control_budget
            && !*exhausted
        {
            *dl = Instant::now() + HYBRID_NACK_SEND_BUDGET;
        }
    }

    fn poll_frame_inner(&mut self, timeout: Duration) -> StreamResult<Option<ReceivedFrame>> {
        let deadline = Instant::now() + timeout;
        loop {
            self.refresh_poll_control_deadline();
            self.drain_available_packets()?;
            if self.poll_pending_video_decoder_output()? > 0 {
                self.drain_ready_hybrid_frames();
            }
            self.flush_stale_hybrid_if_needed();
            self.maybe_send_hybrid_nacks();
            if let Some(frame) = self.ready_frames.pop_front() {
                return Ok(Some(frame));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }

            let wait = remaining.min(Duration::from_millis(2));
            let received = self.transport.recv_packet_timeout(wait)?;
            self.refresh_poll_control_deadline();
            if let Some(pkt) = received {
                self.process_received_packet(&pkt)?;
                self.drain_available_packets()?;
            }
            if self.poll_pending_video_decoder_output()? > 0 {
                self.drain_ready_hybrid_frames();
            }
            self.flush_stale_hybrid_if_needed();
            self.maybe_send_hybrid_nacks();
            self.maybe_send_periodic_feedback(false)?;
            if let Some(frame) = self.ready_frames.pop_front() {
                return Ok(Some(frame));
            }
        }
    }

    /// Sends a control/feedback packet using the active per-`poll_frame` bounded budget when
    /// polling (returning `Ok(false)` on transient `QueueFull`/`PoolExhausted` while keeping all
    /// pending feedback flags intact) or the standard blocking send outside `poll_frame`.
    fn send_poll_control_packet(
        &mut self,
        hdr: &PacketHeader,
        payload: &[u8],
    ) -> StreamResult<bool> {
        if let Some((deadline, exhausted)) = self.poll_control_budget {
            if exhausted {
                return Ok(false);
            }
            match send_usp_packet_until(self.transport.as_ref(), hdr, payload, deadline) {
                Ok(()) => Ok(true),
                Err(StreamError::Transport(
                    unbezel_stream_transport::TransportError::QueueFull
                    | unbezel_stream_transport::TransportError::PoolExhausted,
                )) => {
                    self.poll_control_budget = Some((deadline, true));
                    Ok(false)
                }
                Err(err) => Err(err),
            }
        } else {
            send_usp_packet(self.transport.as_ref(), hdr, payload)?;
            Ok(true)
        }
    }

    /// Updates the receiver's `VsyncPll` nominal display refresh period from a live hardware
    /// display clock measurement (e.g. macOS `CVDisplayLink` `videoRefreshPeriod`), rebuilding
    /// the PI loop gains when the measured refresh period changes meaningfully.
    pub fn set_vsync_nominal_period_us(&mut self, period_us: f64) {
        if !period_us.is_finite() || !(2_000.0..=100_000.0).contains(&period_us) {
            return;
        }
        if (self.config.vsync_pll.nominal_period_us - period_us).abs() > 25.0 {
            self.config.vsync_pll.nominal_period_us = period_us;
            self.vsync_pll = VsyncPll::new(self.config.vsync_pll);
        }
    }

    /// Records a local display `VBlank` observation, updates the receiver [`VsyncPll`], and
    /// transmits a 16-byte `ControlSync::VsyncPhase` packet back to the sender.
    pub fn report_vblank(
        &mut self,
        decode_done_ts_us: u64,
        vblank_ts_us: u64,
    ) -> StreamResult<VsyncPllSnapshot> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        let snap = self.vsync_pll.update(VsyncPllSample {
            decode_done_ts_us,
            vblank_ts_us,
        });
        let vseq = self.vblank_seq;
        self.vblank_seq = self.vblank_seq.wrapping_add(1);

        let sync = ControlSync::VsyncPhase {
            phase_error_us: snap.phase_error_us.round() as i32,
            refresh_interval_us: self.config.vsync_pll.nominal_period_us.round().max(1.0) as u32,
            vblank_seq: vseq,
        };
        let mut payload = [0u8; CONTROL_SYNC_LEN];
        encode_control_sync_into(&sync, &mut payload)?;
        let seq = self.next_feedback_seq();
        let fid = self.next_feedback_frame_id();
        let hdr = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::EMPTY,
            self.config.stream_id,
            0,
            0,
            CodecMode::RawControl,
            seq,
            fid,
            0,
            1,
            0,
            monotonic_now_us() as u32,
        );
        send_usp_packet(self.transport.as_ref(), &hdr, &payload)?;
        self.control_syncs_sent += 1;
        Ok(snap)
    }

    /// Explicitly transmits a 28-byte `FeedbackAck` packet reflecting current SACK, OWD, and LTR state.
    pub fn send_feedback_ack(&mut self) -> StreamResult<()> {
        if self.shutdown_called {
            return Err(StreamError::Shutdown);
        }
        self.emit_feedback_ack(monotonic_now_us())
    }

    /// Cumulative `ControlSync::Nack` selective retransmit request packets sent by this receiver.
    #[inline]
    pub const fn nack_requests_sent(&self) -> u64 {
        self.nack_requests_sent
    }

    /// Returns live receiver telemetry counters, CC snapshot, reassembler stats, and transport stats.
    pub fn stats(&self) -> ReceiverStats {
        let pll = self.vsync_pll.snapshot();
        let audio_stats = self.audio_jitter.stats();
        let av_sync_snap = self.av_sync.snapshot();
        ReceiverStats {
            packets_received: self.packets_received,
            frames_completed: self.frames_completed,
            hybrid_frames_applied: self.hybrid_frames_applied,
            video_frames_decoded: self.video_frames_decoded,
            video_multi_block_frames_reassembled: self.video_multi_block_frames_reassembled,
            audio_frames_received: self.audio_frames_received,
            audio_plc_frames: audio_stats.plc_frames,
            cursor_updates_received: self.cursor_updates_received,
            av_sync_skew_us: av_sync_snap.smoothed_skew_us,
            av_sync_max_abs_skew_us: av_sync_snap.max_abs_skew_us,
            feedback_acks_sent: self.feedback_acks_sent,
            control_syncs_sent: self.control_syncs_sent,
            vsync_locked: pll.locked,
            vsync_phase_error_us: pll.phase_error_us,
            cc: self.cc.snapshot(),
            reassembler: *self.reassembler.stats(),
            transport: self.transport.telemetry(),
        }
    }

    /// Cleanly shuts down the underlying UDP/QUIC transport and hardware video decoder.
    pub fn shutdown(&mut self) {
        if self.shutdown_called {
            return;
        }
        self.shutdown_called = true;
        self.pending_video_meta.clear();
        if let Some(dec) = self.video_decoder.as_mut() {
            let _ = dec.flush();
        }
        self.transport.shutdown();
    }

    /// Shuts down the transport, flushes the hardware video decoder, and returns it for warm
    /// reuse by subsequent stream sessions (avoiding cold D3D11/MF/VideoToolbox setup latency).
    pub fn into_decoder(mut self) -> Option<Box<dyn HardwareVideoDecoder>> {
        self.shutdown();
        self.video_decoder.take()
    }

    fn drain_available_packets(&mut self) -> StreamResult<()> {
        let mut batch = std::mem::take(&mut self.rx_batch);
        // Drain up to 4 batches (256 packets) so >64-packet bursts are ingested completely before
        // evaluating selective NACK gaps (preventing false tail-gap triggers mid-burst).
        for _ in 0..4 {
            batch.clear();
            let count = self.transport.try_recv_batch(&mut batch, 64)?;
            if count == 0 {
                break;
            }
            for pkt in batch.drain(..) {
                self.process_received_packet(&pkt)?;
            }
            if count < 64 {
                break;
            }
        }
        self.rx_batch = batch;
        Ok(())
    }

    fn process_received_packet(&mut self, pkt: &ReceivedPacket) -> StreamResult<()> {
        let bytes = pkt.buf.as_slice();
        let Ok(hdr) = decode_header(bytes) else {
            return Ok(());
        };
        if hdr.stream_id != self.config.stream_id {
            return Ok(());
        }
        let payload = &bytes[HEADER_LEN..];
        let rx_ts_us = monotonic_now_us();

        match hdr.packet_type {
            PacketType::VideoSlice
            | PacketType::FecParity
            | PacketType::BlitOp
            | PacketType::DamageTile => {
                self.packets_received += 1;
                self.packets_since_feedback = self.packets_since_feedback.saturating_add(1);
                let meta = PacketMeta::from(&hdr);
                let is_hybrid_retransmit =
                    matches!(hdr.packet_type, PacketType::BlitOp | PacketType::DamageTile)
                        && hdr.flags.contains(PacketFlags::RETRANSMIT_HINT);
                let can_preempt_bulk = classify_usp_packet_priority(bytes) != TxPriority::Bulk;
                if can_preempt_bulk {
                    // `BlitOp` and small single-packet interactive `DamageTile` can overtake
                    // queued bulk video frames just like urgent audio/cursor packets: defer
                    // sequence advancement if `seq` jumped ahead of unseen bulk packets while
                    // still applying visual updates immediately below.
                    let admitted_now = self.record_urgent_packet_seq(hdr.packet_seq, rx_ts_us);
                    if !is_hybrid_retransmit && admitted_now {
                        self.last_echo_capture_ts_us = hdr.capture_ts_us;
                        self.cc
                            .on_packet_timing_and_rate(meta, rx_ts_us, payload.len());
                    }
                } else {
                    // Replay any earlier parked urgent/interactive packets strictly preceding
                    // `hdr.packet_seq` in ascending order BEFORE advancing `highest_seq` so a
                    // real missing packet on an idle desktop never turns 100 parked packets into
                    // fabricated losses when video resumes.
                    self.replay_deferred_seqs_before(hdr.packet_seq, rx_ts_us);
                    if is_hybrid_retransmit {
                        // Record the fresh `packet_seq` in the SACK loss tracker without letting an
                        // older `capture_ts_us` (1+ RTT old) skew OWD queuing delay or Kalman gradient.
                        self.cc.loss_tracker_mut().on_packet_seq(hdr.packet_seq);
                    } else {
                        self.last_echo_capture_ts_us = hdr.capture_ts_us;
                        self.cc.on_packet_received(meta, rx_ts_us, payload.len());
                    }
                    self.flush_deferred_urgent_seqs(rx_ts_us);
                }

                let idx = meta.frame_id_u24() as usize & (self.slot_meta.len() - 1);
                let continuing = self.reassembler.slot_frame_id(idx) == Some(meta.frame_id_u24());
                let event = self.reassembler.ingest_packet(meta, payload, rx_ts_us)?;
                // Drain the whole retired range before reusing any codec metadata.
                let loss_feedback = self.handle_evicted_incomplete();

                // Only update slot metadata on newly accepted packets (`Buffered`, `SliceReady`,
                // `FrameReady`) — never on `IgnoredStale` or `Duplicate` — so a stale packet from
                // `F - slot_count` can never clobber active frame `F`'s metadata.
                if matches!(
                    event,
                    IngestEvent::Buffered { .. }
                        | IngestEvent::SliceReady(_)
                        | IngestEvent::FrameReady(_)
                ) {
                    self.record_slot_meta(meta.frame_id_u24(), &hdr, continuing);
                    if matches!(
                        hdr.codec_mode,
                        CodecMode::BlitOps | CodecMode::YCoCgRLossless
                    ) {
                        self.slot_meta[idx].partial_since =
                            (!matches!(event, IngestEvent::FrameReady(_))).then(Instant::now);
                    }
                }

                if let IngestEvent::FrameReady(completed) = event {
                    self.on_frame_completed(completed)?;
                } else if loss_feedback || self.packets_since_feedback >= 32 {
                    // Emit intermediate SACK before > 32 packets accumulate so the 64-bit
                    // FeedbackAck SACK window always overlaps the prior ACK on large keyframes.
                    self.maybe_send_periodic_feedback(true)?;
                }
            }
            PacketType::ControlSync => {
                self.handle_control_sync_packet(&hdr, payload, rx_ts_us)?;
            }
            PacketType::AudioFrame => {
                self.packets_received += 1;
                let _ = self.record_urgent_packet_seq(hdr.packet_seq, rx_ts_us);
                self.handle_audio_packet(payload, rx_ts_us);
            }
            PacketType::CursorShape => {
                self.packets_received += 1;
                let _ = self.record_urgent_packet_seq(hdr.packet_seq, rx_ts_us);
                self.handle_cursor_packet(&hdr, payload, rx_ts_us);
            }
            PacketType::FeedbackAck => {}
        }
        Ok(())
    }

    fn handle_control_sync_packet(
        &mut self,
        hdr: &PacketHeader,
        payload: &[u8],
        rx_ts_us: u64,
    ) -> StreamResult<()> {
        match decode_control_sync(payload) {
            Ok(ControlSync::MtuProbe {
                probe_id,
                probe_mtu,
                ..
            }) => {
                let reply = ControlSync::MtuProbeReply {
                    probe_id,
                    acked_mtu: probe_mtu,
                    rx_ts_us: rx_ts_us as u32,
                };
                let mut reply_buf = [0u8; CONTROL_SYNC_LEN];
                encode_control_sync_into(&reply, &mut reply_buf)?;
                let seq = self.next_feedback_seq();
                let fid = self.next_feedback_frame_id();
                let reply_hdr = PacketHeader::new(
                    PacketType::ControlSync,
                    PacketFlags::EMPTY,
                    self.config.stream_id,
                    0,
                    0,
                    CodecMode::RawControl,
                    seq,
                    fid,
                    0,
                    1,
                    0,
                    rx_ts_us as u32,
                );
                if self.send_poll_control_packet(&reply_hdr, &reply_buf)? {
                    self.control_syncs_sent += 1;
                }
            }
            Ok(ControlSync::ResolutionChange {
                width,
                height,
                scale_factor_x100,
                effective_frame_id,
            }) => {
                self.packets_received += 1;
                // ResolutionChange must be SACKed immediately to satisfy ResolutionRetry
                // convergence even on an idle desktop with prior dropped retries.
                self.replay_deferred_seqs_before(hdr.packet_seq, rx_ts_us);
                self.cc.loss_tracker_mut().on_packet_seq(hdr.packet_seq);
                self.flush_deferred_urgent_seqs(rx_ts_us);
                self.apply_resolution_change(
                    u32::from(width),
                    u32::from(height),
                    scale_factor_x100,
                    effective_frame_id,
                    Some(hdr.packet_seq),
                )?;
                // An idle desktop may have no following media to elicit a SACK.
                self.maybe_send_periodic_feedback(true)?;
            }
            Ok(ControlSync::VideoRegionRect {
                reset_regions,
                clear_all,
                x,
                y,
                width,
                height,
                tile_size,
                effective_frame_id,
                region_count,
            }) => {
                self.packets_received += 1;
                let _ = self.record_urgent_packet_seq(hdr.packet_seq, rx_ts_us);
                self.stage_video_region_rect(
                    effective_frame_id,
                    reset_regions,
                    clear_all,
                    x,
                    y,
                    width,
                    height,
                    tile_size,
                    region_count,
                );
            }
            _ => {}
        }
        Ok(())
    }

    // Request at most one immediate loss report per jump. Process the
    // incoming symbol before a feedback I/O error can return to the caller.
    fn handle_evicted_incomplete(&mut self) -> bool {
        let mut lost_desktop = false;
        let mut lost_video = false;
        while let Some(fid) = self.reassembler.take_last_evicted_incomplete() {
            let idx = fid as usize & (self.slot_meta.len() - 1);
            let slot = std::mem::take(&mut self.slot_meta[idx]);
            if self.desktop.stale(fid) {
                continue;
            }
            if matches!(
                slot.codec_mode,
                CodecMode::BlitOps | CodecMode::YCoCgRLossless
            ) {
                lost_desktop = true;
            } else {
                lost_video = true;
            }
        }
        if lost_video {
            self.request_video_recovery();
        }
        if lost_desktop {
            self.mark_hybrid_desynced();
        }
        lost_video && !lost_desktop
    }

    fn decode_audio_payload_into_scratch(
        &mut self,
        codec_tag: AudioCodecTag,
        encoded: &[u8],
        channels: u8,
        frame_samples: usize,
    ) -> StreamResult<usize> {
        match codec_tag {
            AudioCodecTag::Pcm16 => self.audio_pcm_codec.decode_into(
                encoded,
                channels,
                frame_samples,
                &mut self.audio_pcm_scratch,
            ),
            AudioCodecTag::ImaAdpcm => self.audio_adpcm_codec.decode_into(
                encoded,
                channels,
                frame_samples,
                &mut self.audio_pcm_scratch,
            ),
            AudioCodecTag::Opus => self.audio_opus_codec.decode_into(
                encoded,
                channels,
                frame_samples,
                &mut self.audio_pcm_scratch,
            ),
        }
    }

    /// Number of dropped audio frames recovered in 0-RTT via embedded Audio RED payloads.
    #[inline]
    pub const fn audio_red_recovered(&self) -> u64 {
        self.audio_red_recovered
    }

    fn handle_audio_packet(&mut self, payload: &[u8], rx_ts_us: u64) {
        let Ok(audio_hdr) = decode_audio_header(payload) else {
            return;
        };
        let Ok(codec_tag) = audio_hdr.codec() else {
            return;
        };
        let encoded = &payload[AUDIO_FRAME_HDR_LEN..];

        let primary_slice = if (audio_hdr.flags & AUDIO_FLAG_HAS_RED) != 0 {
            let Ok((primary_len, prev_len, prev_samples)) = decode_audio_red_subhdr(encoded) else {
                return;
            };
            let primary_len = usize::from(primary_len);
            let prev_len = usize::from(prev_len);
            let total_needed = AUDIO_RED_SUBHDR_LEN
                .saturating_add(primary_len)
                .saturating_add(prev_len);
            if total_needed > encoded.len() {
                return;
            }
            let primary = &encoded[AUDIO_RED_SUBHDR_LEN..AUDIO_RED_SUBHDR_LEN + primary_len];
            let prev_bytes = &encoded
                [AUDIO_RED_SUBHDR_LEN + primary_len..AUDIO_RED_SUBHDR_LEN + primary_len + prev_len];

            // Decode the redundant previous frame FIRST when (seq - 1) was dropped so stateful
            // codecs (e.g. Opus MDCT overlap-add) advance smoothly N-2 -> N-1 -> N!
            let prev_seq = audio_hdr.seq.wrapping_sub(1);
            if prev_len > 0
                && prev_samples > 0
                && usize::from(prev_samples) <= MAX_AUDIO_FRAME_SAMPLES
                && self.audio_jitter.needs_seq(prev_seq)
                && let Ok(prev_written) = self.decode_audio_payload_into_scratch(
                    codec_tag,
                    prev_bytes,
                    audio_hdr.channels,
                    usize::from(prev_samples),
                )
            {
                let khz = u32::from(audio_hdr.sample_rate_khz.max(1));
                let prev_dur_us = (u32::from(prev_samples).saturating_mul(1_000)) / khz;
                let prev_hdr = AudioFrameHeader::new(
                    codec_tag,
                    audio_hdr.channels,
                    audio_hdr.sample_rate_khz,
                    prev_samples,
                    AUDIO_FLAG_NONE,
                    prev_seq,
                    audio_hdr.capture_ts_us.wrapping_sub(prev_dur_us),
                );
                if self
                    .audio_jitter
                    .push_frame(prev_hdr, &self.audio_pcm_scratch[..prev_written], rx_ts_us)
                    .is_ok()
                {
                    self.audio_red_recovered = self.audio_red_recovered.saturating_add(1);
                }
            }
            primary
        } else {
            encoded
        };

        let frame_samples = usize::from(audio_hdr.frame_samples);
        let Ok(samples_written) = self.decode_audio_payload_into_scratch(
            codec_tag,
            primary_slice,
            audio_hdr.channels,
            frame_samples,
        ) else {
            return;
        };

        self.audio_frames_received += 1;
        self.av_sync.record_audio(audio_hdr.capture_ts_us, rx_ts_us);
        let _ = self.audio_jitter.push_frame(
            audio_hdr,
            &self.audio_pcm_scratch[..samples_written],
            rx_ts_us,
        );

        while let Some(meta) = self.audio_jitter.pop_next_into(&mut self.audio_pcm_scratch) {
            self.ready_frames.push_back(ReceivedFrame::Audio {
                seq: meta.seq,
                capture_ts_us: meta.capture_ts_us,
                recv_ts_us: meta.recv_ts_us,
                channels: meta.channels,
                sample_rate_hz: meta.sample_rate_hz,
                frame_samples: meta.frame_samples,
                is_plc: meta.is_plc,
                pcm: self.audio_pcm_scratch[..meta.samples_written].to_vec(),
            });
        }
    }

    fn handle_cursor_packet(&mut self, hdr: &PacketHeader, payload: &[u8], rx_ts_us: u64) {
        if hdr.data_k <= 1 {
            self.apply_decoded_cursor_payload(payload, hdr.capture_ts_us, rx_ts_us);
            return;
        }

        // Multi-fragment cursor shape (only for huge incompressible cursors exceeding 1 MTU).
        let data_k = usize::from(hdr.data_k);
        let sym_idx = usize::from(hdr.sym_idx);
        if sym_idx >= data_k {
            return;
        }
        if self.pending_cursor_fid != Some(hdr.frame_id)
            || usize::from(self.pending_cursor_data_k) != data_k
        {
            self.pending_cursor_fid = Some(hdr.frame_id);
            self.pending_cursor_data_k = hdr.data_k;
            self.pending_cursor_received = 0;
            self.pending_cursor_chunks.clear();
            self.pending_cursor_chunks.resize(data_k, None);
        }
        if self.pending_cursor_chunks[sym_idx].is_none() {
            self.pending_cursor_chunks[sym_idx] = Some(payload.to_vec());
            self.pending_cursor_received = self.pending_cursor_received.saturating_add(1);
        }
        if usize::from(self.pending_cursor_received) == data_k {
            self.pending_cursor_assembled.clear();
            for chunk in self.pending_cursor_chunks.iter().flatten() {
                self.pending_cursor_assembled.extend_from_slice(chunk);
            }
            self.pending_cursor_fid = None;
            self.pending_cursor_received = 0;
            self.pending_cursor_chunks.clear();
            let assembled = std::mem::take(&mut self.pending_cursor_assembled);
            self.apply_decoded_cursor_payload(&assembled, hdr.capture_ts_us, rx_ts_us);
            self.pending_cursor_assembled = assembled;
        }
    }

    fn apply_decoded_cursor_payload(&mut self, payload: &[u8], capture_ts_us: u32, rx_ts_us: u64) {
        let Ok(pkt) = decode_cursor_packet(payload) else {
            return;
        };
        match pkt {
            CursorPacket::Move {
                x,
                y,
                visible,
                shape_id,
            } => self.apply_cursor_move(x, y, visible, shape_id, capture_ts_us, rx_ts_us),
            CursorPacket::Shape {
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                compressed_bgra,
            } => self.apply_cursor_shape(
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                compressed_bgra,
                capture_ts_us,
                rx_ts_us,
            ),
        }
    }

    fn apply_cursor_move(
        &mut self,
        x: i16,
        y: i16,
        visible: bool,
        shape_id: u64,
        capture_ts_us: u32,
        rx_ts_us: u64,
    ) {
        let xi = i32::from(x);
        let yi = i32::from(y);
        if let Some(comp) = self.compositor.as_mut() {
            if shape_id != 0 && comp.cursor_cache().contains(shape_id) {
                let _ = comp.update_cursor(CursorUpdate::SelectCached {
                    shape_id,
                    x: xi,
                    y: yi,
                    visible,
                });
            } else {
                let _ = comp.update_cursor(CursorUpdate::Move {
                    x: xi,
                    y: yi,
                    visible,
                });
            }
        } else {
            self.fallback_cursor_state.x = xi;
            self.fallback_cursor_state.y = yi;
            self.fallback_cursor_state.visible = visible;
            if shape_id != 0 && self.fallback_cursor_cache.get(shape_id).is_some() {
                self.fallback_cursor_state.active_shape_id = Some(shape_id);
            }
        }
        self.cursor_updates_received += 1;
        self.ready_frames.push_back(ReceivedFrame::Cursor {
            capture_ts_us,
            recv_ts_us: rx_ts_us,
            x: xi,
            y: yi,
            visible,
            shape_id,
            shape: None,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_cursor_shape(
        &mut self,
        shape_id: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        compressed_bgra: &[u8],
        capture_ts_us: u32,
        rx_ts_us: u64,
    ) {
        if decompress_cursor_bgra_into(
            compressed_bgra,
            width,
            height,
            &mut self.cursor_pixels_scratch,
        )
        .is_err()
        {
            return;
        }
        let shape = CursorShape {
            shape_id,
            width,
            height,
            hotspot_x,
            hotspot_y,
            pixels: self.cursor_pixels_scratch.clone(),
        };
        let (x, y, visible) = if let Some(comp) = self.compositor.as_mut() {
            let cur = comp.cursor_state();
            let _ = comp.update_cursor(CursorUpdate::DefineAndSelect {
                shape: shape.clone(),
                x: cur.x,
                y: cur.y,
                visible: cur.visible,
            });
            (cur.x, cur.y, cur.visible)
        } else {
            self.fallback_cursor_cache.insert(shape.clone());
            self.fallback_cursor_state.active_shape_id = Some(shape_id);
            (
                self.fallback_cursor_state.x,
                self.fallback_cursor_state.y,
                self.fallback_cursor_state.visible,
            )
        };
        self.cursor_updates_received += 1;
        self.ready_frames.push_back(ReceivedFrame::Cursor {
            capture_ts_us,
            recv_ts_us: rx_ts_us,
            x,
            y,
            visible,
            shape_id,
            shape: Some(shape),
        });
    }

    fn record_slot_meta(&mut self, fid: u32, hdr: &PacketHeader, continuing: bool) {
        let slot_idx = (fid as usize) & (self.slot_meta.len() - 1);
        let slot = &mut self.slot_meta[slot_idx];
        let is_data_sym = hdr.packet_type != PacketType::FecParity && hdr.sym_idx < hdr.data_k;
        if continuing {
            debug_assert_eq!(slot.frame_id, fid);
            slot.is_keyframe |= hdr.flags.contains(PacketFlags::KEYFRAME);
            slot.is_ltr |= hdr.flags.contains(PacketFlags::LTR_CANDIDATE);
            slot.is_retransmit_hint |= hdr.flags.contains(PacketFlags::RETRANSMIT_HINT);
            slot.end_of_frame |= hdr.flags.contains(PacketFlags::END_OF_FRAME);
            slot.block_end_of_slice |= hdr.flags.contains(PacketFlags::END_OF_SLICE);
            slot.min_slice_id = slot.min_slice_id.min(hdr.slice_id);
            if hdr.packet_type != PacketType::FecParity {
                slot.codec_mode = hdr.codec_mode;
                slot.max_slice_id = slot.max_slice_id.max(hdr.slice_id);
            }
            if is_data_sym && usize::from(hdr.sym_idx) < 128 {
                let s = usize::from(hdr.sym_idx);
                slot.present_data_bits[s >> 6] |= 1u64 << (s & 63);
                slot.max_data_sym_seen = slot.max_data_sym_seen.max(hdr.sym_idx);
            }
        } else {
            let mut present_data_bits = [0u64; 2];
            let mut max_data_sym_seen = 0u8;
            if is_data_sym && usize::from(hdr.sym_idx) < 128 {
                let s = usize::from(hdr.sym_idx);
                present_data_bits[s >> 6] |= 1u64 << (s & 63);
                max_data_sym_seen = hdr.sym_idx;
            }
            // Codex m2: carry over unseen-block NACK accounting when a completely missing block
            // transitions to partial so its unified per-block budget (<= 2 rounds, <= 4 packets,
            // >= 3 ms pacing) is preserved without resetting.
            let (nacked_mask, nack_attempts, nack_packets_sent, last_nack_at) =
                if let Some((missing_fid, attempts, pkts_sent, last_at)) = self.missing_block_nack
                    && missing_fid == fid
                {
                    self.missing_block_nack = None;
                    ([u64::MAX, 0], attempts, pkts_sent, Some(last_at))
                } else {
                    ([0; 2], 0, 0, None)
                };
            *slot = SlotMeta {
                frame_id: fid,
                codec_mode: hdr.codec_mode,
                is_keyframe: hdr.flags.contains(PacketFlags::KEYFRAME),
                is_ltr: hdr.flags.contains(PacketFlags::LTR_CANDIDATE),
                is_retransmit_hint: hdr.flags.contains(PacketFlags::RETRANSMIT_HINT),
                end_of_frame: hdr.flags.contains(PacketFlags::END_OF_FRAME),
                block_end_of_slice: hdr.flags.contains(PacketFlags::END_OF_SLICE),
                min_slice_id: hdr.slice_id,
                max_slice_id: hdr.slice_id,
                slice_end_sym: [None; 16],
                partial_since: None,
                capture_ts_us: hdr.capture_ts_us,
                data_k: hdr.data_k,
                parity_m: hdr.parity_m,
                present_data_bits,
                max_data_sym_seen,
                nacked_mask,
                nack_attempts,
                nack_packets_sent,
                last_nack_at,
            };
        }
        if slot.frame_id == fid
            && hdr.packet_type != PacketType::FecParity
            && hdr.flags.contains(PacketFlags::END_OF_SLICE)
            && usize::from(hdr.slice_id) < 16
        {
            slot.slice_end_sym[usize::from(hdr.slice_id)] = Some(hdr.sym_idx);
        }
    }

    fn on_frame_completed(&mut self, completed: CompletedFrame) -> StreamResult<()> {
        self.frames_completed += 1;
        let sm = self.slot_meta[completed.slot_idx];
        if self.desktop.stale(completed.frame_id) {
            return Ok(());
        }
        if completed.recovered_symbols > 0 {
            self.fec_recovered_pending = true;
        }

        match sm.codec_mode {
            CodecMode::BlitOps | CodecMode::YCoCgRLossless => {
                self.last_completed_media_was_video = false;
                if self.missing_block_nack.is_some_and(|(fid, _, _, _)| {
                    fid == completed.frame_id || self.desktop.stale(fid)
                }) {
                    self.missing_block_nack = None;
                }
                let mut payload = Vec::new();
                if reconstruct_frame_payload(&self.reassembler, completed, &mut payload).is_err() {
                    self.mark_hybrid_desynced();
                    return Ok(());
                }
                self.enqueue_hybrid_frame(PendingHybridFrame {
                    frame_id: completed.frame_id,
                    codec_mode: sm.codec_mode,
                    is_keyframe: sm.is_keyframe,
                    end_of_frame: sm.end_of_frame,
                    capture_ts_us: completed.capture_ts_us,
                    complete_ts_us: completed.complete_rx_ts_us,
                    recovered_symbols: completed.recovered_symbols,
                    received_at: Instant::now(),
                    payload,
                })?;
            }
            CodecMode::Hevc | CodecMode::H264 | CodecMode::Av1 => {
                if let Some(min_fid) = self.min_resolution_frame_id
                    && frame_id_diff(completed.frame_id, min_fid) < 0
                {
                    return Ok(());
                }
                // Detect missing video frames within 1 RTT (without waiting for ring eviction!) in
                // both pure video mode and consecutive video bursts inside `HybridAdaptive`.
                let check_video_gap = self.config.mode == StreamMode::UltraLowLatencyVideo
                    || (self.config.mode == StreamMode::HybridAdaptive
                        && self.last_completed_media_was_video
                        && sm.min_slice_id == 0);
                if check_video_gap && let Some(prev_fid) = self.last_video_block_fid {
                    let gap = frame_id_diff(completed.frame_id, prev_fid);
                    if gap > 1 && !sm.is_keyframe && !sm.is_retransmit_hint {
                        self.request_video_recovery();
                    }
                }
                if self
                    .last_video_block_fid
                    .is_none_or(|prev_fid| frame_id_diff(completed.frame_id, prev_fid) > 0)
                {
                    self.last_video_block_fid = Some(completed.frame_id);
                }
                self.last_completed_media_was_video = true;
                self.decode_completed_video_frame(completed, sm)?;
                if !self.pending_hybrid.is_empty() && !self.hybrid_desynced {
                    self.drain_ready_hybrid_frames();
                }
            }
            CodecMode::Opus | CodecMode::RawControl => {}
        }

        // Send immediate FeedbackAck on every completed frame so sender CC/FEC/LTR stays tight!
        self.maybe_send_periodic_feedback(true)?;
        Ok(())
    }

    #[inline]
    fn hybrid_reorder_timeout(&self) -> Duration {
        if self.config.cc.profile == LinkProfile::WanRelay {
            Duration::from_millis(40)
        } else {
            Duration::from_millis(15)
        }
    }

    fn request_desync_keyframe_now(&mut self) {
        let now_us = monotonic_now_us();
        if self.last_desync_keyframe_req_us == 0
            || now_us.saturating_sub(self.last_desync_keyframe_req_us) >= 150_000
        {
            self.last_desync_keyframe_req_us = now_us;
            self.keyframe_requested_pending = true;
            let _ = self.maybe_send_periodic_feedback(true);
        }
    }

    fn clear_hybrid_roi(&mut self) {
        self.hybrid_video_regions.clear();
        self.hybrid_roi_active = false;
        self.hybrid_roi_mask.fill(0);
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_video_region_rect(
        &mut self,
        effective_frame_id: u32,
        reset_regions: bool,
        clear_all: bool,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        tile_size: u16,
        region_count: u8,
    ) {
        // Priority-0 `ControlSync::VideoRegionRect` packets routinely overtake bulk media packets.
        // Stage them by `effective_frame_id` instead of mutating live `hybrid_video_regions`
        // immediately, so an incoming ROI change never clobbers the active mask needed to flush
        // the previous deferred video frame into `compositor`.
        // A delayed reset belongs to the old frame too. Applying it here
        // would materialize and remove a newer frame's live ROI.
        if self.desktop.stale(effective_frame_id) {
            return;
        }
        let ts = u32::from(tile_size).clamp(16, 256);
        let (frame_w, frame_h) = self.resolution();
        let rect = if !clear_all && width > 0 && height > 0 && frame_w > 0 && frame_h > 0 {
            let rx = u32::from(x).min(frame_w);
            let ry = u32::from(y).min(frame_h);
            let rw = u32::from(width).min(frame_w.saturating_sub(rx));
            let rh = u32::from(height).min(frame_h.saturating_sub(ry));
            (rw > 0 && rh > 0).then_some(HybridRect {
                x: rx,
                y: ry,
                width: rw,
                height: rh,
            })
        } else {
            None
        };

        if let Some(batch) = self
            .pending_roi_batches
            .iter_mut()
            .find(|b| b.effective_frame_id == effective_frame_id)
        {
            batch.tile_size = ts;
            batch.region_count = region_count;
            if clear_all {
                batch.clear_all = true;
                batch.regions.clear();
            } else {
                if reset_regions {
                    batch.clear_all = false;
                    batch.regions.clear();
                }
                // Every region is sent twice.
                if let Some(r) = rect
                    && batch.regions.len() < 16
                    && !batch.regions.contains(&r)
                {
                    batch.regions.push(r);
                }
            }
            return;
        }

        if self.pending_roi_batches.len() >= 16 {
            // Evict the oldest staged batch by modular `frame_id`.
            let oldest_idx = self
                .pending_roi_batches
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    frame_id_diff(a.effective_frame_id, b.effective_frame_id).cmp(&0)
                })
                .map_or(0, |(i, _)| i);
            self.pending_roi_batches.swap_remove(oldest_idx);
        }
        let mut regions = Vec::with_capacity(4);
        if let Some(r) = rect {
            regions.push(r);
        }
        self.pending_roi_batches.push(PendingRoiBatch {
            effective_frame_id,
            clear_all,
            tile_size: ts,
            region_count,
            regions,
        });
    }

    fn take_pending_roi_batch(&mut self, frame_id: u32) -> Option<PendingRoiBatch> {
        let mut matched = None;
        let mut i = 0;
        while i < self.pending_roi_batches.len() {
            let cmp = frame_id_diff(self.pending_roi_batches[i].effective_frame_id, frame_id);
            match cmp.cmp(&0) {
                std::cmp::Ordering::Equal => {
                    matched = Some(self.pending_roi_batches.swap_remove(i));
                }
                std::cmp::Ordering::Less => {
                    self.pending_roi_batches.swap_remove(i);
                }
                std::cmp::Ordering::Greater => {
                    i += 1;
                }
            }
        }
        matched
    }

    fn prune_pending_roi_batches_up_to(&mut self, frame_id: u32) {
        self.pending_roi_batches
            .retain(|b| frame_id_diff(b.effective_frame_id, frame_id) > 0);
    }

    fn rebuild_hybrid_roi_mask(&mut self) {
        let (frame_w, frame_h) = self.resolution();
        let ts = self.hybrid_roi_tile_size.max(16);
        if frame_w == 0 || frame_h == 0 || self.hybrid_video_regions.is_empty() {
            self.hybrid_roi_active = false;
            return;
        }
        let cols = frame_w.div_ceil(ts);
        let rows = frame_h.div_ceil(ts);
        let total = (cols as usize).saturating_mul(rows as usize);
        if total == 0 {
            self.hybrid_roi_active = false;
            return;
        }
        if self.hybrid_roi_mask.len() == total {
            self.hybrid_roi_mask.fill(0);
        } else {
            self.hybrid_roi_mask.resize(total, 0);
        }
        self.hybrid_roi_mask_dims = (cols, rows);

        let mut video_tiles = 0usize;
        for rect in &self.hybrid_video_regions {
            let tx0 = (rect.x / ts).min(cols);
            let ty0 = (rect.y / ts).min(rows);
            let tx1 = rect.x.saturating_add(rect.width).div_ceil(ts).min(cols);
            let ty1 = rect.y.saturating_add(rect.height).div_ceil(ts).min(rows);
            for ty in ty0..ty1 {
                for tx in tx0..tx1 {
                    let idx = (ty as usize) * (cols as usize) + (tx as usize);
                    if self.hybrid_roi_mask[idx] == 0 {
                        self.hybrid_roi_mask[idx] = 1;
                        video_tiles += 1;
                    }
                }
            }
        }
        // Only activate partial ROI compositing when video covers a strict subset of tiles.
        self.hybrid_roi_active = video_tiles > 0 && video_tiles < total;
    }

    fn mark_hybrid_desynced(&mut self) {
        let was_desynced = self.hybrid_desynced;
        self.hybrid_desynced = true;
        self.compositor_sharp_valid = false;
        self.clear_hybrid_roi();
        self.pending_roi_batches.clear();
        self.abort_desktop();
        self.pending_hybrid.clear();
        for slot in &mut self.slot_meta {
            slot.partial_since = None;
        }
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.reset_tile_history();
        }
        if !was_desynced {
            self.last_desync_keyframe_req_us = 0;
        }
        self.request_desync_keyframe_now();
    }

    fn abort_desktop(&mut self) {
        if let Some(comp) = self.compositor.as_mut() {
            comp.abort_frame();
        }
        self.desktop.invalidate();
        self.open_progress = None;
        self.missing_block_nack = None;
        self.pending_blits_for_frame = 0;
        self.pending_tiles_for_frame = 0;
    }

    fn advance_hybrid_watermark_after_video(&mut self, video_end_fid: u32) {
        self.abort_desktop();
        self.desktop.decoded(video_end_fid, 0, true, true);
        self.pending_hybrid
            .retain(|f| !self.desktop.stale(f.frame_id));
    }

    fn note_post_resize_frame_applied(&mut self, applied_fid: u32) {
        if let Some(min_fid) = self.min_resolution_frame_id
            && frame_id_diff(applied_fid, min_fid) >= 0
        {
            self.min_resolution_frame_id = None;
        }
        // Idle time alone cannot advance the serial number space.
        if let Some((fid, _)) = self.last_resolution_change
            && frame_id_diff(applied_fid, fid) > RESOLUTION_HISTORY_FRAMES
        {
            self.last_resolution_change = None;
        }
    }

    fn discard_old_visual_frames(&mut self) {
        self.ready_frames.retain(|f| {
            !matches!(
                f,
                ReceivedFrame::Desktop { .. } | ReceivedFrame::Video { .. }
            )
        });
    }

    fn apply_resolution_change(
        &mut self,
        width: u32,
        height: u32,
        scale_factor_x100: u16,
        effective_frame_id: u32,
        packet_seq: Option<u16>,
    ) -> StreamResult<()> {
        let from_wire = packet_seq.is_some();
        let same_size = (width, height) == self.resolution();
        if let Some(seq) = packet_seq {
            if let Some((fid, previous)) = self.last_resolution_change {
                let order = frame_id_diff(effective_frame_id, fid);
                if order < 0
                    || (order == 0
                        && previous
                            .is_some_and(|prev| unbezel_stream_core::seq_diff(seq, prev) <= 0))
                {
                    return Ok(());
                }
            }
            if self.desktop.stale(effective_frame_id) {
                // A control can trail its first keyframe. Only a matching
                // size may supply missing DPI within the reorder horizon.
                if self.desktop.next.is_some_and(|next| {
                    frame_id_diff(next, effective_frame_id) > RESOLUTION_HISTORY_FRAMES + 1
                }) {
                    return Ok(());
                }
                if !same_size {
                    // A shrink may have fit inside the old canvas without
                    // triggering a tile error. Ask for a fresh size + keyframe.
                    self.mark_hybrid_desynced();
                    return Ok(());
                }
            }
            self.last_resolution_change = Some((effective_frame_id, Some(seq)));
        } else {
            self.min_resolution_frame_id = None;
            self.last_resolution_change = None;
        }

        let scale_changed = scale_factor_x100 > 0 && self.source_scale_x100 != scale_factor_x100;
        if scale_changed {
            self.source_scale_x100 = scale_factor_x100;
        }
        if same_size {
            self.resolution_changes_applied += u64::from(scale_changed);
            if from_wire && (self.hybrid_desynced || self.awaiting_resolution_keyframe) {
                if self
                    .min_resolution_frame_id
                    .is_none_or(|prev| frame_id_diff(effective_frame_id, prev) > 0)
                {
                    self.min_resolution_frame_id = Some(effective_frame_id);
                }
                if self
                    .desktop
                    .next
                    .is_none_or(|prev| frame_id_diff(effective_frame_id, prev) > 0)
                {
                    self.abort_desktop();
                    self.open_progress = Some(Instant::now());
                    self.desktop.next = Some(effective_frame_id);
                }
                self.pending_hybrid
                    .retain(|f| frame_id_diff(f.frame_id, effective_frame_id) >= 0);
            }
            return Ok(());
        }

        self.abort_desktop();
        self.discard_old_visual_frames();
        if let Some(comp) = self.compositor.as_mut() {
            comp.resize(width, height)?;
            self.compositor_generation = self.compositor_generation.wrapping_add(1);
        }
        self.config.width = width;
        self.config.height = height;
        self.resolution_changes_applied += 1;
        self.last_pixel_resize = self.resolution_changes_applied;

        if let Some(dec) = self.video_decoder.as_mut() {
            let _ = dec.flush();
        }
        self.pending_video_meta.clear();
        self.deferred_video_surface = None;
        self.last_ltr_frame_id = None;
        self.last_video_block_fid = None;
        self.compositor_has_base = false;
        self.compositor_sharp_valid = false;
        self.clear_hybrid_roi();
        self.pending_roi_batches.clear();
        self.awaiting_resolution_keyframe = true;
        self.open_progress = Some(Instant::now());
        self.hybrid_desynced = false;

        if from_wire {
            self.min_resolution_frame_id = Some(effective_frame_id);
            self.desktop.next = Some(effective_frame_id);
            self.pending_hybrid
                .retain(|f| frame_id_diff(f.frame_id, effective_frame_id) >= 0);
            self.pending_video_blocks
                .retain(|b| frame_id_diff(b.frame_id, effective_frame_id) >= 0);
            self.drain_ready_hybrid_frames();
        } else {
            self.pending_hybrid.clear();
            self.pending_video_blocks.clear();
        }
        Ok(())
    }

    fn enqueue_hybrid_frame(&mut self, frame: PendingHybridFrame) -> StreamResult<()> {
        if self.compositor.is_none() || self.desktop.stale(frame.frame_id) {
            return Ok(());
        }
        if !frame.is_keyframe && !self.pending_video_meta.is_empty() {
            self.poll_pending_video_decoder_output()?;
        }
        if self.desktop.stale(frame.frame_id) {
            return Ok(());
        }
        if !frame.is_keyframe
            && self
                .pending_video_blocks
                .iter()
                .any(|b| frame_id_diff(frame.frame_id, b.frame_id) > 0)
        {
            self.flush_deferred_video_to_compositor();
            self.pending_video_blocks.clear();
            self.mark_hybrid_desynced();
            return Ok(());
        }
        if frame.is_keyframe {
            // Start a new chain but keep reordered continuations beyond this key.
            self.pending_hybrid
                .retain(|f| frame_id_diff(f.frame_id, frame.frame_id) > 0);
        } else if self.desktop.open.is_none() && !self.desktop.base {
            if self.awaiting_resolution_keyframe && self.desktop.next == Some(frame.frame_id) {
                self.mark_hybrid_desynced();
                return Ok(());
            }
            // A tail may precede its keyframe. Keep it bounded and never present it alone.
            if self.pending_video_meta.is_empty() && self.video_decoder.is_some() {
                self.request_desync_keyframe_now();
            }
        }
        if !self
            .pending_hybrid
            .iter()
            .any(|f| f.frame_id == frame.frame_id)
        {
            self.pending_hybrid.push(frame);
            self.pending_hybrid
                .sort_by(|a, b| frame_id_diff(a.frame_id, b.frame_id).cmp(&0));
        }
        self.drain_ready_hybrid_frames();
        Ok(())
    }

    fn drain_ready_hybrid_frames(&mut self) {
        while let Some(first) = self.pending_hybrid.first() {
            match self
                .desktop
                .admit(first.frame_id, first.capture_ts_us, first.is_keyframe)
            {
                Admission::Stale => {
                    self.pending_hybrid.remove(0);
                }
                Admission::Broken => {
                    self.mark_hybrid_desynced();
                    break;
                }
                Admission::Wait => {
                    if self.pending_hybrid.len() >= 8
                        || self
                            .desktop
                            .next
                            .is_some_and(|next| frame_id_diff(first.frame_id, next) > 8)
                    {
                        self.mark_hybrid_desynced();
                    }
                    break;
                }
                admission => {
                    let item = self.pending_hybrid.remove(0);
                    self.apply_hybrid_payload(&item, admission);
                }
            }
        }
    }

    fn flush_stale_hybrid_if_needed(&mut self) {
        if self.compositor.is_none() {
            return;
        }
        let timeout = self.hybrid_reorder_timeout();
        let mut progress = self.open_progress;
        let mut expired = self
            .pending_hybrid
            .iter()
            .any(|p| p.received_at.elapsed() >= timeout);
        for slot in &self.slot_meta {
            if let Some(ts) = slot.partial_since
                && !self.desktop.stale(slot.frame_id)
            {
                if self.desktop.next == Some(slot.frame_id) {
                    progress = Some(ts);
                }
                expired |= ts.elapsed() >= timeout;
            }
        }
        if expired || progress.is_some_and(|t| t.elapsed() >= timeout) {
            self.mark_hybrid_desynced();
        } else if self.hybrid_desynced && self.desktop.open.is_none() {
            self.request_desync_keyframe_now();
        }
    }

    fn emit_nack(
        &mut self,
        frame_id: u32,
        base_sym_idx: u8,
        missing_mask: u64,
        deadline: Instant,
    ) -> StreamResult<()> {
        if missing_mask == 0 {
            return Ok(());
        }
        let sync = ControlSync::nack(frame_id, base_sym_idx, missing_mask);
        let mut payload = [0u8; CONTROL_SYNC_LEN];
        encode_control_sync_into(&sync, &mut payload)?;
        let seq = self.next_feedback_seq();
        let fid = self.next_feedback_frame_id();
        let hdr = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            self.config.stream_id,
            0,
            0,
            CodecMode::RawControl,
            seq,
            fid,
            0,
            1,
            0,
            monotonic_now_us() as u32,
        );
        send_usp_packet_until(self.transport.as_ref(), &hdr, &payload, deadline)?;
        self.control_syncs_sent += 1;
        self.nack_requests_sent += 1;
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn maybe_send_hybrid_nacks(&mut self) {
        if self.compositor.is_none() {
            return;
        }
        let now = Instant::now();
        let (send_deadline, mut send_budget_exhausted) = self
            .poll_control_budget
            .unwrap_or((now + HYBRID_NACK_SEND_BUDGET, false));
        let latest_fid = self.reassembler.latest_frame_id();
        let is_wan = self.config.cc.profile == LinkProfile::WanRelay;
        let in_recovery = self.hybrid_desynced || self.awaiting_resolution_keyframe;
        let min_res_fid = self.min_resolution_frame_id;
        let open_ts = self.desktop.open;
        let slot_count = self.slot_meta.len();
        let expected_fid = self.desktop.next;
        let mut expected_has_partial = false;

        let in_active_resolution =
            |fid: u32| min_res_fid.is_none_or(|min_fid| frame_id_diff(fid, min_fid) >= 0);

        for idx in 0..slot_count {
            let slot = self.slot_meta[idx];
            let Some(partial_ts) = slot.partial_since else {
                continue;
            };
            if !matches!(
                slot.codec_mode,
                CodecMode::BlitOps | CodecMode::YCoCgRLossless
            ) {
                continue;
            }
            if self.desktop.stale(slot.frame_id) || !in_active_resolution(slot.frame_id) {
                continue;
            }
            if expected_fid == Some(slot.frame_id) {
                expected_has_partial = true;
            }
            if in_recovery && !slot.is_keyframe {
                // Once the first block (`KEYFRAME`) of a split recovery keyframe is admitted
                // (`desktop.open == Some(open_ts)`), allow selective NACKs for its sequential
                // continuation blocks matching `capture_ts_us` and active resolution epoch.
                let valid_recovery_continuation = open_ts
                    .is_some_and(|ts| ts == slot.capture_ts_us)
                    && slot.codec_mode == CodecMode::YCoCgRLossless
                    && expected_fid.is_some_and(|next_fid| {
                        let d = frame_id_diff(slot.frame_id, next_fid);
                        (0..8).contains(&d)
                    });
                if !valid_recovery_continuation {
                    continue;
                }
            }
            if send_budget_exhausted {
                continue;
            }
            if self.reassembler.slot_frame_id(idx) != Some(slot.frame_id) {
                continue;
            }
            let k = usize::from(slot.data_k).min(128);
            if k == 0 {
                continue;
            }

            let valid_lo: u64 = if k >= 64 { u64::MAX } else { (1u64 << k) - 1 };
            let valid_hi: u64 = if k > 64 {
                let hi_bits = k - 64;
                if hi_bits >= 64 {
                    u64::MAX
                } else {
                    (1u64 << hi_bits) - 1
                }
            } else {
                0
            };
            let all_missing_lo = valid_lo & !slot.present_data_bits[0];
            let all_missing_hi = valid_hi & !slot.present_data_bits[1];
            if all_missing_lo == 0 && all_missing_hi == 0 {
                continue;
            }

            let has_newer_frame =
                latest_fid.is_some_and(|latest| frame_id_diff(latest, slot.frame_id) > 0);
            let stall_elapsed =
                now.saturating_duration_since(partial_ts) >= HYBRID_NACK_STALL_DELAY;

            // Once a newer frame arrives or the short 3 ms stall timer elapses, request ALL
            // missing source symbols `0..data_k`. Prior to that (on LAN/Wi-Fi with `parity_m == 0`),
            // only request confirmed in-block holes strictly below `max_data_sym_seen` so
            // still-in-flight tail symbols are never spuriously NACKed.
            let (cand_lo, cand_hi) = if has_newer_frame || stall_elapsed {
                (all_missing_lo, all_missing_hi)
            } else if !is_wan && slot.parity_m == 0 && slot.max_data_sym_seen > 0 {
                let max_s = usize::from(slot.max_data_sym_seen).min(128);
                let below_lo: u64 = if max_s >= 64 {
                    u64::MAX
                } else {
                    (1u64 << max_s) - 1
                };
                let below_hi: u64 = if max_s > 64 {
                    let hi_bits = max_s - 64;
                    if hi_bits >= 64 {
                        u64::MAX
                    } else {
                        (1u64 << hi_bits) - 1
                    }
                } else {
                    0
                };
                (all_missing_lo & below_lo, all_missing_hi & below_hi)
            } else {
                (0, 0)
            };

            if cand_lo == 0 && cand_hi == 0 {
                continue;
            }

            // Enforce strict per-block round and packet caps, coalescing any incrementally
            // discovered out-of-order holes across both mask halves against the pacing interval.
            if slot.nack_attempts >= MAX_HYBRID_NACK_ATTEMPTS
                || slot.nack_packets_sent >= MAX_HYBRID_NACK_PACKETS_PER_BLOCK
            {
                continue;
            }
            if slot
                .last_nack_at
                .is_some_and(|t| now.saturating_duration_since(t) < HYBRID_NACK_RETRY_INTERVAL)
            {
                continue;
            }

            let mut sent_pkts = 0u8;
            let mut send_failed = false;
            if cand_lo != 0
                && slot.nack_packets_sent + sent_pkts < MAX_HYBRID_NACK_PACKETS_PER_BLOCK
            {
                if self
                    .emit_nack(slot.frame_id, 0, cand_lo, send_deadline)
                    .is_ok()
                {
                    self.slot_meta[idx].nacked_mask[0] |= cand_lo;
                    sent_pkts += 1;
                } else {
                    send_failed = true;
                }
            }
            if !send_failed
                && cand_hi != 0
                && slot.nack_packets_sent + sent_pkts < MAX_HYBRID_NACK_PACKETS_PER_BLOCK
            {
                if self
                    .emit_nack(slot.frame_id, 64, cand_hi, send_deadline)
                    .is_ok()
                {
                    self.slot_meta[idx].nacked_mask[1] |= cand_hi;
                    sent_pkts += 1;
                } else {
                    send_failed = true;
                }
            }
            if sent_pkts > 0 {
                self.slot_meta[idx].last_nack_at = Some(now);
                self.slot_meta[idx].nack_attempts =
                    self.slot_meta[idx].nack_attempts.saturating_add(1);
                self.slot_meta[idx].nack_packets_sent = self.slot_meta[idx]
                    .nack_packets_sent
                    .saturating_add(sent_pkts);
            }
            if send_failed {
                send_budget_exhausted = true;
                if let Some((dl, _)) = self.poll_control_budget {
                    self.poll_control_budget = Some((dl, true));
                }
            } else if Instant::now() >= send_deadline {
                send_budget_exhausted = true;
            }
        }

        // Completely dropped hybrid block (e.g. a 1-packet `BlitOp`, small `DamageTile` tail, or
        // continuation block of an already-admitted split recovery keyframe) whose packets never
        // reached `slot_meta`, while either a newer matching block is already queued in
        // `pending_hybrid` or an open multi-block frame has stalled past 3 ms.
        let allow_missing_block = !in_recovery || open_ts.is_some();
        if !send_budget_exhausted
            && allow_missing_block
            && !expected_has_partial
            && let Some(missing_fid) = expected_fid
            && in_active_resolution(missing_fid)
        {
            let blocked_by_newer = self.pending_hybrid.first().is_some_and(|f| {
                frame_id_diff(f.frame_id, missing_fid) > 0
                    && in_active_resolution(f.frame_id)
                    && (!in_recovery || open_ts == Some(f.capture_ts_us))
            });
            let open_stalled = self.desktop.open.is_some()
                && self
                    .open_progress
                    .is_some_and(|t| now.saturating_duration_since(t) >= HYBRID_NACK_STALL_DELAY);
            if blocked_by_newer || open_stalled {
                let (attempts, pkts_sent, eligible) = match self.missing_block_nack {
                    Some((fid, attempts, pkts_sent, last_at)) if fid == missing_fid => (
                        attempts,
                        pkts_sent,
                        attempts < MAX_HYBRID_NACK_ATTEMPTS
                            && pkts_sent < MAX_HYBRID_NACK_PACKETS_PER_BLOCK
                            && now.saturating_duration_since(last_at) >= HYBRID_NACK_RETRY_INTERVAL,
                    ),
                    _ => (0, 0, true),
                };
                if eligible {
                    if self
                        .emit_nack(missing_fid, 0, u64::MAX, send_deadline)
                        .is_ok()
                    {
                        self.missing_block_nack = Some((
                            missing_fid,
                            attempts.saturating_add(1),
                            pkts_sent.saturating_add(1),
                            now,
                        ));
                    } else if let Some((dl, _)) = self.poll_control_budget {
                        self.poll_control_budget = Some((dl, true));
                    }
                }
            }
        }
    }

    /// Asks for a frame the decoder can continue from: a small one based on the last confirmed
    /// reference, or a keyframe when there is none or such frames have not helped for a while.
    fn request_video_recovery(&mut self) {
        self.unrecoverable_pending = true;
        let since = *self.video_recovery_since.get_or_insert_with(Instant::now);
        let overdue = since.elapsed() >= VIDEO_RECOVERY_LIMIT;
        if overdue {
            // Give the keyframe its own time to arrive before asking again.
            self.video_recovery_since = Some(Instant::now());
        }
        if overdue || self.last_ltr_frame_id.is_none() {
            self.keyframe_requested_pending = true;
        }
    }

    /// `is_retransmit_hint` marks a recovery frame. When that is what failed, the reference it
    /// builds on is gone from the decoder, and another one like it would fail the same way.
    fn recover_from_video_decode_error(
        &mut self,
        is_keyframe: bool,
        is_retransmit_hint: bool,
        err: &HwError,
    ) {
        let should_flush = !matches!(err, HwError::Codec(_));
        if should_flush && let Some(dec) = self.video_decoder.as_mut() {
            let _ = dec.flush();
            self.pending_video_meta.clear();
            self.last_ltr_frame_id = None;
            self.unrecoverable_pending = false;
        }
        if !should_flush && self.last_ltr_frame_id.is_some() && !is_keyframe && !is_retransmit_hint
        {
            self.request_video_recovery();
        } else {
            self.last_ltr_frame_id = None;
            self.keyframe_requested_pending = true;
        }
        let _ = self.maybe_send_periodic_feedback(true);
    }

    fn apply_hybrid_payload(&mut self, item: &PendingHybridFrame, admission: Admission) {
        if item.is_keyframe {
            self.abort_desktop();
            self.deferred_video_surface = None;
            self.pending_video_blocks
                .retain(|b| frame_id_diff(b.frame_id, item.frame_id) > 0);
        } else if admission == Admission::Start {
            self.flush_deferred_video_to_compositor();
            if !self.compositor_has_base {
                self.mark_hybrid_desynced();
                return;
            }
        }
        let Some(comp) = self.compositor.as_mut() else {
            return;
        };
        if admission == Admission::Start {
            self.desktop_keyframe = item.is_keyframe;
            if item.is_keyframe {
                comp.reset_tile_history();
            }
            comp.begin_frame();
        }
        let decoded = match item.codec_mode {
            CodecMode::BlitOps if !item.is_keyframe => {
                decode_and_apply_hybrid_blits(&item.payload, comp)
                    .map(|n| self.pending_blits_for_frame += n)
            }
            CodecMode::YCoCgRLossless => decode_and_apply_hybrid_tiles(&item.payload, comp)
                .map(|n| self.pending_tiles_for_frame += n),
            _ => Err(StreamError::CorruptPayload("invalid desktop block")),
        };
        if item.payload.is_empty() || decoded.is_err() {
            self.mark_hybrid_desynced();
            return;
        }
        self.desktop.decoded(
            item.frame_id,
            item.capture_ts_us,
            item.is_keyframe,
            item.end_of_frame,
        );
        if !item.end_of_frame {
            self.open_progress = Some(Instant::now());
            return;
        }
        comp.commit_frame();
        self.compositor_generation = self.compositor_generation.wrapping_add(1);
        self.open_progress = None;
        self.compositor_has_base = true;
        self.compositor_sharp_valid = true;
        self.hybrid_desynced = false;
        self.awaiting_resolution_keyframe = false;
        // Any deferred video frame was already flushed above (using the prior ROI mask) on
        // `Admission::Start`; a committed sharp desktop frame never presents with a video ROI
        // mask (subsequent partial-motion video frames carry their own staged ROI batch).
        self.clear_hybrid_roi();
        self.prune_pending_roi_batches_up_to(item.frame_id);
        self.note_post_resize_frame_applied(item.frame_id);
        self.hybrid_frames_applied += 1;
        self.av_sync
            .record_video(item.capture_ts_us, item.complete_ts_us);
        // Desktop events borrow one persistent canvas. Coalesce older events
        // in a receive batch so their frame IDs cannot name newer pixels.
        self.ready_frames
            .retain(|f| !matches!(f, ReceivedFrame::Desktop { .. }));
        self.ready_frames.push_back(ReceivedFrame::Desktop {
            is_keyframe: self.desktop_keyframe,
            frame_id: item.frame_id,
            capture_ts_us: item.capture_ts_us,
            complete_ts_us: item.complete_ts_us,
            recovered_symbols: item.recovered_symbols,
            blits_applied: std::mem::take(&mut self.pending_blits_for_frame),
            tiles_applied: std::mem::take(&mut self.pending_tiles_for_frame),
        });
    }

    fn decode_completed_video_frame(
        &mut self,
        completed: CompletedFrame,
        sm: SlotMeta,
    ) -> StreamResult<()> {
        let Some(codec) = wire_to_video_codec(sm.codec_mode) else {
            return Ok(());
        };
        if self.video_decoder.is_none() {
            return Err(StreamError::MissingVideoDecoder);
        }

        // Multi-block oversized video IDR / slice reassembly: when a video frame was split across
        // consecutive FEC blocks (`!end_of_frame` on blocks 0..B-1 and `min_slice_id >= 1` on
        // continuation blocks 1..B), accumulate all contiguous blocks before invoking the decoder!
        if sm.min_slice_id > 0 || !sm.end_of_frame {
            return self.ingest_multi_block_video_chunk(completed, sm);
        }

        // Discard any older incomplete multi-block chains superseded by this complete frame.
        if !self.pending_video_blocks.is_empty() {
            let had_older = self
                .pending_video_blocks
                .iter()
                .any(|b| frame_id_diff(completed.frame_id, b.frame_id) > 0);
            self.pending_video_blocks
                .retain(|b| frame_id_diff(completed.frame_id, b.frame_id) <= 0);
            if had_older && !sm.is_keyframe && !sm.is_retransmit_hint {
                self.request_video_recovery();
            }
        }

        let slice_count = sm.max_slice_id.saturating_add(1);
        let can_split_slices =
            slice_count > 1 && has_complete_slice_bounds(&sm, slice_count, completed.data_k);
        let ticket = next_decode_ticket();
        let outcome = if can_split_slices {
            self.decode_single_block_multi_slice(completed, sm, codec, slice_count, ticket)?
        } else {
            self.decode_single_block_full_frame(completed, sm, codec, ticket)?
        };

        self.handle_video_feed_outcome(
            ticket,
            VideoMeta {
                frame_id: completed.frame_id,
                end_fid: completed.frame_id,
                capture_ts_us: completed.capture_ts_us,
                recovered_symbols: completed.recovered_symbols,
                is_ltr_anchor: sm.is_ltr || sm.is_keyframe,
                is_keyframe: sm.is_keyframe,
                is_resync: sm.is_keyframe || sm.is_retransmit_hint,
            },
            outcome,
        );
        Ok(())
    }

    fn decode_single_block_multi_slice(
        &mut self,
        completed: CompletedFrame,
        sm: SlotMeta,
        codec: unbezel_stream_hw::VideoCodec,
        slice_count: u8,
        ticket: u64,
    ) -> StreamResult<VideoFeedOutcome> {
        if self.video_decoder.is_none() {
            return Err(StreamError::MissingVideoDecoder);
        }
        let mut decoded_out = None;
        let mut sym_start = 0usize;
        for s in 0..usize::from(slice_count) {
            let sym_end = sm.slice_end_sym[s].map_or_else(
                || usize::from(completed.data_k.saturating_sub(1)),
                usize::from,
            );
            self.frame_scratch.clear();
            for j in sym_start..=sym_end {
                let Some(sym) = self.reassembler.symbol_slice(completed.slot_idx, j) else {
                    self.recover_from_video_decode_error(
                        sm.is_keyframe,
                        sm.is_retransmit_hint,
                        &HwError::InvalidInput("missing slice symbol".into()),
                    );
                    return Ok(VideoFeedOutcome::RecoveredError);
                };
                if completed.data_k == 1 && completed.parity_m == 0 {
                    self.frame_scratch.extend_from_slice(sym);
                } else {
                    let Ok(valid_len_u16) = unbezel_stream_proto::decode_fec_symbol_len(sym) else {
                        self.recover_from_video_decode_error(
                            sm.is_keyframe,
                            sm.is_retransmit_hint,
                            &HwError::InvalidInput("invalid fec symbol len".into()),
                        );
                        return Ok(VideoFeedOutcome::RecoveredError);
                    };
                    let valid_len = usize::from(valid_len_u16);
                    let end = unbezel_stream_proto::FEC_SYMBOL_PREFIX_LEN + valid_len;
                    if end > sym.len() {
                        self.recover_from_video_decode_error(
                            sm.is_keyframe,
                            sm.is_retransmit_hint,
                            &HwError::InvalidInput("slice symbol len exceeds payload".into()),
                        );
                        return Ok(VideoFeedOutcome::RecoveredError);
                    }
                    self.frame_scratch
                        .extend_from_slice(&sym[unbezel_stream_proto::FEC_SYMBOL_PREFIX_LEN..end]);
                }
            }
            let slice = EncodedSlice {
                frame_id: ticket,
                slice_id: s as u8,
                slice_count,
                codec,
                format: BitstreamFormat::AnnexB,
                is_keyframe: sm.is_keyframe,
                is_ltr: sm.is_ltr,
                capture_ts_us: u64::from(completed.capture_ts_us),
                encode_done_ts_us: completed.complete_rx_ts_us,
                encode_latency_us: 0,
                payload: self.frame_scratch.clone(),
                parameter_sets: None,
            };
            let decode_res = self
                .video_decoder
                .as_mut()
                .expect("checked video_decoder above")
                .decode_slice(&slice);
            match decode_res {
                Ok(Some(frame)) => decoded_out = Some(frame),
                Ok(None) => {}
                Err(err) => {
                    self.recover_from_video_decode_error(
                        sm.is_keyframe,
                        sm.is_retransmit_hint,
                        &err,
                    );
                    return Ok(VideoFeedOutcome::RecoveredError);
                }
            }
            sym_start = sym_end + 1;
        }
        Ok(match decoded_out {
            Some(frame) => VideoFeedOutcome::Decoded(frame),
            None => VideoFeedOutcome::Queued,
        })
    }

    fn decode_single_block_full_frame(
        &mut self,
        completed: CompletedFrame,
        sm: SlotMeta,
        codec: unbezel_stream_hw::VideoCodec,
        ticket: u64,
    ) -> StreamResult<VideoFeedOutcome> {
        const SYNTH_SLICE_PREFIX: [u8; 8] = [0, 0, 0, 1, b'U', b'Z', b'S', b'Y'];
        if self.video_decoder.is_none() {
            return Err(StreamError::MissingVideoDecoder);
        }
        if reconstruct_frame_payload(&self.reassembler, completed, &mut self.frame_scratch).is_err()
        {
            self.recover_from_video_decode_error(
                sm.is_keyframe,
                sm.is_retransmit_hint,
                &HwError::InvalidInput("corrupt single-block video payload".into()),
            );
            return Ok(VideoFeedOutcome::RecoveredError);
        }

        // If an intermediate `END_OF_SLICE` header packet of a multi-slice synthetic frame was
        // recovered via Cauchy RS FEC, split cleanly on exact `[0, 0, 0, 1, 'U', 'Z', 'S', 'Y']`
        // slice boundaries so every recovered slice decodes without triggering a keyframe reset!
        if self.frame_scratch.starts_with(&SYNTH_SLICE_PREFIX) {
            let mut starts = [0usize; 16];
            let mut count = 0usize;
            let mut pos = 0usize;
            while pos + SYNTH_SLICE_PREFIX.len() <= self.frame_scratch.len() && count < starts.len()
            {
                if self.frame_scratch[pos..pos + SYNTH_SLICE_PREFIX.len()] == SYNTH_SLICE_PREFIX {
                    starts[count] = pos;
                    count += 1;
                    pos += SYNTH_SLICE_PREFIX.len();
                } else {
                    pos += 1;
                }
            }
            if count > 1 {
                let mut decoded_out = None;
                let total_len = self.frame_scratch.len();
                for idx in 0..count {
                    let s_start = starts[idx];
                    let s_end = if idx + 1 < count {
                        starts[idx + 1]
                    } else {
                        total_len
                    };
                    let slice = EncodedSlice {
                        frame_id: ticket,
                        slice_id: idx as u8,
                        slice_count: count as u8,
                        codec,
                        format: BitstreamFormat::AnnexB,
                        is_keyframe: sm.is_keyframe,
                        is_ltr: sm.is_ltr,
                        capture_ts_us: u64::from(completed.capture_ts_us),
                        encode_done_ts_us: completed.complete_rx_ts_us,
                        encode_latency_us: 0,
                        payload: self.frame_scratch[s_start..s_end].to_vec(),
                        parameter_sets: None,
                    };
                    let decode_res = self
                        .video_decoder
                        .as_mut()
                        .expect("checked video_decoder above")
                        .decode_slice(&slice);
                    match decode_res {
                        Ok(Some(frame)) => decoded_out = Some(frame),
                        Ok(None) => {}
                        Err(err) => {
                            self.recover_from_video_decode_error(
                                sm.is_keyframe,
                                sm.is_retransmit_hint,
                                &err,
                            );
                            return Ok(VideoFeedOutcome::RecoveredError);
                        }
                    }
                }
                return Ok(decoded_out.map_or(VideoFeedOutcome::Queued, VideoFeedOutcome::Decoded));
            }
        }

        let slice = EncodedSlice {
            frame_id: ticket,
            slice_id: 0,
            slice_count: 1,
            codec,
            format: BitstreamFormat::AnnexB,
            is_keyframe: sm.is_keyframe,
            is_ltr: sm.is_ltr,
            capture_ts_us: u64::from(completed.capture_ts_us),
            encode_done_ts_us: completed.complete_rx_ts_us,
            encode_latency_us: 0,
            payload: self.frame_scratch.clone(),
            parameter_sets: None,
        };
        let decode_res = self
            .video_decoder
            .as_mut()
            .expect("checked video_decoder above")
            .decode_slice(&slice);
        match decode_res {
            Ok(Some(frame)) => Ok(VideoFeedOutcome::Decoded(frame)),
            Ok(None) => Ok(VideoFeedOutcome::Queued),
            Err(err) => {
                self.recover_from_video_decode_error(sm.is_keyframe, sm.is_retransmit_hint, &err);
                Ok(VideoFeedOutcome::RecoveredError)
            }
        }
    }

    fn ingest_multi_block_video_chunk(
        &mut self,
        completed: CompletedFrame,
        sm: SlotMeta,
    ) -> StreamResult<()> {
        let mut payload = Vec::new();
        if reconstruct_frame_payload(&self.reassembler, completed, &mut payload).is_err() {
            self.recover_from_video_decode_error(
                sm.is_keyframe,
                sm.is_retransmit_hint,
                &HwError::InvalidInput("corrupt multi-block video chunk".into()),
            );
            return Ok(());
        }

        if self
            .pending_video_blocks
            .iter()
            .any(|b| b.frame_id == completed.frame_id)
        {
            return Ok(());
        }

        self.pending_video_blocks.push(PendingVideoBlock {
            frame_id: completed.frame_id,
            codec_mode: sm.codec_mode,
            capture_ts_us: completed.capture_ts_us,
            complete_ts_us: completed.complete_rx_ts_us,
            min_slice_id: sm.min_slice_id,
            is_keyframe: sm.is_keyframe,
            is_ltr: sm.is_ltr,
            is_retransmit_hint: sm.is_retransmit_hint,
            end_of_slice: sm.block_end_of_slice,
            end_of_frame: sm.end_of_frame,
            recovered_symbols: completed.recovered_symbols,
            payload,
        });
        self.pending_video_blocks
            .sort_by(|a, b| frame_id_diff(a.frame_id, b.frame_id).cmp(&0));

        while self.pending_video_blocks.len() > 32 {
            self.pending_video_blocks.remove(0);
            self.request_video_recovery();
        }

        let Some((start, end)) = find_complete_video_chain(&self.pending_video_blocks) else {
            return Ok(());
        };
        if start > 0 {
            self.request_video_recovery();
        }
        let drained: Vec<PendingVideoBlock> = self.pending_video_blocks.drain(0..=end).collect();
        self.decode_video_block_chain(&drained[start..])
    }

    fn decode_video_block_chain(&mut self, chain: &[PendingVideoBlock]) -> StreamResult<()> {
        let first = &chain[0];
        let last = &chain[chain.len() - 1];
        let Some(codec) = wire_to_video_codec(first.codec_mode) else {
            return Ok(());
        };
        let is_keyframe = chain.iter().any(|b| b.is_keyframe);
        let is_ltr = chain.iter().any(|b| b.is_ltr);
        let is_retransmit_hint = chain.iter().any(|b| b.is_retransmit_hint);
        let total_recovered: usize = chain.iter().map(|b| b.recovered_symbols).sum();
        // Count the EXACT flush points below (`end_of_slice || i + 1 == chain.len()`) so
        // `slice_idx` is guaranteed strictly `< slice_count` even if the final block omitted
        // `END_OF_SLICE`.
        let slice_count = chain
            .iter()
            .enumerate()
            .filter(|&(i, b)| b.end_of_slice || i + 1 == chain.len())
            .count()
            .max(1)
            .min(usize::from(u8::MAX)) as u8;

        if self.video_decoder.is_none() {
            return Err(StreamError::MissingVideoDecoder);
        }

        let mut decoded_out: Option<DecodedFrame> = None;
        let ticket = next_decode_ticket();
        let mut slice_idx = 0u8;
        self.frame_scratch.clear();
        for (i, block) in chain.iter().enumerate() {
            self.frame_scratch.extend_from_slice(&block.payload);
            let flush_slice = block.end_of_slice || i + 1 == chain.len();
            if flush_slice {
                let slice = EncodedSlice {
                    frame_id: ticket,
                    slice_id: slice_idx,
                    slice_count,
                    codec,
                    format: BitstreamFormat::AnnexB,
                    is_keyframe,
                    is_ltr,
                    capture_ts_us: u64::from(first.capture_ts_us),
                    encode_done_ts_us: last.complete_ts_us,
                    encode_latency_us: 0,
                    payload: self.frame_scratch.clone(),
                    parameter_sets: None,
                };
                self.frame_scratch.clear();
                slice_idx = slice_idx.saturating_add(1);
                let decode_res = self
                    .video_decoder
                    .as_mut()
                    .expect("checked video_decoder above")
                    .decode_slice(&slice);
                match decode_res {
                    Ok(Some(frame)) => decoded_out = Some(frame),
                    Ok(None) => {}
                    Err(err) => {
                        self.recover_from_video_decode_error(is_keyframe, is_retransmit_hint, &err);
                        return Ok(());
                    }
                }
            }
        }

        self.video_multi_block_frames_reassembled += 1;
        let outcome = match decoded_out {
            Some(decoded) => VideoFeedOutcome::Decoded(decoded),
            None => VideoFeedOutcome::Queued,
        };
        self.handle_video_feed_outcome(
            ticket,
            VideoMeta {
                frame_id: first.frame_id,
                end_fid: last.frame_id,
                capture_ts_us: first.capture_ts_us,
                recovered_symbols: total_recovered,
                is_ltr_anchor: is_ltr || is_keyframe,
                is_keyframe,
                is_resync: is_keyframe || is_retransmit_hint,
            },
            outcome,
        );
        Ok(())
    }

    fn handle_video_feed_outcome(
        &mut self,
        ticket: u64,
        meta: VideoMeta,
        outcome: VideoFeedOutcome,
    ) {
        if matches!(outcome, VideoFeedOutcome::RecoveredError) {
            return;
        }
        if self.pending_video_meta.len() >= 32 {
            self.pending_video_meta.pop_front();
        }
        self.pending_video_meta.push_back((ticket, meta));
        if let VideoFeedOutcome::Decoded(decoded) = outcome {
            self.accept_video_output(decoded);
        }
    }

    fn accept_video_output(&mut self, mut decoded: DecodedFrame) {
        // Never borrow another output's metadata after a flush/resize or
        // if an old asynchronous frame completes after a newer keyframe.
        let Some(pos) = self
            .pending_video_meta
            .iter()
            .position(|(ticket, _)| *ticket == decoded.frame_id)
        else {
            return;
        };
        if let Some((_, meta)) = self.pending_video_meta.remove(pos) {
            // Tickets are private to the decoder boundary. Keep the public
            // output and LTR feedback in the original wire frame space.
            decoded.frame_id = u64::from(meta.frame_id);
            if meta.is_resync {
                self.video_recovery_since = None;
            }
            self.finish_decoded_video_frame(meta, decoded);
        }
    }

    fn poll_pending_video_decoder_output(&mut self) -> StreamResult<usize> {
        let mut drained = 0usize;
        loop {
            let poll_res = {
                let Some(dec) = self.video_decoder.as_mut() else {
                    break;
                };
                dec.poll_output()
            };
            match poll_res {
                Ok(Some(decoded)) => {
                    self.accept_video_output(decoded);
                    drained += 1;
                }
                Ok(None) => break,
                Err(err) => {
                    self.recover_from_video_decode_error(false, false, &err);
                    break;
                }
            }
        }
        if drained > 0 {
            self.maybe_send_periodic_feedback(true)?;
        }
        Ok(drained)
    }

    fn apply_video_frame_roi_transition(
        &mut self,
        roi_batch: Option<PendingRoiBatch>,
        had_clean_sharp_base: bool,
    ) {
        self.compositor_has_base = false;
        match roi_batch {
            Some(mut batch) if had_clean_sharp_base && batch.is_usable() => {
                // Arrival order is not a change.
                batch.regions.sort_unstable_by_key(|r| (r.y, r.x));
                // If the active ROI rectangle set changed since the previous deferred video frame,
                // flush the previous video frame using its OLD ROI mask BEFORE switching to the
                // new ROI set so newly uncovered tiles receive fresh pixels.
                if self.deferred_video_surface.is_some()
                    && self.hybrid_roi_active
                    && (self.hybrid_video_regions != batch.regions
                        || self.hybrid_roi_tile_size != batch.tile_size)
                {
                    self.flush_deferred_video_to_compositor();
                    self.compositor_has_base = false;
                }
                self.hybrid_video_regions = batch.regions;
                self.hybrid_roi_tile_size = batch.tile_size;
                self.rebuild_hybrid_roi_mask();
                if !self.hybrid_roi_active {
                    self.compositor_sharp_valid = false;
                }
            }
            _ => {
                // Full-screen video frame (no matching ROI batch, explicit `clear_all`, or
                // stale/skipped sharp compositor): clear ROI immediately so full-screen motion
                // presents zero-copy without stale overlay blocks and returning desktop deltas
                // flush the entire video framebuffer (`roi_only = false`).
                self.clear_hybrid_roi();
                self.compositor_sharp_valid = false;
            }
        }
    }

    fn finish_decoded_video_frame(&mut self, meta: VideoMeta, decoded: DecodedFrame) {
        let VideoMeta {
            frame_id,
            end_fid,
            capture_ts_us,
            recovered_symbols,
            is_ltr_anchor,
            is_keyframe,
            is_resync: _,
        } = meta;
        if self.desktop.stale(frame_id) {
            return;
        }
        if !is_keyframe
            && (self.awaiting_resolution_keyframe
                || self.hybrid_desynced
                || self.desktop.open.is_some()
                || (self.compositor.is_some() && !self.desktop.base))
        {
            self.mark_hybrid_desynced();
            return;
        }
        // Validate geometry before committing the watermark or advertising an
        // LTR. Only a newer keyframe can recover a missing size announcement.
        let matches_size = is_ctu_padded_dimensions(
            decoded.width,
            decoded.height,
            self.config.width,
            self.config.height,
        );
        if !matches_size {
            let conflicts = self
                .last_resolution_change
                .is_some_and(|(fid, _)| frame_id_diff(frame_id, fid) <= 0);
            if !is_keyframe || conflicts || decoded.width == 0 || decoded.height == 0 {
                self.last_ltr_frame_id = None;
                self.mark_hybrid_desynced();
                return;
            }
            if let Some(comp) = self.compositor.as_mut()
                && comp.resize(decoded.width, decoded.height).is_err()
            {
                self.last_ltr_frame_id = None;
                self.mark_hybrid_desynced();
                return;
            }
            if self.compositor.is_some() {
                self.compositor_generation = self.compositor_generation.wrapping_add(1);
            }
            self.discard_old_visual_frames();
            self.config.width = decoded.width;
            self.config.height = decoded.height;
            self.resolution_changes_applied += 1;
            self.last_pixel_resize = self.resolution_changes_applied;
            self.last_resolution_change = Some((frame_id, None));
            self.compositor_sharp_valid = false;
            self.clear_hybrid_roi();
            self.pending_roi_batches.clear();
            // The bitstream cannot tell us the source DPI.
            self.keyframe_requested_pending = true;
        }
        // Detect whether advancing the desktop watermark past this video frame skips any unapplied
        // intermediate desktop frame (e.g. a delayed/dropped `H` frame). If so, `compositor` is
        // missing those static edits and MUST NOT be overlaid outside ROI!
        let skipped_desktop = self.desktop.open.is_some()
            || self
                .desktop
                .next
                .is_some_and(|next| frame_id_diff(frame_id, next) > 0)
            || self
                .pending_hybrid
                .iter()
                .any(|f| frame_id_diff(end_fid, f.frame_id) >= 0);
        let had_clean_sharp_base = self.compositor_sharp_valid
            && !self.hybrid_desynced
            && !self.awaiting_resolution_keyframe
            && !skipped_desktop;
        let roi_batch = self.take_pending_roi_batch(frame_id);

        self.advance_hybrid_watermark_after_video(end_fid);
        if is_ltr_anchor {
            self.last_ltr_frame_id = Some(frame_id);
            self.last_ltr_slot_id = 0;
        }
        if is_keyframe {
            self.hybrid_desynced = false;
            self.awaiting_resolution_keyframe = false;
            if matches_size && let Some(comp) = self.compositor.as_mut() {
                comp.reset_tile_history();
            }
        }
        self.note_post_resize_frame_applied(frame_id);

        if self.config.mode == StreamMode::HybridAdaptive && self.compositor.is_some() {
            self.apply_video_frame_roi_transition(roi_batch, had_clean_sharp_base);
            // Defer copying decoded video pixels into the persistent CPU compositor until an
            // actual non-keyframe desktop delta (`BlitOp`/`DamageTile`) arrives, eliminating
            // 19.8 MB/frame (~1.2 GB/s at 3440×1440@60fps) memory churn during motion.
            self.deferred_video_surface =
                Some((decoded.width, decoded.height, Arc::clone(&decoded.surface)));
        }
        self.video_frames_decoded += 1;
        let decode_done_ts_us = monotonic_now_us();
        self.av_sync.record_video(capture_ts_us, decode_done_ts_us);
        self.ready_frames.push_back(ReceivedFrame::Video {
            is_keyframe,
            frame_id,
            capture_ts_us,
            decode_done_ts_us,
            recovered_symbols,
            decoded,
        });
    }

    fn flush_deferred_video_to_compositor(&mut self) {
        let Some((w, h, surface)) = self.deferred_video_surface.take() else {
            return;
        };
        let roi_only = self.compositor_sharp_valid
            && self.hybrid_roi_active
            && !self.hybrid_video_regions.is_empty();
        self.compositor_has_base = false;
        let Some((comp_w, comp_h, comp_fmt)) = self
            .compositor
            .as_ref()
            .map(|c| (c.width(), c.height(), c.format()))
        else {
            return;
        };
        // Accept exact matches AND CTU/macroblock-padded decoded surfaces (`w >= comp_w`,
        // `h >= comp_h`) by blitting the top-left `comp_w × comp_h` crop with `stride = w * 4`.
        // If a smaller surface ever reaches here, refuse to paint deltas over stale strips and
        // request a keyframe instead.
        if w < comp_w || h < comp_h {
            self.compositor_has_base = false;
            self.keyframe_requested_pending = true;
            return;
        }
        let needed = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if self.video_sync_scratch.len() != needed {
            self.video_sync_scratch.resize(needed, 0);
        }
        let ok = match comp_fmt {
            HybridPixelFormat::Bgra8 => {
                surface.read_bgra_into(&mut self.video_sync_scratch).is_ok()
            }
            HybridPixelFormat::Rgba8 => {
                surface.read_rgba_into(&mut self.video_sync_scratch).is_ok()
            }
        };
        if ok && let Some(comp) = self.compositor.as_mut() {
            let stride = (w as usize) * 4;
            if roi_only {
                let mut all_ok = true;
                for &rect in &self.hybrid_video_regions {
                    let rx = rect.x.min(comp_w);
                    let ry = rect.y.min(comp_h);
                    let rw = rect.width.min(comp_w.saturating_sub(rx));
                    let rh = rect.height.min(comp_h.saturating_sub(ry));
                    if rw == 0 || rh == 0 {
                        continue;
                    }
                    let start = (ry as usize) * stride + (rx as usize) * 4;
                    let clipped = HybridRect {
                        x: rx,
                        y: ry,
                        width: rw,
                        height: rh,
                    };
                    if comp
                        .apply_raw_rect(clipped, &self.video_sync_scratch[start..], stride)
                        .is_err()
                    {
                        all_ok = false;
                        break;
                    }
                }
                self.compositor_has_base = all_ok;
                if all_ok {
                    self.compositor_generation = self.compositor_generation.wrapping_add(1);
                }
            } else {
                let full_rect = HybridRect {
                    x: 0,
                    y: 0,
                    width: comp_w,
                    height: comp_h,
                };
                if comp
                    .apply_raw_rect(full_rect, &self.video_sync_scratch, stride)
                    .is_ok()
                {
                    self.compositor_has_base = true;
                    self.compositor_generation = self.compositor_generation.wrapping_add(1);
                }
            }
        }
    }

    fn sack_checkpoint_base(&self) -> u16 {
        if self.pending_sack_len > 0 {
            let cap = self.pending_sack_checkpoints.len();
            let tail = (self.pending_sack_head + self.pending_sack_len - 1) % cap;
            self.pending_sack_checkpoints[tail].0
        } else {
            self.last_acked_highest_seq
                .unwrap_or_else(|| self.cc.loss_tracker().sack_snapshot().0)
        }
    }

    fn push_pending_sack_checkpoint(&mut self, highest: u16, sack: u64) {
        let cap = self.pending_sack_checkpoints.len();
        if self.pending_sack_len == cap {
            self.pending_sack_checkpoints[self.pending_sack_head] = (highest, sack);
            self.pending_sack_head = (self.pending_sack_head + 1) % cap;
        } else {
            let idx = (self.pending_sack_head + self.pending_sack_len) % cap;
            self.pending_sack_checkpoints[idx] = (highest, sack);
            self.pending_sack_len += 1;
        }
    }

    fn maybe_emit_sack_checkpoint(
        &mut self,
        now_us: u64,
        checkpoint_base: &mut u16,
        checkpoint_blocked: &mut bool,
    ) {
        if !self.cc.loss_tracker().is_initialized() {
            return;
        }
        let (highest, sack) = self.cc.loss_tracker().sack_snapshot();
        let base = if self.pending_sack_len > 0 {
            self.sack_checkpoint_base()
        } else {
            self.last_acked_highest_seq.unwrap_or(*checkpoint_base)
        };
        if seq_diff(highest, base) >= 32 {
            if *checkpoint_blocked || self.pending_sack_len > 0 {
                self.push_pending_sack_checkpoint(highest, sack);
                *checkpoint_base = highest;
                return;
            }
            if self.emit_feedback_ack(now_us).is_ok()
                && self.last_acked_highest_seq == Some(highest)
            {
                *checkpoint_base = highest;
            } else {
                // Control TX budget/queue blocked sending: capture this snapshot so
                // overlapping <=64-bit SACK visibility survives until TX recovers.
                self.push_pending_sack_checkpoint(highest, sack);
                *checkpoint_base = highest;
                *checkpoint_blocked = true;
            }
        }
    }

    fn record_urgent_packet_seq(&mut self, seq: u16, rx_ts_us: u64) -> bool {
        if !self.cc.loss_tracker().is_initialized() {
            self.cc.loss_tracker_mut().on_packet_seq(seq);
            return true;
        }
        let highest = self.cc.loss_tracker().sack_snapshot().0;
        let diff = seq_diff(seq, highest);
        if diff <= 1 {
            self.cc.loss_tracker_mut().on_packet_seq(seq);
            self.flush_deferred_urgent_seqs(rx_ts_us);
            return true;
        }
        // Priority packet jumped ahead of unseen sequence numbers (almost always bulk video/hybrid
        // packets still draining through the sender's MicrosecondPacer). Park it without advancing
        // `highest_seq` so in-flight bulk packets are never falsely finalized as lost.
        for &(existing, _) in &self.deferred_urgent_seqs[..self.deferred_urgent_len] {
            if existing == seq {
                return false;
            }
        }
        if self.deferred_urgent_len == self.deferred_urgent_seqs.len() {
            // Table full (>256 priority packets without bulk progress): release the lowest-seq
            // parked entry and drain with <=32-step SACK checkpoints so genuine prolonged audio
            // loss on an idle desktop stays visible to the sender's 64-bit SACK window.
            self.flush_lowest_deferred_urgent_seq(rx_ts_us);
        }
        self.deferred_urgent_seqs[self.deferred_urgent_len] = (seq, rx_ts_us);
        self.deferred_urgent_len += 1;
        false
    }

    fn replay_deferred_seqs_before(&mut self, target_seq: u16, now_us: u64) {
        if self.deferred_urgent_len == 0 || !self.cc.loss_tracker().is_initialized() {
            return;
        }
        let mut checkpoint_base = self.sack_checkpoint_base();
        let mut checkpoint_blocked = self.pending_sack_len > 0;
        loop {
            let highest = self.cc.loss_tracker().sack_snapshot().0;
            if seq_diff(target_seq, highest) <= 1 {
                break;
            }
            let mut best_idx: Option<usize> = None;
            let mut best_diff = i32::MAX;
            for (i, &(seq, _)) in self.deferred_urgent_seqs[..self.deferred_urgent_len]
                .iter()
                .enumerate()
            {
                if seq_diff(seq, target_seq) < 0 {
                    let d = seq_diff(seq, highest);
                    if d < best_diff {
                        best_diff = d;
                        best_idx = Some(i);
                    }
                }
            }
            let Some(idx) = best_idx else {
                break;
            };
            let (seq, _) = self.deferred_urgent_seqs[idx];
            self.deferred_urgent_len -= 1;
            self.deferred_urgent_seqs[idx] = self.deferred_urgent_seqs[self.deferred_urgent_len];
            self.cc.loss_tracker_mut().on_packet_seq(seq);
            self.maybe_emit_sack_checkpoint(now_us, &mut checkpoint_base, &mut checkpoint_blocked);
        }
    }

    fn flush_lowest_deferred_urgent_seq(&mut self, now_us: u64) {
        if self.deferred_urgent_len == 0 || !self.cc.loss_tracker().is_initialized() {
            return;
        }
        let highest = self.cc.loss_tracker().sack_snapshot().0;
        let mut checkpoint_base = self.sack_checkpoint_base();
        let mut checkpoint_blocked = self.pending_sack_len > 0;
        let mut best_idx = 0usize;
        let mut best_diff = seq_diff(self.deferred_urgent_seqs[0].0, highest);
        for (i, &(seq, _)) in self.deferred_urgent_seqs[..self.deferred_urgent_len]
            .iter()
            .enumerate()
            .skip(1)
        {
            let d = seq_diff(seq, highest);
            if d < best_diff {
                best_diff = d;
                best_idx = i;
            }
        }
        let (seq, _) = self.deferred_urgent_seqs[best_idx];
        self.deferred_urgent_len -= 1;
        self.deferred_urgent_seqs[best_idx] = self.deferred_urgent_seqs[self.deferred_urgent_len];
        self.cc.loss_tracker_mut().on_packet_seq(seq);
        self.maybe_emit_sack_checkpoint(now_us, &mut checkpoint_base, &mut checkpoint_blocked);
        self.flush_deferred_urgent_seqs(now_us);
    }

    fn flush_deferred_urgent_seqs(&mut self, now_us: u64) {
        /// Maximum time (1.5 s) an out-of-order priority seq stays parked waiting for paced bulk
        /// media to catch up before expiring so genuine audio/cursor loss on a static desktop is
        /// still detected.
        const URGENT_DEFER_MAX_AGE_US: u64 = 1_500_000;

        if self.deferred_urgent_len == 0 || !self.cc.loss_tracker().is_initialized() {
            return;
        }
        let mut checkpoint_base = self.sack_checkpoint_base();
        let mut checkpoint_blocked = self.pending_sack_len > 0;
        loop {
            let highest = self.cc.loss_tracker().sack_snapshot().0;
            // Pass 1: flush every entry at or behind `highest` first so in-window SACK bits are
            // recorded before `highest` advances.
            let mut progressed = false;
            let mut i = 0;
            while i < self.deferred_urgent_len {
                let (seq, _) = self.deferred_urgent_seqs[i];
                if seq_diff(seq, highest) <= 0 {
                    self.deferred_urgent_len -= 1;
                    self.deferred_urgent_seqs[i] =
                        self.deferred_urgent_seqs[self.deferred_urgent_len];
                    self.cc.loss_tracker_mut().on_packet_seq(seq);
                    progressed = true;
                } else {
                    i += 1;
                }
            }
            // Pass 2: advance contiguously whenever `highest + 1` is parked.
            let mut j = 0;
            while j < self.deferred_urgent_len {
                let (seq, _) = self.deferred_urgent_seqs[j];
                if seq_diff(seq, highest) == 1 {
                    self.deferred_urgent_len -= 1;
                    self.deferred_urgent_seqs[j] =
                        self.deferred_urgent_seqs[self.deferred_urgent_len];
                    self.cc.loss_tracker_mut().on_packet_seq(seq);
                    self.maybe_emit_sack_checkpoint(
                        now_us,
                        &mut checkpoint_base,
                        &mut checkpoint_blocked,
                    );
                    progressed = true;
                    break;
                }
                j += 1;
            }
            if progressed {
                continue;
            }
            // Pass 3: if any parked urgent seq exceeded the max wait window (e.g. genuine audio
            // drop on an idle desktop), release the globally earliest parked seq (even if an
            // out-of-order higher seq arrived first and expired first) so earlier already-received
            // packets are never jumped over and falsely finalized as lost.
            let any_expired = self.deferred_urgent_seqs[..self.deferred_urgent_len]
                .iter()
                .any(|&(_, ts_us)| now_us.saturating_sub(ts_us) >= URGENT_DEFER_MAX_AGE_US);
            if any_expired {
                let mut earliest_idx = 0usize;
                let mut earliest_diff = seq_diff(self.deferred_urgent_seqs[0].0, highest);
                for (k, &(seq, _)) in self.deferred_urgent_seqs[..self.deferred_urgent_len]
                    .iter()
                    .enumerate()
                    .skip(1)
                {
                    let d = seq_diff(seq, highest);
                    if d < earliest_diff {
                        earliest_diff = d;
                        earliest_idx = k;
                    }
                }
                let (seq, _) = self.deferred_urgent_seqs[earliest_idx];
                self.deferred_urgent_len -= 1;
                self.deferred_urgent_seqs[earliest_idx] =
                    self.deferred_urgent_seqs[self.deferred_urgent_len];
                self.cc.loss_tracker_mut().on_packet_seq(seq);
                self.maybe_emit_sack_checkpoint(
                    now_us,
                    &mut checkpoint_base,
                    &mut checkpoint_blocked,
                );
                continue;
            }
            break;
        }
    }

    fn maybe_send_periodic_feedback(&mut self, force: bool) -> StreamResult<()> {
        if !self.cc.loss_tracker().is_initialized() {
            return Ok(());
        }
        let now_us = monotonic_now_us();
        self.flush_deferred_urgent_seqs(now_us);
        let interval_us = u64::try_from(self.config.feedback_interval.as_micros()).unwrap_or(5_000);
        if force
            || self.pending_sack_len > 0
            || now_us.saturating_sub(self.last_feedback_sent_us) >= interval_us
        {
            self.emit_feedback_ack(now_us)?;
        }
        Ok(())
    }

    fn emit_feedback_ack(&mut self, now_us: u64) -> StreamResult<()> {
        // Drain any preserved intermediate SACK checkpoints in strict FIFO order before sending
        // the current live snapshot so a transient control-TX queue stall never skips past the
        // sender's 64-bit SACK window.
        while self.pending_sack_len > 0 {
            let (cp_highest, cp_sack) = self.pending_sack_checkpoints[self.pending_sack_head];
            if self.send_feedback_ack_snapshot(now_us, cp_highest, cp_sack, false)? {
                self.pending_sack_head =
                    (self.pending_sack_head + 1) % self.pending_sack_checkpoints.len();
                self.pending_sack_len -= 1;
            } else {
                return Ok(());
            }
        }
        let (highest_packet_seq, sack_bitmap) = self.cc.loss_tracker().sack_snapshot();
        let _ = self.send_feedback_ack_snapshot(now_us, highest_packet_seq, sack_bitmap, true)?;
        Ok(())
    }

    // poll_frame drains one whole packet batch before returning its first
    // image. That image is immediately consumable, not a queued frame behind
    // it. Audio and cursor events never consume a video decoder slot.
    fn visual_backlog(&self) -> u8 {
        self.ready_frames
            .iter()
            .filter(|f| {
                matches!(
                    f,
                    ReceivedFrame::Video { .. } | ReceivedFrame::Desktop { .. }
                )
            })
            .take(usize::from(u8::MAX) + 1)
            .count()
            .saturating_sub(1) as u8
    }

    fn send_feedback_ack_snapshot(
        &mut self,
        now_us: u64,
        highest_packet_seq: u16,
        sack_bitmap: u64,
        clear_pending_flags: bool,
    ) -> StreamResult<bool> {
        let cc_snap = self.cc.snapshot();

        let mut flags = FeedbackFlags::NONE;
        let ltr_frame_id = if let Some(fid) = self.last_ltr_frame_id {
            flags |= FeedbackFlags::LTR_ACK_VALID;
            fid
        } else {
            0
        };
        if self.fec_recovered_pending {
            flags |= FeedbackFlags::FEC_RECOVERED;
        }
        if self.unrecoverable_pending {
            flags |= FeedbackFlags::REQUEST_LTR_RECOVERY;
        }
        if self.keyframe_requested_pending {
            flags |= FeedbackFlags::REQUEST_KEYFRAME;
        }
        if cc_snap.state == BandwidthState::Overusing {
            flags |= FeedbackFlags::CONGESTION_WARNING;
        }

        let ack = FeedbackAck {
            highest_packet_seq,
            decode_queue_depth: self.visual_backlog(),
            flags,
            echo_capture_ts_us: self.last_echo_capture_ts_us,
            sack_bitmap,
            owd_gradient_us: cc_snap
                .smoothed_queue_us
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
                as i32,
            ltr_frame_id,
            ltr_slot_id: self.last_ltr_slot_id,
            recv_rate_kbps: (cc_snap.delivery_rate_bps / 1_000).min(u64::from(u32::MAX)) as u32,
        };

        let mut payload = [0u8; FEEDBACK_ACK_LEN];
        encode_feedback_ack_into(&ack, &mut payload)?;
        let seq = self.next_feedback_seq();
        let fid = self.next_feedback_frame_id();
        let hdr = PacketHeader::new(
            PacketType::FeedbackAck,
            PacketFlags::EMPTY,
            self.config.stream_id,
            0,
            0,
            CodecMode::RawControl,
            seq,
            fid,
            0,
            1,
            0,
            now_us as u32,
        );
        if self.send_poll_control_packet(&hdr, &payload)? {
            // Clear pending feedback flags ONLY after the live ACK was actually enqueued so queue
            // saturation or pool exhaustion never silently drops recovery/keyframe requests.
            if clear_pending_flags {
                self.fec_recovered_pending = false;
                self.unrecoverable_pending = false;
                self.keyframe_requested_pending = false;
                self.packets_since_feedback = 0;
            }
            self.last_feedback_sent_us = now_us;
            self.last_acked_highest_seq = Some(highest_packet_seq);
            self.feedback_acks_sent += 1;
            return Ok(true);
        }
        Ok(false)
    }

    #[inline]
    fn next_feedback_seq(&mut self) -> u16 {
        let s = self.feedback_seq;
        self.feedback_seq = self.feedback_seq.wrapping_add(1);
        s
    }

    #[inline]
    fn next_feedback_frame_id(&mut self) -> u32 {
        let f = self.feedback_frame_id;
        self.feedback_frame_id = frame_id_wrapping_add(self.feedback_frame_id, 1);
        f
    }
}

impl Drop for UspReceiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Returns `true` if decoded dimensions `(w, h)` match `(target_w, target_h)` either exactly
/// or with standard H.264/HEVC/AV1 coding-unit alignment padding (`<= next_multiple_of(64)`).
#[inline]
fn is_ctu_padded_dimensions(w: u32, h: u32, target_w: u32, target_h: u32) -> bool {
    let max_w = target_w.checked_next_multiple_of(64).unwrap_or(target_w);
    let max_h = target_h.checked_next_multiple_of(64).unwrap_or(target_h);
    w >= target_w && h >= target_h && w <= max_w && h <= max_h
}

/// Scans sorted `blocks` for the earliest complete contiguous multi-block video chain
/// starting at `min_slice_id == 0` and ending on `end_of_frame == true`.
fn find_complete_video_chain(blocks: &[PendingVideoBlock]) -> Option<(usize, usize)> {
    let len = blocks.len();
    for start in 0..len {
        if blocks[start].min_slice_id != 0 {
            continue;
        }
        let base_ts = blocks[start].capture_ts_us;
        let base_codec = blocks[start].codec_mode;
        if blocks[start].end_of_frame {
            return Some((start, start));
        }
        let mut cur = start;
        while cur + 1 < len {
            let prev = &blocks[cur];
            let next = &blocks[cur + 1];
            if frame_id_diff(next.frame_id, prev.frame_id) != 1
                || next.capture_ts_us != base_ts
                || next.codec_mode != base_codec
            {
                break;
            }
            cur += 1;
            if next.end_of_frame {
                return Some((start, cur));
            }
        }
    }
    None
}

/// Checks whether all intermediate `END_OF_SLICE` boundaries `0..(slice_count - 1)` were observed
/// and form a valid strictly ascending partition of `0..data_k`.
fn has_complete_slice_bounds(sm: &SlotMeta, slice_count: u8, data_k: u8) -> bool {
    if slice_count <= 1 || data_k == 0 {
        return false;
    }
    let mut prev_end: Option<u8> = None;
    for (s, &recorded_end) in sm
        .slice_end_sym
        .iter()
        .enumerate()
        .take(usize::from(slice_count))
    {
        let end = if let Some(e) = recorded_end {
            e
        } else if s + 1 == usize::from(slice_count) {
            data_k - 1
        } else {
            return false;
        };
        if end >= data_k {
            return false;
        }
        if let Some(prev) = prev_end
            && end <= prev
        {
            return false;
        }
        prev_end = Some(end);
    }
    prev_end == Some(data_k - 1)
}

#[cfg(test)]
mod tests {
    mod display;
    mod pipeline;

    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use unbezel_stream_core::FecEncoder;
    use unbezel_stream_hw::{CpuFrameSurface, DecodeConfig, VideoCodec};
    use unbezel_stream_proto::encode_fec_symbol_len_into;
    use unbezel_stream_transport::{
        InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
    };

    #[derive(Debug)]
    struct CapturingDecoder {
        cfg: DecodeConfig,
        received_slices: Vec<(u8, u8, Vec<u8>)>,
    }

    impl HardwareVideoDecoder for CapturingDecoder {
        fn config(&self) -> &DecodeConfig {
            &self.cfg
        }

        fn is_hardware_accelerated(&self) -> bool {
            false
        }

        fn decode_slice(
            &mut self,
            slice: &EncodedSlice,
        ) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
            self.received_slices
                .push((slice.slice_id, slice.slice_count, slice.payload.clone()));
            let bgra = vec![0u8; (self.cfg.width * self.cfg.height * 4) as usize];
            let surface = Arc::new(CpuFrameSurface::from_bgra(
                self.cfg.width,
                self.cfg.height,
                bgra,
            )?);
            Ok(Some(DecodedFrame {
                frame_id: slice.frame_id,
                capture_ts_us: slice.capture_ts_us,
                decode_done_ts_us: monotonic_now_us(),
                decode_latency_us: 0,
                width: self.cfg.width,
                height: self.cfg.height,
                pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
                surface,
            }))
        }

        fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<DecodedFrame>> {
            Ok(Vec::new())
        }
    }

    fn make_raw_packet(hdr: &PacketHeader, payload: &[u8]) -> ReceivedPacket {
        let pool = unbezel_stream_transport::PacketPool::new(4, 1500);
        let mut buf = pool.try_acquire().unwrap();
        hdr.encode_into(&mut buf.as_full_mut()[..HEADER_LEN])
            .unwrap();
        buf.as_full_mut()[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
        buf.set_len(HEADER_LEN + payload.len());
        ReceivedPacket {
            buf,
            from: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            recv_at: Instant::now(),
        }
    }

    #[test]
    fn receiver_feedback_excludes_cursor_bursts_and_current_image() {
        let (client, _peer) = InMemoryQuicDatagramPair::connected(16, 1500);
        let wire = Arc::new(QuicDatagramFallback::new(
            client,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(64, 64, 60, StreamMode::SharpDesktop),
            wire,
            None,
        )
        .unwrap();
        for n in 0..6 {
            rx.ready_frames.push_back(ReceivedFrame::Cursor {
                capture_ts_us: n,
                recv_ts_us: 0,
                x: 0,
                y: 0,
                visible: true,
                shape_id: 0,
                shape: None,
            });
        }
        assert_eq!(rx.visual_backlog(), 0);
        for n in 0..6 {
            rx.ready_frames.push_back(ReceivedFrame::Desktop {
                frame_id: n,
                is_keyframe: false,
                capture_ts_us: n,
                complete_ts_us: 0,
                recovered_symbols: 0,
                blits_applied: 0,
                tiles_applied: 0,
            });
            assert_eq!(u32::from(rx.visual_backlog()), n);
        }
    }

    #[test]
    fn flushed_decoder_stops_advertising_an_old_ltr_on_the_wire() {
        use unbezel_stream_transport::QuicDatagramBackend;

        let (client, peer) = InMemoryQuicDatagramPair::connected(16, 1500);
        let wire = Arc::new(QuicDatagramFallback::new(
            client,
            QuicDatagramConfig::default(),
            None,
        ));
        let decoder = CapturingDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            received_slices: Vec::new(),
        };
        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo),
            wire,
            Some(Box::new(decoder)),
        )
        .unwrap();
        rx.cc.loss_tracker_mut().on_packet_seq(42);
        rx.last_ltr_frame_id = Some(7);
        rx.recover_from_video_decode_error(false, false, &HwError::InvalidInput("flush".into()));
        rx.maybe_send_periodic_feedback(true).unwrap();
        for attempt in 0..2 {
            let packet = peer.try_recv_datagram().unwrap().unwrap();
            let ack = unbezel_stream_proto::decode_feedback_ack(&packet[HEADER_LEN..]).unwrap();
            if attempt == 0 {
                assert!(ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME));
            }
            assert!(!ack.flags.contains(FeedbackFlags::LTR_ACK_VALID));
        }
    }

    #[test]
    fn stale_packet_cannot_clobber_active_slot_meta() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
        cfg.reassembler_slots = 16;
        let dec = CapturingDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            received_slices: Vec::new(),
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // Symbol 0 of active frame F = 16 (lands in ring slot 16 & 15 == 0).
        let mut sym0 = [0u8; 6];
        encode_fec_symbol_len_into(4, &mut sym0).unwrap();
        sym0[2..6].copy_from_slice(b"ABCD");
        let hdr_f16_s0 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME | PacketFlags::LTR_CANDIDATE,
            0,
            0,
            0,
            CodecMode::Hevc,
            100,
            16,
            0,
            2,
            0,
            1000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_f16_s0, &sym0))
            .unwrap();
        assert_eq!(rx.slot_meta[0].frame_id, 16);
        assert!(rx.slot_meta[0].is_keyframe);
        assert_eq!(rx.slot_meta[0].codec_mode, CodecMode::Hevc);

        // Inject a stale packet from F - slot_count = 0 (collides on slot_idx 0!) with conflicting
        // CodecMode::H264 and no keyframe/LTR flags: reassembler returns IgnoredStale and slot_meta
        // for active frame 16 must remain completely untouched!
        let hdr_stale_f0 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::END_OF_FRAME,
            0,
            0,
            3,
            CodecMode::H264,
            1,
            0,
            0,
            2,
            0,
            10,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_stale_f0, &sym0))
            .unwrap();
        assert_eq!(rx.slot_meta[0].frame_id, 16);
        assert_eq!(rx.slot_meta[0].codec_mode, CodecMode::Hevc);
        assert!(rx.slot_meta[0].is_keyframe);
        assert!(rx.slot_meta[0].is_ltr);
        assert_eq!(rx.slot_meta[0].max_slice_id, 0);

        // Complete frame 16 with symbol 1 and verify full frame decodes cleanly.
        let mut sym1 = [0u8; 6];
        encode_fec_symbol_len_into(4, &mut sym1).unwrap();
        sym1[2..6].copy_from_slice(b"EFGH");
        let hdr_f16_s1 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::Hevc,
            101,
            16,
            1,
            2,
            0,
            1000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_f16_s1, &sym1))
            .unwrap();
        assert_eq!(rx.video_frames_decoded, 1);
    }

    #[test]
    fn multi_slice_fec_recovery_missing_end_of_slice_falls_back_to_full_frame() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(64, 64, 60, StreamMode::UltraLowLatencyVideo);
        let dec = CapturingDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            received_slices: Vec::new(),
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // Build 2-slice frame (K=2, M=1): slice 0 = sym 0 (LOST!), slice 1 = sym 1, parity = sym 2.
        let mut data = [0u8; 12]; // 2 symbols x 6 bytes
        encode_fec_symbol_len_into(4, &mut data[0..6]).unwrap();
        data[2..6].copy_from_slice(b"SLC0");
        encode_fec_symbol_len_into(4, &mut data[6..12]).unwrap();
        data[8..12].copy_from_slice(b"SLC1");

        let mut parity = [0u8; 6];
        let mut fec = FecEncoder::new(2, 1).unwrap();
        fec.encode_parity_contiguous(&data, &mut parity, 2, 1, 6, 6)
            .unwrap();

        // Deliver ONLY slice 1 (sym 1) + parity (sym 2); sym 0 (slice 0 END_OF_SLICE) was dropped!
        let hdr_s1 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            1,
            CodecMode::Hevc,
            11,
            5,
            1,
            2,
            1,
            5000,
        );
        let hdr_p0 = PacketHeader::new(
            PacketType::FecParity,
            PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::Hevc,
            12,
            5,
            2,
            2,
            1,
            5000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_s1, &data[6..12]))
            .unwrap();
        rx.process_received_packet(&make_raw_packet(&hdr_p0, &parity))
            .unwrap();

        // FEC recovers sym 0 and falls back to full-frame Annex-B delivery (`SLC0SLC1`) without
        // silently dropping either slice!
        assert_eq!(rx.video_frames_decoded, 1);
        assert_eq!(rx.reassembler.stats().frames_fec_recovered, 1);
        assert_eq!(rx.frame_scratch, b"SLC0SLC1");
    }

    #[test]
    fn stale_delayed_hybrid_frame_is_dropped_without_corrupting_compositor() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(16, 16, 60, StreamMode::SharpDesktop);
        let mut rx = UspReceiver::with_transport(cfg, transport, None).unwrap();

        let make_solid_tile_payload = |bgra: [u8; 4]| -> Vec<u8> {
            let hdr = unbezel_stream_proto::DamageTileHeader {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                encoding: unbezel_stream_proto::TileEncoding::SolidFill,
                flags: unbezel_stream_proto::TileFlags::BGR_ORDER,
                payload_len: 4,
            };
            let mut out = vec![0u8; unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN + 4];
            hdr.encode_into(&mut out).unwrap();
            out[unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN..].copy_from_slice(&bgra);
            out
        };

        // Apply newer keyframe 10 (solid green).
        let green = [0x00, 0xFF, 0x00, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 10,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 1000,
            complete_ts_us: 1010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload(green),
        })
        .unwrap();
        assert_eq!(rx.desktop.next, Some(11));
        assert_eq!(&rx.compositor().unwrap().framebuffer()[..4], &green);

        // Now deliver a stale delayed older frame 8 (solid red): must be dropped cleanly without
        // overwriting green pixels OR rewinding `desktop.next`!
        let red = [0x00, 0x00, 0xFF, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 8,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 800,
            complete_ts_us: 1020,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload(red),
        })
        .unwrap();
        assert_eq!(rx.desktop.next, Some(11));
        assert_eq!(&rx.compositor().unwrap().framebuffer()[..4], &green);
    }

    #[derive(Debug)]
    struct StrictSliceMockDecoder {
        cfg: unbezel_stream_hw::DecodeConfig,
        fail_once_invalid_input: bool,
        observed_slices: Vec<(u8, u8)>,
    }

    impl HardwareVideoDecoder for StrictSliceMockDecoder {
        fn config(&self) -> &unbezel_stream_hw::DecodeConfig {
            &self.cfg
        }

        fn decode_slice(
            &mut self,
            slice: &EncodedSlice,
        ) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
            assert!(
                slice.slice_id < slice.slice_count,
                "slice_id {} must be < slice_count {}",
                slice.slice_id,
                slice.slice_count
            );
            self.observed_slices
                .push((slice.slice_id, slice.slice_count));
            if self.fail_once_invalid_input {
                self.fail_once_invalid_input = false;
                return Err(HwError::InvalidInput("corrupt annex-b slice".into()));
            }
            if slice.slice_id + 1 == slice.slice_count {
                let surface = Arc::new(
                    unbezel_stream_hw::CpuFrameSurface::from_bgra(16, 16, vec![0x77; 16 * 16 * 4])
                        .unwrap(),
                );
                return Ok(Some(DecodedFrame {
                    frame_id: slice.frame_id,
                    capture_ts_us: slice.capture_ts_us,
                    decode_done_ts_us: monotonic_now_us(),
                    decode_latency_us: 100,
                    width: 16,
                    height: 16,
                    pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
                    surface,
                }));
            }
            Ok(None)
        }

        fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<DecodedFrame>> {
            Ok(Vec::new())
        }

        fn is_hardware_accelerated(&self) -> bool {
            false
        }
    }

    #[test]
    fn decode_video_block_chain_handles_missing_final_end_of_slice_and_recovers_from_invalid_input()
    {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(16, 16, 60, StreamMode::HybridAdaptive);
        let dec = Box::new(StrictSliceMockDecoder {
            cfg: unbezel_stream_hw::DecodeConfig::low_latency(
                16,
                16,
                unbezel_stream_hw::VideoCodec::Hevc,
            ),
            fail_once_invalid_input: true,
            observed_slices: Vec::new(),
        });
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(dec)).unwrap();

        // Final block intentionally lacks `end_of_slice` while block 0 has `end_of_slice = true`:
        // previously `slice_count` was computed as `1` while `slice_idx` reached `1` -> panic/InvalidInput!
        let chain = vec![
            PendingVideoBlock {
                frame_id: 1,
                codec_mode: CodecMode::Hevc,
                capture_ts_us: 1000,
                complete_ts_us: 1050,
                min_slice_id: 0,
                is_keyframe: true,
                is_ltr: true,
                is_retransmit_hint: false,
                end_of_slice: true,
                end_of_frame: false,
                recovered_symbols: 0,
                payload: vec![0, 0, 0, 1, 0x40, 0x01],
            },
            PendingVideoBlock {
                frame_id: 2,
                codec_mode: CodecMode::Hevc,
                capture_ts_us: 1000,
                complete_ts_us: 1060,
                min_slice_id: 1,
                is_keyframe: true,
                is_ltr: true,
                is_retransmit_hint: false,
                end_of_slice: false,
                end_of_frame: true,
                recovered_symbols: 0,
                payload: vec![0, 0, 0, 1, 0x26, 0x01],
            },
        ];

        // First call hits `HwError::InvalidInput`: must recover cleanly (`Ok(())`) and request keyframe!
        rx.decode_video_block_chain(&chain)
            .expect("invalid slice must be recovered, not fatally abort receiver");
        assert!(rx.keyframe_requested_pending);
        assert_eq!(rx.video_frames_decoded, 0);

        // Second call decodes both slices cleanly with `slice_count == 2` (`(0,2)` and `(1,2)`).
        rx.keyframe_requested_pending = false;
        rx.decode_video_block_chain(&chain)
            .expect("second chain must decode cleanly");
        assert_eq!(rx.video_frames_decoded, 1);
        assert!(rx.deferred_video_surface.is_some());
    }

    fn video_receiver(decoder: Box<dyn HardwareVideoDecoder>) -> UspReceiver {
        let (client, _peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(16, 16, 60, StreamMode::UltraLowLatencyVideo);
        UspReceiver::with_transport(cfg, transport, Some(decoder)).unwrap()
    }

    /// What a hardware decoder needs to have kept for the next frame to decode.
    #[derive(Debug, Default)]
    struct Pictures {
        /// The previous frame.
        synced: bool,
        /// The confirmed reference that recovery frames build on.
        stored: bool,
    }

    /// Fails like a hardware decoder whenever a frame needs a picture it does not have.
    #[derive(Debug)]
    struct ReferenceMockDecoder {
        inner: StrictSliceMockDecoder,
        pictures: Arc<std::sync::Mutex<Pictures>>,
    }

    const ORDINARY: u8 = 1;
    const RECOVERY: u8 = 2;
    const KEYFRAME: u8 = 3;

    fn reference_receiver() -> (UspReceiver, Arc<std::sync::Mutex<Pictures>>) {
        let pictures = Arc::<std::sync::Mutex<Pictures>>::default();
        let rx = video_receiver(Box::new(ReferenceMockDecoder {
            inner: StrictSliceMockDecoder {
                cfg: DecodeConfig::low_latency(16, 16, VideoCodec::Hevc),
                fail_once_invalid_input: false,
                observed_slices: Vec::new(),
            },
            pictures: Arc::clone(&pictures),
        }));
        (rx, pictures)
    }

    impl HardwareVideoDecoder for ReferenceMockDecoder {
        fn config(&self) -> &DecodeConfig {
            self.inner.config()
        }

        fn decode_slice(
            &mut self,
            slice: &EncodedSlice,
        ) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
            {
                let mut pictures = self.pictures.lock().unwrap();
                match slice.payload.last() {
                    Some(&KEYFRAME) => {
                        *pictures = Pictures {
                            synced: true,
                            stored: true,
                        }
                    }
                    Some(&RECOVERY) => pictures.synced = pictures.stored,
                    _ => {}
                }
                if !pictures.synced {
                    return Err(HwError::Codec("missing reference".into()));
                }
            }
            self.inner.decode_slice(slice)
        }

        fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<DecodedFrame>> {
            Ok(Vec::new())
        }

        fn is_hardware_accelerated(&self) -> bool {
            false
        }
    }

    /// A frame of `kind`. Game frames are too large for one FEC block and arrive as several.
    fn video_frame(frame_id: u32, kind: u8, blocks: u8) -> Vec<PendingVideoBlock> {
        (0..blocks)
            .map(|n| PendingVideoBlock {
                frame_id: frame_id + u32::from(n),
                codec_mode: CodecMode::Hevc,
                capture_ts_us: frame_id * 1000,
                complete_ts_us: u64::from(frame_id) * 1000 + 50,
                min_slice_id: n,
                is_keyframe: kind == KEYFRAME,
                is_ltr: kind == KEYFRAME,
                is_retransmit_hint: kind == RECOVERY,
                end_of_slice: n + 1 == blocks,
                end_of_frame: n + 1 == blocks,
                recovered_symbols: 0,
                payload: vec![0, 0, 0, 1, 0x26, kind],
            })
            .collect()
    }

    #[test]
    fn failed_recovery_frame_spanning_blocks_asks_for_a_keyframe() {
        let (mut rx, pictures) = reference_receiver();
        rx.decode_video_block_chain(&video_frame(1, KEYFRAME, 2))
            .unwrap();
        assert!(rx.last_ltr_frame_id.is_some());

        *pictures.lock().unwrap() = Pictures::default();
        rx.decode_video_block_chain(&video_frame(3, ORDINARY, 2))
            .unwrap();
        assert!(rx.unrecoverable_pending && !rx.keyframe_requested_pending);

        rx.unrecoverable_pending = false;
        rx.decode_video_block_chain(&video_frame(5, RECOVERY, 2))
            .unwrap();
        assert!(
            rx.keyframe_requested_pending,
            "the same reference would fail again and freeze the picture"
        );
    }

    #[test]
    fn recovery_that_keeps_failing_ends_in_a_keyframe() {
        let (mut rx, _pictures) = reference_receiver();
        rx.decode_video_block_chain(&video_frame(1, KEYFRAME, 2))
            .unwrap();
        rx.request_video_recovery();
        assert!(!rx.keyframe_requested_pending);

        // A recovery frame that decodes starts the clock afresh.
        let long_ago = Instant::now().checked_sub(VIDEO_RECOVERY_LIMIT).unwrap();
        rx.video_recovery_since = Some(long_ago);
        rx.decode_video_block_chain(&video_frame(3, RECOVERY, 2))
            .unwrap();
        rx.request_video_recovery();
        assert!(!rx.keyframe_requested_pending);

        // Without one, the next failure past the limit escalates, once per limit.
        rx.video_recovery_since = Some(long_ago);
        rx.request_video_recovery();
        assert!(rx.keyframe_requested_pending);
        rx.keyframe_requested_pending = false;
        rx.request_video_recovery();
        assert!(!rx.keyframe_requested_pending);
    }

    fn make_solid_tile_payload_at(
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        bgra: [u8; 4],
    ) -> Vec<u8> {
        let hdr = unbezel_stream_proto::DamageTileHeader {
            x,
            y,
            width,
            height,
            encoding: unbezel_stream_proto::TileEncoding::SolidFill,
            flags: unbezel_stream_proto::TileFlags::BGR_ORDER,
            payload_len: 4,
        };
        let mut out = vec![0u8; unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN + 4];
        hdr.encode_into(&mut out).unwrap();
        out[unbezel_stream_proto::DAMAGE_TILE_HEADER_LEN..].copy_from_slice(&bgra);
        out
    }

    #[derive(Debug)]
    struct PaddedOrAsyncMockDecoder {
        cfg: DecodeConfig,
        out_width: u32,
        out_height: u32,
        fill_bgra: [u8; 4],
        async_queue: VecDeque<DecodedFrame>,
        delay_to_poll: bool,
    }

    impl PaddedOrAsyncMockDecoder {
        fn build_frame(&self, frame_id: u64, capture_ts_us: u64) -> DecodedFrame {
            let px_count = (self.out_width as usize) * (self.out_height as usize);
            let mut bgra = Vec::with_capacity(px_count * 4);
            for _ in 0..px_count {
                bgra.extend_from_slice(&self.fill_bgra);
            }
            let surface = Arc::new(
                CpuFrameSurface::from_bgra(self.out_width, self.out_height, bgra).unwrap(),
            );
            DecodedFrame {
                frame_id,
                capture_ts_us,
                decode_done_ts_us: monotonic_now_us(),
                decode_latency_us: 100,
                width: self.out_width,
                height: self.out_height,
                pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
                surface,
            }
        }
    }

    impl HardwareVideoDecoder for PaddedOrAsyncMockDecoder {
        fn config(&self) -> &DecodeConfig {
            &self.cfg
        }

        fn is_hardware_accelerated(&self) -> bool {
            true
        }

        fn decode_slice(
            &mut self,
            slice: &EncodedSlice,
        ) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
            let frame = self.build_frame(slice.frame_id, slice.capture_ts_us);
            if self.delay_to_poll {
                self.async_queue.push_back(frame);
                Ok(None)
            } else {
                Ok(Some(frame))
            }
        }

        fn poll_output(&mut self) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
            Ok(self.async_queue.pop_front())
        }

        fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<DecodedFrame>> {
            Ok(self.async_queue.drain(..).collect())
        }
    }

    #[test]
    fn delayed_video_output_cannot_rewind_a_desktop_after_wrap() {
        let (client, _peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive),
            transport,
            None,
        )
        .unwrap();
        let dec = PaddedOrAsyncMockDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            out_width: 64,
            out_height: 64,
            fill_bgra: [0, 0, 255, 255],
            async_queue: VecDeque::new(),
            delay_to_poll: true,
        };
        rx.handle_video_feed_outcome(
            0xff_fffe,
            VideoMeta {
                frame_id: 0xff_fffe,
                end_fid: 0xff_ffff,
                capture_ts_us: 100,
                recovered_symbols: 0,
                is_ltr_anchor: true,
                is_keyframe: true,
                is_resync: true,
            },
            VideoFeedOutcome::Queued,
        );
        assert_eq!(
            rx.desktop.next, None,
            "submission alone is not a decoded frame"
        );
        let green = [0, 255, 0, 255];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 0,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 200,
            complete_ts_us: 210,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 64, 64, green),
        })
        .unwrap();
        rx.handle_video_feed_outcome(
            1,
            VideoMeta {
                frame_id: 1,
                end_fid: 3,
                capture_ts_us: 300,
                recovered_symbols: 0,
                is_ltr_anchor: true,
                is_keyframe: true,
                is_resync: true,
            },
            VideoFeedOutcome::Queued,
        );
        rx.accept_video_output(dec.build_frame(0xff_fffe, 100));
        assert_eq!(rx.desktop.next, Some(1));
        assert!(rx.deferred_video_surface.is_none());
        assert_eq!(rx.ready_frames.len(), 1);
        assert_eq!(&rx.compositor().unwrap().framebuffer()[..4], &green);
        rx.accept_video_output(dec.build_frame(1, 300));
        assert_eq!(rx.desktop.next, Some(4));
    }

    #[test]
    fn corrupt_last_tile_rolls_back_the_entire_desktop_transaction() {
        let (client, _peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(64, 64, 60, StreamMode::SharpDesktop),
            transport,
            None,
        )
        .unwrap();
        let block = |fid, key, end, payload| PendingHybridFrame {
            frame_id: fid,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: key,
            end_of_frame: end,
            capture_ts_us: if key { 100 } else { 200 },
            complete_ts_us: 210,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload,
        };
        let green = [0, 255, 0, 255];
        let red = [0, 0, 255, 255];
        rx.enqueue_hybrid_frame(block(
            1,
            true,
            true,
            make_solid_tile_payload_at(0, 0, 64, 64, green),
        ))
        .unwrap();
        rx.ready_frames.clear();
        let clean = rx.compositor().unwrap().framebuffer().to_vec();
        rx.enqueue_hybrid_frame(block(
            2,
            false,
            false,
            make_solid_tile_payload_at(0, 0, 32, 32, red),
        ))
        .unwrap();
        assert_eq!(rx.compositor().unwrap().frame_view().pixels, clean);
        rx.enqueue_hybrid_frame(block(3, false, true, vec![0; 3]))
            .unwrap();
        assert!(rx.hybrid_desynced);
        assert!(rx.ready_frames.is_empty());
        assert_eq!(rx.compositor().unwrap().framebuffer(), clean);
        rx.enqueue_hybrid_frame(block(
            4,
            false,
            true,
            make_solid_tile_payload_at(0, 0, 32, 32, red),
        ))
        .unwrap();
        assert_eq!(rx.compositor().unwrap().framebuffer(), clean);
        rx.enqueue_hybrid_frame(block(
            5,
            true,
            true,
            make_solid_tile_payload_at(0, 0, 64, 64, red),
        ))
        .unwrap();
        assert!(rx.compositor().unwrap().framebuffer() == red.repeat(64 * 64));
    }

    #[test]
    fn padded_video_frame_seeds_compositor_before_settle_tiles() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        // Negotiated non-16-aligned width `126x64` while decoder outputs CTU-padded `128x64`.
        let cfg = ReceiverConfig::new(126, 64, 60, StreamMode::HybridAdaptive);
        let video_fill = [0x11, 0x22, 0x33, 0xFF];
        let dec = PaddedOrAsyncMockDecoder {
            cfg: DecodeConfig::low_latency(126, 64, VideoCodec::Hevc),
            out_width: 128,
            out_height: 64,
            fill_bgra: video_fill,
            async_queue: VecDeque::new(),
            delay_to_poll: false,
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        let hdr = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME | PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::Hevc,
            1,
            1,
            0,
            1,
            0,
            1000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr, &[0, 0, 0, 1, 0x26]))
            .unwrap();
        assert_eq!(rx.video_frames_decoded, 1);
        assert!(rx.deferred_video_surface.is_some());

        // Apply a top-left 16x16 SettleRefine patch: compositor must be seeded with the cropped
        // 126x64 video frame (zero uninitialized black pixels outside the patched tile!).
        let tile_color = [0xAA, 0xBB, 0xCC, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 2,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 2000,
            complete_ts_us: 2010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 16, 16, tile_color),
        })
        .unwrap();

        assert!(rx.compositor_has_base);
        let fb = rx.compositor().unwrap().framebuffer();
        // Pixel (0, 0) comes from the lossless tile.
        assert_eq!(&fb[0..4], &tile_color);
        // Pixel (125, 63) (bottom-right) must come from the seeded padded video frame, never black!
        let last_off = ((63 * 126) + 125) * 4;
        assert_eq!(&fb[last_off..last_off + 4], &video_fill);
    }

    #[test]
    fn async_video_decoder_poll_output_drains_frame_before_settle_tiles() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
        let video_fill = [0x40, 0x80, 0xC0, 0xFF];
        let dec = PaddedOrAsyncMockDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            out_width: 64,
            out_height: 64,
            fill_bgra: video_fill,
            async_queue: VecDeque::new(),
            delay_to_poll: true,
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        let hdr = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME
                | PacketFlags::LTR_CANDIDATE
                | PacketFlags::END_OF_SLICE
                | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::Hevc,
            1,
            7,
            0,
            1,
            0,
            7000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr, &[0, 0, 0, 1, 0x26]))
            .unwrap();
        // Async decoder returned Ok(None); frame sits pending in decoder queue.
        assert_eq!(rx.video_frames_decoded, 0);
        assert_eq!(rx.pending_video_meta.len(), 1);

        // A SettleRefine tile arrives before poll_frame: receiver must drain `poll_output()` first
        // so the delayed video frame seeds the compositor AND confirms LTR before the tile applies!
        let tile_color = [0x10, 0xF0, 0x20, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 8,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 8000,
            complete_ts_us: 8010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 16, 16, tile_color),
        })
        .unwrap();

        assert_eq!(rx.video_frames_decoded, 1);
        assert_eq!(rx.last_ltr_frame_id, Some(7));
        assert!(rx.compositor_has_base);
        let fb = rx.compositor().unwrap().framebuffer();
        assert_eq!(&fb[0..4], &tile_color);
        let bottom_right = ((63 * 64) + 63) * 4;
        assert_eq!(&fb[bottom_right..bottom_right + 4], &video_fill);
    }

    #[test]
    fn non_keyframe_tiles_without_base_or_with_incomplete_video_request_keyframe() {
        let (client_backend, server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let peer_transport = Arc::new(QuicDatagramFallback::new(
            server_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
        let dec = PaddedOrAsyncMockDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::Hevc),
            out_width: 64,
            out_height: 64,
            fill_bgra: [0x22, 0x44, 0x66, 0xFF],
            async_queue: VecDeque::new(),
            delay_to_poll: false,
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // Non-keyframe SettleRefine arriving before ANY video frame or hybrid keyframe must NOT
        // emit a partial black Desktop frame, and must request a keyframe immediately!
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 2,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 2000,
            complete_ts_us: 2010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 16, 16, [0xFF, 0xFF, 0xFF, 0xFF]),
        })
        .unwrap();
        assert!(rx.ready_frames.is_empty());
        assert!(!rx.compositor_has_base);
        assert!(rx.keyframe_requested_pending);
        let _ = peer_transport;

        // Seed compositor with a valid video frame, then inject an incomplete multi-block video
        // chunk (missing continuation block) and send a non-keyframe SettleRefine tile.
        rx.keyframe_requested_pending = false;
        let hdr_v = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME | PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::Hevc,
            5,
            3,
            0,
            1,
            0,
            3000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_v, &[0, 0, 0, 1, 0x26]))
            .unwrap();
        let _ = rx.ready_frames.pop_front();
        rx.pending_video_blocks.push(PendingVideoBlock {
            frame_id: 4,
            codec_mode: CodecMode::Hevc,
            capture_ts_us: 4000,
            complete_ts_us: 4010,
            min_slice_id: 0,
            is_keyframe: false,
            is_ltr: false,
            is_retransmit_hint: false,
            end_of_slice: false,
            end_of_frame: false,
            recovered_symbols: 0,
            payload: vec![1, 2, 3],
        });

        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 5,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 5000,
            complete_ts_us: 5010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 16, 16, [0x01, 0x02, 0x03, 0xFF]),
        })
        .unwrap();
        assert!(rx.pending_video_blocks.is_empty());
        assert!(rx.compositor_has_base);
        // FeedbackAck with REQUEST_KEYFRAME was transmitted on the wire.
        let mut ack_batch = Vec::new();
        let n = peer_transport.try_recv_batch(&mut ack_batch, 16).unwrap();
        assert!(n > 0);
        let saw_kf_req = ack_batch.iter().any(|p| {
            let b = p.buf.as_slice();
            decode_header(b).is_ok_and(|h| h.packet_type == PacketType::FeedbackAck)
                && unbezel_stream_proto::decode_feedback_ack(&b[HEADER_LEN..])
                    .is_ok_and(|ack| ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME))
        });
        assert!(
            saw_kf_req || rx.keyframe_requested_pending,
            "incomplete multi-block video before SettleRefine must trigger REQUEST_KEYFRAME"
        );
    }

    #[test]
    fn wan_relay_receiver_tolerates_wide_packet_reordering_without_false_loss() {
        let (rx_backend, _peer_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 30, StreamMode::SharpDesktop);
        cfg.cc.profile = LinkProfile::WanRelay;
        cfg.cc.loss_tracker.reorder_window = 64;
        let mut rx = UspReceiver::with_transport(cfg, rx_transport, None).unwrap();

        // Deliver packets with 24-packet out-of-order swaps (which exceeded the old LAN `.min(12)`
        // cap and triggered false loss / FEC storms over 600 ms proxy links).
        for batch in 0u16..4 {
            let base = batch * 32;
            for seq in (base + 16)..(base + 32) {
                rx.cc.loss_tracker_mut().on_packet_seq(seq);
            }
            for seq in base..(base + 16) {
                rx.cc.loss_tracker_mut().on_packet_seq(seq);
            }
        }
        assert_eq!(
            rx.stats().cc.loss_rate,
            0.0,
            "WanRelay receiver must absorb 16-packet proxy reordering with 0% false loss"
        );
    }

    #[derive(Debug)]
    struct TwoToneMockDecoder {
        cfg: DecodeConfig,
        top_bgra: [u8; 4],
        bottom_bgra: [u8; 4],
    }

    impl HardwareVideoDecoder for TwoToneMockDecoder {
        fn config(&self) -> &DecodeConfig {
            &self.cfg
        }
        fn is_hardware_accelerated(&self) -> bool {
            false
        }
        fn decode_slice(
            &mut self,
            slice: &EncodedSlice,
        ) -> unbezel_stream_hw::HwResult<Option<DecodedFrame>> {
            let (w, h) = (self.cfg.width, self.cfg.height);
            let mut bgra = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                let color = if y < h / 2 {
                    self.top_bgra
                } else {
                    self.bottom_bgra
                };
                for _ in 0..w {
                    bgra.extend_from_slice(&color);
                }
            }
            let surface = Arc::new(CpuFrameSurface::from_bgra(w, h, bgra).unwrap());
            Ok(Some(DecodedFrame {
                frame_id: slice.frame_id,
                capture_ts_us: slice.capture_ts_us,
                decode_done_ts_us: monotonic_now_us(),
                decode_latency_us: 50,
                width: w,
                height: h,
                pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
                surface,
            }))
        }
        fn flush(&mut self) -> unbezel_stream_hw::HwResult<Vec<DecodedFrame>> {
            Ok(Vec::new())
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn video_to_hybrid_reordered_damage_tile_before_blit_op_preserves_order() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(64, 64, 30, StreamMode::HybridAdaptive);
        let yellow = [0x00, 0xFF, 0xFF, 0xFF];
        let blue = [0xFF, 0x00, 0x00, 0xFF];
        let red = [0x00, 0x00, 0xFF, 0xFF];
        let dec = TwoToneMockDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::H264),
            top_bgra: yellow,
            bottom_bgra: blue,
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // Establish an earlier hybrid watermark at frame 10 -> desktop.next = 11.
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 10,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 1000,
            complete_ts_us: 1010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 64, 64, blue),
        })
        .unwrap();
        assert_eq!(rx.desktop.next, Some(11));

        // Now deliver a Video IDR at frame 15 (simulating a video burst spanning fids 11..=15):
        // top half = YELLOW, bottom half = BLUE. Watermark must advance to 16!
        let hdr_v = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME | PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::H264,
            10,
            15,
            0,
            1,
            0,
            15_000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_v, &[0, 0, 0, 1, 0x65]))
            .unwrap();
        assert_eq!(rx.desktop.next, Some(16));
        rx.ready_frames.clear();

        // Transition back to hybrid scroll (`BlitOp fid=16` copying top YELLOW -> bottom, followed
        // by `DamageTile fid=17` painting top RED), delivered OUT OF ORDER (`17` arrives first!).
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 17,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 16_000,
            complete_ts_us: 16_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 64, 32, red),
        })
        .unwrap();
        assert_eq!(
            rx.pending_hybrid.len(),
            1,
            "reordered DamageTile(17) must wait for BlitOp(16) instead of jumping ahead"
        );
        assert!(rx.ready_frames.is_empty());

        let mut blit_payload = Vec::new();
        crate::packetizer::encode_hybrid_blits(
            &[unbezel_stream_hybrid::scroll::BlitOp::new(
                0, 0, 0, 32, 64, 32,
            )],
            &mut blit_payload,
        )
        .unwrap();
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 16,
            codec_mode: CodecMode::BlitOps,
            is_keyframe: false,
            end_of_frame: false,
            capture_ts_us: 16_000,
            complete_ts_us: 16_020,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: blit_payload,
        })
        .unwrap();

        assert!(rx.pending_hybrid.is_empty());
        assert_eq!(rx.desktop.next, Some(18));
        assert!(matches!(
            rx.ready_frames.pop_front(),
            Some(ReceivedFrame::Desktop {
                blits_applied: 1,
                tiles_applied: 1,
                ..
            })
        ));
        let fb = rx.compositor().unwrap().framebuffer();
        // Top half painted RED by DamageTile(17); bottom half received YELLOW from BlitOp(16)!
        assert_eq!(&fb[0..4], &red);
        let bottom_off = (32 * 64) * 4;
        assert_eq!(&fb[bottom_off..bottom_off + 4], &yellow);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn missing_hybrid_blit_freezes_clean_canvas_and_recovers_on_video_idr() {
        let (client_backend, server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let peer_transport = Arc::new(QuicDatagramFallback::new(
            server_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 30, StreamMode::HybridAdaptive);
        cfg.cc.profile = LinkProfile::WanRelay;
        let green = [0x00, 0xFF, 0x00, 0xFF];
        let red = [0x00, 0x00, 0xFF, 0xFF];
        let dec = PaddedOrAsyncMockDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::H264),
            out_width: 64,
            out_height: 64,
            fill_bgra: green,
            async_queue: VecDeque::new(),
            delay_to_poll: false,
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // Seed compositor via Video IDR at fid=10 (solid GREEN) and drain it into compositor.
        let hdr_v0 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME
                | PacketFlags::LTR_CANDIDATE
                | PacketFlags::END_OF_SLICE
                | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::H264,
            1,
            10,
            0,
            1,
            0,
            10_000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_v0, &[0, 0, 0, 1, 0x65]))
            .unwrap();
        rx.flush_deferred_video_to_compositor();
        assert_eq!(&rx.compositor().unwrap().framebuffer()[0..4], &green);

        // Drain initial FeedbackAck.
        let mut ack_batch = Vec::new();
        let _ = peer_transport.try_recv_batch(&mut ack_batch, 16).unwrap();
        ack_batch.clear();

        // BlitOp(11) is lost in transit; orphaned DamageTile(12) arrives and ages past the 40ms
        // WAN reorder timeout -> receiver must freeze intact GREEN canvas and send REQUEST_KEYFRAME!
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 12,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 12_000,
            complete_ts_us: 12_010,
            recovered_symbols: 0,
            received_at: Instant::now()
                .checked_sub(Duration::from_millis(60))
                .expect("instant minus 60ms"),
            payload: make_solid_tile_payload_at(0, 0, 64, 64, red),
        })
        .unwrap();
        rx.flush_stale_hybrid_if_needed();
        assert!(rx.hybrid_desynced);
        assert_eq!(
            &rx.compositor().unwrap().framebuffer()[0..4],
            &green,
            "orphaned DamageTile after missing BlitOp must never overwrite clean canvas"
        );

        let n = peer_transport.try_recv_batch(&mut ack_batch, 16).unwrap();
        assert!(n > 0);
        let saw_kf_req = ack_batch.iter().any(|p| {
            let b = p.buf.as_slice();
            decode_header(b).is_ok_and(|h| h.packet_type == PacketType::FeedbackAck)
                && unbezel_stream_proto::decode_feedback_ack(&b[HEADER_LEN..])
                    .is_ok_and(|ack| ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME))
        });
        assert!(saw_kf_req, "missing BlitOp must emit REQUEST_KEYFRAME");

        // Subsequent non-keyframe deltas while desynced are suppressed cleanly.
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 13,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 13_000,
            complete_ts_us: 13_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 64, 64, red),
        })
        .unwrap();
        assert!(rx.hybrid_desynced);
        assert_eq!(&rx.compositor().unwrap().framebuffer()[0..4], &green);

        // Clean Video IDR(20) arrives -> clears desync and restores normal hybrid application!
        let hdr_v1 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME | PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::H264,
            2,
            20,
            0,
            1,
            0,
            20_000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_v1, &[0, 0, 0, 1, 0x65]))
            .unwrap();
        assert!(!rx.hybrid_desynced);
        assert_eq!(rx.desktop.next, Some(21));

        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 21,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 21_000,
            complete_ts_us: 21_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 16, 16, red),
        })
        .unwrap();
        assert_eq!(&rx.compositor().unwrap().framebuffer()[0..4], &red);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hybrid_adaptive_video_gap_and_evicted_hybrid_slot_trigger_recovery() {
        let (client_backend, server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let peer_transport = Arc::new(QuicDatagramFallback::new(
            server_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 30, StreamMode::HybridAdaptive);
        cfg.reassembler_slots = 4;
        let dec = PaddedOrAsyncMockDecoder {
            cfg: DecodeConfig::low_latency(64, 64, VideoCodec::H264),
            out_width: 64,
            out_height: 64,
            fill_bgra: [0x11, 0x22, 0x33, 0xFF],
            async_queue: VecDeque::new(),
            delay_to_poll: false,
        };
        let mut rx = UspReceiver::with_transport(cfg, transport, Some(Box::new(dec))).unwrap();

        // 1. Video IDR(1) sets `last_ltr_frame_id = Some(1)` and `last_completed_media_was_video = true`.
        let hdr_idr = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::KEYFRAME
                | PacketFlags::LTR_CANDIDATE
                | PacketFlags::END_OF_SLICE
                | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::H264,
            1,
            1,
            0,
            1,
            0,
            1000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_idr, &[0, 0, 0, 1, 0x65]))
            .unwrap();
        assert_eq!(rx.last_ltr_frame_id, Some(1));
        let mut acks = Vec::new();
        let _ = peer_transport.try_recv_batch(&mut acks, 16).unwrap();
        acks.clear();

        // 2. Skip video P-frame 2 and deliver P-frame 3 in HybridAdaptive: must detect gap > 1 and
        // immediately request LTR recovery within 1 RTT!
        let hdr_p3 = PacketHeader::new(
            PacketType::VideoSlice,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::H264,
            2,
            3,
            0,
            1,
            0,
            3000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_p3, &[0, 0, 0, 1, 0x41]))
            .unwrap();
        let _ = peer_transport.try_recv_batch(&mut acks, 16).unwrap();
        let saw_ltr_req = acks.iter().any(|p| {
            let b = p.buf.as_slice();
            decode_header(b).is_ok_and(|h| h.packet_type == PacketType::FeedbackAck)
                && unbezel_stream_proto::decode_feedback_ack(&b[HEADER_LEN..])
                    .is_ok_and(|ack| ack.flags.contains(FeedbackFlags::REQUEST_LTR_RECOVERY))
        });
        assert!(
            saw_ltr_req,
            "HybridAdaptive consecutive video gap > 1 must trigger immediate LTR recovery"
        );
        acks.clear();

        // 3. Partial incomplete hybrid BlitOp at fid=4 (data_k=2, only sym 0 arrives), then fid=8
        // evicts slot 0 (fid=4) from the 4-slot ring while `last_ltr_frame_id == Some(1)`:
        // must STILL mark `hybrid_desynced` and emit REQUEST_KEYFRAME (not merely LTR)!
        let hdr_partial_blit = PacketHeader::new(
            PacketType::BlitOp,
            PacketFlags::EMPTY,
            0,
            0,
            0,
            CodecMode::BlitOps,
            3,
            4,
            0,
            2,
            0,
            4000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_partial_blit, &[0; 16]))
            .unwrap();
        let hdr_evict = PacketHeader::new(
            PacketType::DamageTile,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::YCoCgRLossless,
            4,
            8,
            0,
            1,
            0,
            8000,
        );
        rx.process_received_packet(&make_raw_packet(
            &hdr_evict,
            &make_solid_tile_payload_at(0, 0, 16, 16, [0xAA, 0xBB, 0xCC, 0xFF]),
        ))
        .unwrap();
        assert!(rx.hybrid_desynced);
        let _ = peer_transport.try_recv_batch(&mut acks, 16).unwrap();
        let saw_kf_req = acks.iter().any(|p| {
            let b = p.buf.as_slice();
            decode_header(b).is_ok_and(|h| h.packet_type == PacketType::FeedbackAck)
                && unbezel_stream_proto::decode_feedback_ack(&b[HEADER_LEN..])
                    .is_ok_and(|ack| ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME))
        });
        assert!(
            saw_kf_req,
            "evicted incomplete hybrid BlitOp/DamageTile must emit REQUEST_KEYFRAME even with LTR active"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn mid_stream_resolution_change_drops_stale_pre_resize_blits_and_freezes_without_keyframe() {
        let (client_backend, server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let peer_transport = Arc::new(QuicDatagramFallback::new(
            server_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(128, 128, 30, StreamMode::SharpDesktop);
        let mut rx = UspReceiver::with_transport(cfg, transport, None).unwrap();

        let green = [0x10, 0xC0, 0x20, 0xFF];
        let blue = [0xE0, 0x30, 0x10, 0xFF];

        // 1. Seed 128x128 clean canvas at fid=1.
        let hdr_kf0 = PacketHeader::new(
            PacketType::DamageTile,
            PacketFlags::KEYFRAME | PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::YCoCgRLossless,
            1,
            1,
            0,
            1,
            0,
            1_000,
        );
        rx.process_received_packet(&make_raw_packet(
            &hdr_kf0,
            &make_solid_tile_payload_at(0, 0, 128, 128, green),
        ))
        .unwrap();
        assert_eq!(rx.resolution(), (128, 128));
        assert_eq!(&rx.compositor().unwrap().framebuffer()[0..4], &green);

        // Drain initial ACK.
        let mut acks = Vec::new();
        let _ = peer_transport.try_recv_batch(&mut acks, 16).unwrap();
        acks.clear();

        // 2. Deliver ControlSync::ResolutionChange -> 256x192 @ 1.5x starting at effective_fid=10.
        let mut ctrl_payload = [0u8; CONTROL_SYNC_LEN];
        encode_control_sync_into(
            &ControlSync::ResolutionChange {
                width: 256,
                height: 192,
                scale_factor_x100: 150,
                effective_frame_id: 10,
            },
            &mut ctrl_payload,
        )
        .unwrap();
        let hdr_ctrl = PacketHeader::new(
            PacketType::ControlSync,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::RawControl,
            2,
            10,
            0,
            1,
            0,
            10_000,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_ctrl, &ctrl_payload))
            .unwrap();
        assert_eq!(rx.resolution(), (256, 192));
        assert!((rx.source_scale_factor() - 1.5).abs() < 0.01);
        assert!(rx.awaiting_resolution_keyframe);
        assert!(!rx.hybrid_desynced);

        // 3. Stale late pre-resize BlitOp (fid=8 < 10) must be dropped silently without desyncing.
        let mut blit_buf = [0u8; unbezel_stream_proto::BLIT_OP_LEN];
        unbezel_stream_proto::encode_blit_op_into(
            &unbezel_stream_proto::BlitOp::new(0, 0, 0, 16, 128, 112),
            &mut blit_buf,
        )
        .unwrap();
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 8,
            codec_mode: CodecMode::BlitOps,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 8_000,
            complete_ts_us: 8_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: blit_buf.to_vec(),
        })
        .unwrap();
        assert!(!rx.hybrid_desynced);
        assert!(rx.awaiting_resolution_keyframe);

        // 4. Post-resize non-keyframe BlitOp at fid=10 (keyframe lost) must freeze canvas and
        // request REQUEST_KEYFRAME instead of blitting onto an unseeded resized canvas!
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 10,
            codec_mode: CodecMode::BlitOps,
            is_keyframe: false,
            end_of_frame: true,
            capture_ts_us: 10_000,
            complete_ts_us: 10_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: blit_buf.to_vec(),
        })
        .unwrap();
        assert!(rx.hybrid_desynced);
        let _ = peer_transport.try_recv_batch(&mut acks, 16).unwrap();
        let saw_kf_req = acks.iter().any(|p| {
            let b = p.buf.as_slice();
            decode_header(b).is_ok_and(|h| h.packet_type == PacketType::FeedbackAck)
                && unbezel_stream_proto::decode_feedback_ack(&b[HEADER_LEN..])
                    .is_ok_and(|ack| ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME))
        });
        assert!(
            saw_kf_req,
            "missing post-resize keyframe must emit REQUEST_KEYFRAME before applying any BlitOp"
        );

        // 5. Clean new-resolution keyframe (fid=11) clears desync and populates 256x192 canvas.
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 11,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 11_000,
            complete_ts_us: 11_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 256, 192, blue),
        })
        .unwrap();
        assert!(!rx.hybrid_desynced);
        assert!(!rx.awaiting_resolution_keyframe);
        assert_eq!(&rx.compositor().unwrap().framebuffer()[0..4], &blue);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dropped_resolution_change_control_sync_recovers_via_out_of_bounds_keyframe_request() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use unbezel_stream_hybrid::tile::FrameView as HybridFrameView;
        use unbezel_stream_transport::{
            PacketBuf, PacketPool, TelemetrySnapshot, TransportError, TransportKind,
        };

        #[derive(Debug)]
        struct DropFirstControlSyncTransport {
            inner: Arc<dyn MediaDatagramTransport>,
            drop_next_res_change: AtomicBool,
        }

        impl MediaDatagramTransport for DropFirstControlSyncTransport {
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
                let bytes = packet.as_slice();
                if let Ok(hdr) = decode_header(bytes)
                    && hdr.packet_type == PacketType::ControlSync
                    && decode_control_sync(&bytes[HEADER_LEN..])
                        .is_ok_and(|c| matches!(c, ControlSync::ResolutionChange { .. }))
                    && self.drop_next_res_change.swap(false, Ordering::AcqRel)
                {
                    return Ok(());
                }
                self.inner.send_packet(packet)
            }
            fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
                self.inner.try_recv_packet()
            }
            fn recv_packet_timeout(
                &self,
                timeout: Duration,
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
        let tx_drop = Arc::new(DropFirstControlSyncTransport {
            inner: tx_inner,
            drop_next_res_change: AtomicBool::new(true),
        });
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));

        let s_cfg = crate::SenderConfig::new(128, 128, 30, StreamMode::SharpDesktop);
        let r_cfg = ReceiverConfig::new(128, 128, 30, StreamMode::SharpDesktop);
        let mut sender = crate::UspSender::with_transport(
            s_cfg,
            Arc::clone(&tx_drop) as Arc<dyn MediaDatagramTransport>,
            None,
            None,
        )
        .unwrap();
        let mut receiver = UspReceiver::with_transport(
            r_cfg,
            rx_transport as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        let make_solid = |w: u32, h: u32, px: [u8; 4]| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for c in buf.as_chunks_mut::<4>().0 {
                *c = px;
            }
            buf
        };

        // 1. Seed 128x128 cleanly.
        let f0 = make_solid(128, 128, [0x22, 0x99, 0x33, 0xFF]);
        sender
            .send_desktop_frame(
                HybridFrameView::new(&f0, 128, 128, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                1_000,
            )
            .unwrap();
        assert!(
            receiver
                .poll_frame(Duration::from_millis(300))
                .unwrap()
                .is_some()
        );
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f0.as_slice());

        // 2. Sender grows to 256x192, but the first ControlSync::ResolutionChange is DROPPED!
        let f1 = make_solid(256, 192, [0xDD, 0x44, 0x22, 0xFF]);
        sender
            .send_desktop_frame(
                HybridFrameView::new(&f1, 256, 192, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                20_000,
            )
            .unwrap();

        // Receiver sees out-of-bounds tiles -> must freeze clean 128x128 canvas and emit REQUEST_KEYFRAME.
        let _ = receiver.poll_frame(Duration::from_millis(50)).unwrap();
        assert!(receiver.hybrid_desynced);
        assert_eq!(receiver.resolution(), (128, 128));
        assert_eq!(
            receiver.compositor().unwrap().framebuffer(),
            f0.as_slice(),
            "clean 128x128 canvas must stay frozen on out-of-bounds post-resize tiles"
        );

        // 3. Sender receives REQUEST_KEYFRAME, re-announces ControlSync::ResolutionChange + keyframe.
        let f2 = make_solid(256, 192, [0xEE, 0x55, 0x11, 0xFF]);
        let rep2 = sender
            .send_desktop_frame(
                HybridFrameView::new(&f2, 256, 192, HybridPixelFormat::Bgra8).unwrap(),
                &[],
                40_000,
            )
            .unwrap();
        assert!(rep2.is_keyframe);

        let rx2 = receiver.poll_frame(Duration::from_millis(500)).unwrap();
        assert!(rx2.is_some());
        assert!(!receiver.hybrid_desynced);
        assert_eq!(receiver.resolution(), (256, 192));
        assert_eq!(receiver.compositor().unwrap().framebuffer(), f2.as_slice());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dropped_resolution_change_on_shrink_in_hybrid_adaptive_resizes_and_requests_keyframe() {
        use unbezel_stream_hw::{CpuFrameSurface, DecodedFrame, PixelFormat as HwPixelFormat};

        let (rx_backend, peer_backend) = InMemoryQuicDatagramPair::connected(128, 1500);
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let peer_transport = Arc::new(QuicDatagramFallback::new(
            peer_backend,
            QuicDatagramConfig::default(),
            None,
        ));

        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(256, 192, 60, StreamMode::HybridAdaptive),
            rx_transport as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        // 1. Seed initial 256x192 compositor canvas.
        let green = [0x11, 0xCC, 0x22, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 1,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 1_000,
            complete_ts_us: 1_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 256, 192, green),
        })
        .unwrap();
        assert_eq!(rx.resolution(), (256, 192));
        assert_eq!(rx.compositor().unwrap().framebuffer().len(), 256 * 192 * 4);

        // 2. Simulate UDP ControlSync::ResolutionChange DROPPED on a shrink to 128x128:
        // a decoded 128x128 video keyframe arrives directly while compositor is still 256x192.
        let blue = [0xEE, 0x33, 0x11, 0xFF];
        let mut shrunk_bgra = vec![0u8; 128 * 128 * 4];
        for px in shrunk_bgra.as_chunks_mut::<4>().0 {
            *px = blue;
        }
        let surface = Arc::new(CpuFrameSurface::from_bgra(128, 128, shrunk_bgra.clone()).unwrap());
        let decoded = DecodedFrame {
            frame_id: 2,
            capture_ts_us: 20_000,
            decode_done_ts_us: 20_100,
            decode_latency_us: 100,
            width: 128,
            height: 128,
            pixel_format: HwPixelFormat::Bgra8,
            surface,
        };
        rx.finish_decoded_video_frame(
            VideoMeta {
                frame_id: 2,
                end_fid: 2,
                capture_ts_us: 20_000,
                recovered_symbols: 0,
                is_ltr_anchor: true,
                is_keyframe: true,
                is_resync: true,
            },
            decoded,
        );

        // Receiver MUST resize immediately to 128x128 (zero ghost strips) and arm REQUEST_KEYFRAME.
        assert_eq!(rx.resolution(), (128, 128));
        assert_eq!(rx.resolution_changes_applied(), 1);
        assert_eq!(rx.compositor().unwrap().width(), 128);
        assert_eq!(rx.compositor().unwrap().height(), 128);
        assert!(rx.keyframe_requested_pending);

        // Flushing deferred video surface must cleanly populate the resized 128x128 compositor
        // instead of silently dropping it.
        rx.flush_deferred_video_to_compositor();
        assert!(rx.compositor_has_base);
        assert_eq!(
            rx.compositor().unwrap().framebuffer(),
            shrunk_bgra.as_slice()
        );

        // Emitting feedback carries REQUEST_KEYFRAME so sender re-syncs exact scale/dimensions.
        rx.cc.loss_tracker_mut().on_packet_seq(1);
        rx.maybe_send_periodic_feedback(true).unwrap();
        let mut acks = Vec::new();
        let _ = peer_transport.try_recv_batch(&mut acks, 16).unwrap();
        let saw_kf_req = acks.iter().any(|p| {
            let b = p.buf.as_slice();
            decode_header(b).is_ok_and(|h| h.packet_type == PacketType::FeedbackAck)
                && unbezel_stream_proto::decode_feedback_ack(&b[HEADER_LEN..])
                    .is_ok_and(|ack| ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME))
        });
        assert!(
            saw_kf_req,
            "shrink detected from decoded video frame must request keyframe / ResolutionChange re-sync"
        );
    }

    #[test]
    fn reordered_older_resolution_change_never_rewinds_dimensions() {
        let (rx_backend, _peer_backend) = InMemoryQuicDatagramPair::connected(128, 1500);
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(128, 128, 60, StreamMode::SharpDesktop),
            rx_transport as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        let send_res_change =
            |rx: &mut UspReceiver, seq: u16, w: u16, h: u16, scale: u16, fid: u32| {
                let mut ctrl_payload = [0u8; CONTROL_SYNC_LEN];
                encode_control_sync_into(
                    &ControlSync::ResolutionChange {
                        width: w,
                        height: h,
                        scale_factor_x100: scale,
                        effective_frame_id: fid,
                    },
                    &mut ctrl_payload,
                )
                .unwrap();
                let hdr = PacketHeader::new(
                    PacketType::ControlSync,
                    PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
                    0,
                    0,
                    0,
                    CodecMode::RawControl,
                    seq,
                    fid,
                    0,
                    1,
                    0,
                    fid * 1_000,
                );
                rx.process_received_packet(&make_raw_packet(&hdr, &ctrl_payload))
                    .unwrap();
            };

        // Newer ResolutionChange (fid=20 -> 384x256 @ 2.0x) arrives FIRST.
        send_res_change(&mut rx, 1, 384, 256, 200, 20);
        assert_eq!(rx.resolution(), (384, 256));
        assert!((rx.source_scale_factor() - 2.0).abs() < 0.01);
        assert_eq!(rx.resolution_changes_applied(), 1);

        // Reordered older ResolutionChange (fid=10 -> 192x128 @ 1.0x) arrives BEFORE frame 20:
        // must be ignored so dimensions & scale never rewind!
        send_res_change(&mut rx, 2, 192, 128, 100, 10);
        assert_eq!(rx.resolution(), (384, 256));
        assert!((rx.source_scale_factor() - 2.0).abs() < 0.01);
        assert_eq!(rx.resolution_changes_applied(), 1);

        // Apply post-resize keyframe at fid=20 (clears min_resolution_frame_id).
        let blue = [0x10, 0x20, 0xEE, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 20,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 20_000,
            complete_ts_us: 20_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 384, 256, blue),
        })
        .unwrap();
        assert!(rx.min_resolution_frame_id.is_none());

        // Another reordered older ResolutionChange (fid=15 -> 256x192 @ 1.5x) arrives AFTER
        // frame 20 was applied: must STILL be rejected!
        send_res_change(&mut rx, 3, 256, 192, 150, 15);
        assert_eq!(rx.resolution(), (384, 256));
        assert!((rx.source_scale_factor() - 2.0).abs() < 0.01);
        assert_eq!(rx.resolution_changes_applied(), 1);
    }

    #[test]
    fn min_resolution_frame_id_clears_after_post_resize_frame_preventing_24bit_wraparound() {
        let (rx_backend, _peer_backend) = InMemoryQuicDatagramPair::connected(128, 1500);
        let rx_transport = Arc::new(QuicDatagramFallback::new(
            rx_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(128, 128, 60, StreamMode::SharpDesktop),
            rx_transport as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        // 1. Apply wire ResolutionChange at fid=10 -> min_resolution_frame_id armed.
        rx.apply_resolution_change(256, 192, 150, 10, Some(1))
            .unwrap();
        assert_eq!(rx.min_resolution_frame_id, Some(10));

        // 2. Post-resize keyframe at fid=10 applies and MUST clear min_resolution_frame_id.
        let green = [0x11, 0xAA, 0x22, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 10,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 10_000,
            complete_ts_us: 10_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 256, 192, green),
        })
        .unwrap();
        assert!(
            rx.min_resolution_frame_id.is_none(),
            "min_resolution_frame_id must clear once a post-resize frame is applied"
        );

        // 3. Simulate 24-bit half-space wraparound (~4.6h at 60 fps, where
        // `frame_id_diff(wrapped_fid, 10) < 0`): frames MUST NOT be dropped!
        // Advance through a legal intermediate keyframe. The entire span
        // exceeds half the serial space, but neither individual hop does.
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: 10 + (1 << 22),
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 500_000,
            complete_ts_us: 500_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 256, 192, green),
        })
        .unwrap();
        let wrapped_fid = (10u32 + (1u32 << 23) + 128) & 0x00FF_FFFF;
        assert!(frame_id_diff(wrapped_fid, 10) < 0);
        let red = [0x22, 0x33, 0xEE, 0xFF];
        rx.enqueue_hybrid_frame(PendingHybridFrame {
            frame_id: wrapped_fid,
            codec_mode: CodecMode::YCoCgRLossless,
            is_keyframe: true,
            end_of_frame: true,
            capture_ts_us: 900_000,
            complete_ts_us: 900_010,
            recovered_symbols: 0,
            received_at: Instant::now(),
            payload: make_solid_tile_payload_at(0, 0, 256, 192, red),
        })
        .unwrap();
        assert_eq!(
            &rx.compositor().unwrap().framebuffer()[0..4],
            &red,
            "frames after 24-bit wraparound must still apply once min_resolution_frame_id cleared"
        );
    }

    #[test]
    fn retransmitted_hybrid_symbol_does_not_skew_cc_owd_or_echo_ts() {
        let (client_backend, _server_backend) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            client_backend,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(16, 16, 60, StreamMode::SharpDesktop);
        cfg.cc.profile = LinkProfile::Lan;
        let mut rx = UspReceiver::with_transport(cfg, transport, None).unwrap();

        let base_ts = monotonic_now_us() as u32;
        // Prime clean baseline OWD with normal symbols of frames 0..=2.
        let tile = make_solid_tile_payload_at(0, 0, 16, 16, [0x10, 0x20, 0x30, 0xFF]);
        for i in 0u32..3 {
            let hdr = PacketHeader::new(
                PacketType::DamageTile,
                if i == 0 {
                    PacketFlags::KEYFRAME | PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME
                } else {
                    PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME
                },
                0,
                0,
                0,
                CodecMode::YCoCgRLossless,
                10 + i as u16,
                i,
                0,
                1,
                0,
                base_ts.wrapping_add(i * 100),
            );
            rx.process_received_packet(&make_raw_packet(&hdr, &tile))
                .unwrap();
        }
        let cc_before = rx.cc().snapshot();
        let echo_before = rx.last_echo_capture_ts_us;
        assert_ne!(cc_before.state, BandwidthState::Overusing);

        // Now ingest a 2-symbol frame (fid=3): sym 1 arrives normally, then sym 0 arrives as a
        // NACK retransmit with `RETRANSMIT_HINT`, a fresh `packet_seq = 50`, and a 50ms-stale
        // `capture_ts_us`!
        let mut sym0 = [0u8; 2 + 8];
        encode_fec_symbol_len_into(8, &mut sym0).unwrap();
        sym0[2..10].copy_from_slice(&tile[..8]);
        let mut sym1 = [0u8; 2 + 8];
        encode_fec_symbol_len_into(8, &mut sym1).unwrap();
        sym1[2..10].copy_from_slice(&tile[8..16]);

        let hdr_s1 = PacketHeader::new(
            PacketType::DamageTile,
            PacketFlags::END_OF_SLICE | PacketFlags::END_OF_FRAME,
            0,
            0,
            0,
            CodecMode::YCoCgRLossless,
            14,
            3,
            1,
            2,
            0,
            echo_before,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_s1, &sym1))
            .unwrap();

        let stale_capture_ts = echo_before.wrapping_sub(50_000); // 50 ms older!
        let hdr_retx_s0 = PacketHeader::new(
            PacketType::DamageTile,
            PacketFlags::RETRANSMIT_HINT,
            0,
            0,
            0,
            CodecMode::YCoCgRLossless,
            50,
            3,
            0,
            2,
            0,
            stale_capture_ts,
        );
        rx.process_received_packet(&make_raw_packet(&hdr_retx_s0, &sym0))
            .unwrap();

        let cc_after = rx.cc().snapshot();
        assert_eq!(rx.hybrid_frames_applied, 4);
        assert!(
            cc_after.smoothed_queue_us <= cc_before.smoothed_queue_us + 50.0,
            "RETRANSMIT_HINT packet must not inject artificial OWD spike: before={}, after={}",
            cc_before.smoothed_queue_us,
            cc_after.smoothed_queue_us
        );
        assert_ne!(cc_after.state, BandwidthState::Overusing);
        assert_eq!(
            rx.last_echo_capture_ts_us, echo_before,
            "RETRANSMIT_HINT must not rewind last_echo_capture_ts_us"
        );
        assert_eq!(
            rx.cc().loss_tracker().sack_snapshot().0,
            50,
            "SACK tracker must still advance to the retransmitted packet_seq"
        );
    }

    #[test]
    fn saturated_poll_feedback_preserves_pending_flags_until_enqueue_succeeds() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use unbezel_stream_transport::{
            PacketBuf, PacketPool, QuicDatagramBackend, ReceivedPacket, TelemetrySnapshot,
            TransportError, TransportKind,
        };

        #[derive(Debug)]
        struct GatedTransport {
            inner: Arc<QuicDatagramFallback<InMemoryQuicDatagramPair>>,
            reject: AtomicBool,
        }
        impl MediaDatagramTransport for GatedTransport {
            fn kind(&self) -> TransportKind {
                self.inner.kind()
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
            fn send_packet(&self, buf: PacketBuf) -> Result<(), TransportError> {
                if self.reject.load(Ordering::Relaxed) {
                    return Err(TransportError::QueueFull);
                }
                self.inner.send_packet(buf)
            }
            fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
                self.inner.try_recv_packet()
            }
            fn recv_packet_timeout(
                &self,
                timeout: Duration,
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

        let (rx_pair, peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let inner = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let gated = Arc::new(GatedTransport {
            inner,
            reject: AtomicBool::new(true),
        });
        let cfg = ReceiverConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut rx = UspReceiver::with_transport(
            cfg,
            Arc::clone(&gated) as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        // Prime loss tracker and arm ALL sticky/one-shot pending feedback flags.
        rx.cc.loss_tracker_mut().on_packet_seq(10);
        rx.fec_recovered_pending = true;
        rx.unrecoverable_pending = true;
        rx.keyframe_requested_pending = true;
        rx.poll_control_budget = Some((Instant::now() + HYBRID_NACK_SEND_BUDGET, false));

        // Saturated poll feedback attempt must stay bounded and MUST NOT lose pending flags!
        let t0 = Instant::now();
        rx.maybe_send_periodic_feedback(true).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(25));
        assert!(rx.fec_recovered_pending);
        assert!(rx.unrecoverable_pending);
        assert!(rx.keyframe_requested_pending);
        assert!(peer.try_recv_datagram().unwrap().is_none());

        // Once queue pressure clears, the next FeedbackAck carries ALL preserved flags and clears them.
        gated.reject.store(false, Ordering::Relaxed);
        rx.poll_control_budget = Some((Instant::now() + HYBRID_NACK_SEND_BUDGET, false));
        rx.maybe_send_periodic_feedback(true).unwrap();
        rx.poll_control_budget = None;

        let pkt = peer
            .try_recv_datagram()
            .unwrap()
            .expect("FeedbackAck must transmit once queue clears");
        let ack = unbezel_stream_proto::decode_feedback_ack(&pkt[HEADER_LEN..]).unwrap();
        assert!(ack.flags.contains(FeedbackFlags::FEC_RECOVERED));
        assert!(ack.flags.contains(FeedbackFlags::REQUEST_LTR_RECOVERY));
        assert!(ack.flags.contains(FeedbackFlags::REQUEST_KEYFRAME));
        assert!(!rx.fec_recovered_pending);
        assert!(!rx.unrecoverable_pending);
        assert!(!rx.keyframe_requested_pending);
    }

    #[test]
    fn urgent_packet_preempting_paced_bulk_burst_does_not_trigger_fake_loss() {
        let (rx_pair, _peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let cfg = ReceiverConfig::new(64, 64, 60, StreamMode::SharpDesktop);
        let mut rx =
            UspReceiver::with_transport(cfg, transport as Arc<dyn MediaDatagramTransport>, None)
                .unwrap();

        // Bulk video/hybrid packets 0..=15 arrive first.
        for seq in 0u16..=15 {
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
            rx.flush_deferred_urgent_seqs(10_000);
        }
        // Sender enqueues 180 bulk packets (seq 16..=195) into MicrosecondPacer, then urgent
        // AudioFrame / CursorShape / VideoRegionRect packets (196, 197, 198) bypass the pacer
        // and arrive while bulk 16..=195 are still draining!
        rx.record_urgent_packet_seq(196, 15_000);
        rx.record_urgent_packet_seq(197, 20_000);
        rx.record_urgent_packet_seq(198, 25_000);

        // Loss rate must remain 0% and highest_seq must stay at 15 (not jump +183 and mark 100+
        // in-flight packets permanently lost!).
        assert_eq!(rx.cc.loss_tracker().sack_snapshot().0, 15);
        assert_eq!(rx.cc.loss_tracker().total_lost(), 0);
        assert_eq!(rx.cc.loss_tracker().estimated_loss_rate(), 0.0);

        // Now all 180 paced bulk packets arrive sequentially.
        for seq in 16u16..=195 {
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
            rx.flush_deferred_urgent_seqs(40_000);
        }
        // Parked urgent seqs 196..=198 flush contiguously with zero loss!
        assert_eq!(rx.cc.loss_tracker().sack_snapshot().0, 198);
        assert_eq!(rx.cc.loss_tracker().total_lost(), 0);
        assert_eq!(rx.cc.loss_tracker().estimated_loss_rate(), 0.0);
        assert_eq!(rx.deferred_urgent_len, 0);

        // On an idle desktop (no bulk media), if urgent packet 199 is genuinely dropped and
        // 200..=202 arrive, expiring after 1.5s flushes them in order and records only seq 199.
        rx.record_urgent_packet_seq(200, 100_000);
        rx.record_urgent_packet_seq(201, 120_000);
        rx.record_urgent_packet_seq(202, 140_000);
        assert_eq!(rx.deferred_urgent_len, 3);
        rx.flush_deferred_urgent_seqs(2_000_000);
        assert_eq!(rx.deferred_urgent_len, 0);
        assert_eq!(rx.cc.loss_tracker().sack_snapshot().0, 202);
        let (_, sack) = rx.cc.loss_tracker().sack_snapshot();
        // seq 201 (bit 0) and 200 (bit 1) received; seq 199 (bit 2) missing; seq 198 (bit 3) received.
        assert_eq!(sack & 0b1111, 0b1011);
    }

    #[test]
    fn missing_audio_followed_by_100_parked_audio_and_resumed_video_only_loses_one() {
        use unbezel_stream_transport::QuicDatagramBackend;
        let (rx_pair, peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
        cfg.cc.loss_tracker.reorder_window = 64;
        let mut rx =
            UspReceiver::with_transport(cfg, transport as Arc<dyn MediaDatagramTransport>, None)
                .unwrap();

        // Prime up to seq 100 and emit baseline ACK.
        for seq in 0u16..=100 {
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
        }
        rx.emit_feedback_ack(50_000).unwrap();
        let _ = peer.try_recv_datagram().unwrap();

        // Genuine drop of audio seq 101, followed by 100 received audio frames (102..=201).
        for seq in 102u16..=201 {
            assert!(!rx.record_urgent_packet_seq(seq, 60_000 + u64::from(seq) * 5_000));
        }
        assert_eq!(rx.deferred_urgent_len, 100);

        // Video resumes at seq 202: replaying 102..=201 before admitting 202 must finalize ONLY
        // the single genuinely lost packet (101) — zero fabricated losses — AND emit overlapping
        // SACK checkpoints so the sender sees seq 101 missing!
        rx.replay_deferred_seqs_before(202, 600_000);
        rx.cc.loss_tracker_mut().on_packet_seq(202);
        rx.flush_deferred_urgent_seqs(600_000);
        rx.emit_feedback_ack(600_000).unwrap();

        assert_eq!(rx.deferred_urgent_len, 0);
        assert_eq!(rx.cc.loss_tracker().sack_snapshot().0, 202);
        assert_eq!(
            rx.cc.loss_tracker().total_lost(),
            1,
            "only the single genuinely dropped audio packet 101 should be counted lost"
        );

        // Feed every emitted FeedbackAck into a sender-side GilbertElliottTracker and verify the
        // sender also observes seq 101 lost without any >64-packet SACK window skip!
        let mut sender_tracker = unbezel_stream_core::GilbertElliottTracker::new(
            unbezel_stream_core::GilbertElliottConfig {
                reorder_window: 12,
                ..unbezel_stream_core::GilbertElliottConfig::default()
            },
        );
        for seq in 0u16..=100 {
            sender_tracker.on_packet_seq(seq);
        }
        let mut last_high = 100u16;
        let mut ack_count = 0usize;
        while let Some(raw) = peer.try_recv_datagram().unwrap() {
            let ack = unbezel_stream_proto::decode_feedback_ack(&raw[HEADER_LEN..]).unwrap();
            let jump = seq_diff(ack.highest_packet_seq, last_high);
            assert!(
                jump <= 64,
                "SACK checkpoint jump {jump} exceeded 64-bit window (last={last_high}, cur={})",
                ack.highest_packet_seq
            );
            for back in (1u16..=64).rev() {
                if ((ack.sack_bitmap >> (back - 1)) & 1) != 0 {
                    sender_tracker.on_packet_seq(ack.highest_packet_seq.wrapping_sub(back));
                }
            }
            sender_tracker.on_packet_seq(ack.highest_packet_seq);
            last_high = ack.highest_packet_seq;
            ack_count += 1;
        }
        assert!(
            ack_count >= 3,
            "expected overlapping <=32-step SACK checkpoints, got {ack_count}"
        );
        assert_eq!(
            sender_tracker.total_lost(),
            1,
            "sender must observe the exact 1 genuine lost audio packet across overlapping SACKs"
        );
    }

    #[test]
    fn blit_and_interactive_damage_tile_preempting_bulk_burst_do_not_fabricate_loss() {
        let (rx_pair, _peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
        cfg.cc.loss_tracker.reorder_window = 64;
        let mut rx =
            UspReceiver::with_transport(cfg, transport as Arc<dyn MediaDatagramTransport>, None)
                .unwrap();

        for seq in 0u16..=10 {
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
        }

        // Send a BlitOp (seq 95) and small interactive uncoded DamageTile (seq 96) that overtook
        // 84 queued bulk video packets (seq 11..=94), exceeding the 64-packet WAN reorder window.
        let make_pkt = |pkt_type: PacketType, seq: u16, fid: u32, payload: &[u8]| {
            let mut buf = rx.transport.pool().try_acquire().unwrap();
            let hdr = PacketHeader::new(
                pkt_type,
                PacketFlags::END_OF_FRAME,
                0,
                0,
                0,
                if pkt_type == PacketType::BlitOp {
                    CodecMode::BlitOps
                } else {
                    CodecMode::YCoCgRLossless
                },
                seq,
                fid,
                0,
                1,
                0,
                50_000,
            );
            unbezel_stream_proto::encode_header_into(&hdr, &mut buf.as_full_mut()[..HEADER_LEN])
                .unwrap();
            buf.as_full_mut()[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
            buf.set_len(HEADER_LEN + payload.len());
            ReceivedPacket {
                buf,
                from: "127.0.0.1:9000".parse().unwrap(),
                recv_at: Instant::now(),
            }
        };

        let blit_pkt = make_pkt(PacketType::BlitOp, 95, 1, &[0u8; 16]);
        let tile_pkt = make_pkt(PacketType::DamageTile, 96, 2, &[0u8; 64]);
        rx.process_received_packet(&blit_pkt).unwrap();
        rx.process_received_packet(&tile_pkt).unwrap();

        assert_eq!(rx.cc.loss_tracker().sack_snapshot().0, 10);
        assert_eq!(rx.cc.loss_tracker().total_lost(), 0);
        assert_eq!(rx.deferred_urgent_len, 2);

        // Bulk packets 11..=94 catch up -> 95 & 96 flush cleanly with zero loss.
        for seq in 11u16..=94 {
            rx.replay_deferred_seqs_before(seq, 80_000);
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
            rx.flush_deferred_urgent_seqs(80_000);
        }
        assert_eq!(rx.cc.loss_tracker().sack_snapshot().0, 96);
        assert_eq!(rx.cc.loss_tracker().total_lost(), 0);
        assert_eq!(rx.deferred_urgent_len, 0);
    }

    #[test]
    fn static_desktop_sustained_audio_after_one_loss_preserves_sender_loss_visibility() {
        use unbezel_stream_transport::QuicDatagramBackend;
        let (rx_pair, peer) = InMemoryQuicDatagramPair::connected(128, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
        cfg.cc.loss_tracker.reorder_window = 64;
        let mut rx =
            UspReceiver::with_transport(cfg, transport as Arc<dyn MediaDatagramTransport>, None)
                .unwrap();

        for seq in 0u16..=10 {
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
        }
        rx.emit_feedback_ack(10_000).unwrap();
        let _ = peer.try_recv_datagram().unwrap();

        // Drop audio seq 11, then receive 260 consecutive audio packets (12..=271) on an idle
        // desktop (overflowing the 256-slot parking table without any video packet arriving).
        for seq in 12u16..=271 {
            let _ = rx.record_urgent_packet_seq(seq, 20_000 + u64::from(seq) * 5_000);
        }
        rx.emit_feedback_ack(2_000_000).unwrap();

        let mut sender_tracker = unbezel_stream_core::GilbertElliottTracker::new(
            unbezel_stream_core::GilbertElliottConfig {
                reorder_window: 12,
                ..unbezel_stream_core::GilbertElliottConfig::default()
            },
        );
        for seq in 0u16..=10 {
            sender_tracker.on_packet_seq(seq);
        }
        let mut last_high = 10u16;
        while let Some(raw) = peer.try_recv_datagram().unwrap() {
            let ack = unbezel_stream_proto::decode_feedback_ack(&raw[HEADER_LEN..]).unwrap();
            let jump = seq_diff(ack.highest_packet_seq, last_high);
            assert!(
                jump <= 64,
                "static-desktop audio drain jumped {jump} > 64 packets"
            );
            for back in (1u16..=64).rev() {
                if ((ack.sack_bitmap >> (back - 1)) & 1) != 0 {
                    sender_tracker.on_packet_seq(ack.highest_packet_seq.wrapping_sub(back));
                }
            }
            sender_tracker.on_packet_seq(ack.highest_packet_seq);
            last_high = ack.highest_packet_seq;
        }
        assert_eq!(rx.cc.loss_tracker().total_lost(), 1);
        assert_eq!(
            sender_tracker.total_lost(),
            1,
            "sender must still observe static-desktop audio loss across >256 parked audio frames"
        );
    }

    #[test]
    fn out_of_order_expiry_replays_earlier_parked_packets_before_expired_seq() {
        let (rx_pair, _peer) = InMemoryQuicDatagramPair::connected(128, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
        cfg.cc.loss_tracker.reorder_window = 64;
        let mut rx =
            UspReceiver::with_transport(cfg, transport as Arc<dyn MediaDatagramTransport>, None)
                .unwrap();

        for seq in 0u16..=100 {
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
        }
        // Seq 101 is genuinely lost; seq 201 arrives first (t = 10_000), followed by 102..=200
        // arriving later (t = 500_000).
        assert!(!rx.record_urgent_packet_seq(201, 10_000));
        for seq in 102u16..=200 {
            assert!(!rx.record_urgent_packet_seq(seq, 500_000));
        }
        assert_eq!(rx.deferred_urgent_len, 100);

        // At t = 1_600_000, ONLY seq 201 has expired (>= 1.5 s). Flushing must release 102..=201
        // in ascending modular order so ONLY seq 101 is finalized lost (zero fabricated losses).
        rx.flush_deferred_urgent_seqs(1_600_000);
        assert_eq!(rx.deferred_urgent_len, 0);
        assert_eq!(rx.cc.loss_tracker().sack_snapshot().0, 201);
        assert_eq!(
            rx.cc.loss_tracker().total_lost(),
            1,
            "out-of-order expiry must replay 102..=200 before 201 and count only seq 101 lost"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn saturated_control_tx_preserves_sack_checkpoints_until_recovery() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use unbezel_stream_transport::{
            PacketBuf, PacketPool, QuicDatagramBackend, ReceivedPacket, TelemetrySnapshot,
            TransportError, TransportKind,
        };

        #[derive(Debug)]
        struct GatedControlTx {
            inner: Arc<QuicDatagramFallback<InMemoryQuicDatagramPair>>,
            reject: Arc<AtomicBool>,
        }
        impl MediaDatagramTransport for GatedControlTx {
            fn kind(&self) -> TransportKind {
                self.inner.kind()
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
            fn send_packet(&self, buf: PacketBuf) -> Result<(), TransportError> {
                if self.reject.load(Ordering::Relaxed) {
                    return Err(TransportError::QueueFull);
                }
                self.inner.send_packet(buf)
            }
            fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
                self.inner.try_recv_packet()
            }
            fn recv_packet_timeout(
                &self,
                timeout: Duration,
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

        let (rx_pair, peer) = InMemoryQuicDatagramPair::connected(128, 1500);
        let fallback = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let reject = Arc::new(AtomicBool::new(false));
        let transport: Arc<dyn MediaDatagramTransport> = Arc::new(GatedControlTx {
            inner: fallback,
            reject: Arc::clone(&reject),
        });
        let mut cfg = ReceiverConfig::new(64, 64, 60, StreamMode::HybridAdaptive);
        cfg.cc.loss_tracker.reorder_window = 64;
        let mut rx = UspReceiver::with_transport(cfg, transport, None).unwrap();

        for seq in 0u16..=100 {
            rx.cc.loss_tracker_mut().on_packet_seq(seq);
        }
        rx.emit_feedback_ack(50_000).unwrap();
        let _ = peer.try_recv_datagram().unwrap();

        // Drop audio seq 101, park 102..=201.
        for seq in 102u16..=201 {
            assert!(!rx.record_urgent_packet_seq(seq, 60_000 + u64::from(seq) * 5_000));
        }

        // Saturate control TX (within the poll control budget, matching production `poll()`)
        // while video seq 202 forces replay of 102..=201!
        reject.store(true, Ordering::Relaxed);
        rx.poll_control_budget = Some((Instant::now() + Duration::from_millis(5), false));
        rx.replay_deferred_seqs_before(202, 600_000);
        rx.cc.loss_tracker_mut().on_packet_seq(202);
        rx.flush_deferred_urgent_seqs(600_000);
        rx.emit_feedback_ack(600_000).unwrap();
        rx.poll_control_budget = None;
        assert!(peer.try_recv_datagram().unwrap().is_none());
        assert!(
            rx.pending_sack_len >= 3,
            "intermediate SACK checkpoints must be preserved while control TX is saturated"
        );

        // Control TX recovers: next feedback drains preserved checkpoints in FIFO order before
        // the live snapshot so the sender still observes seq 101 missing with <=64-pkt jumps.
        reject.store(false, Ordering::Relaxed);
        rx.poll_control_budget = Some((Instant::now() + HYBRID_NACK_SEND_BUDGET, false));
        rx.emit_feedback_ack(610_000).unwrap();
        rx.poll_control_budget = None;
        assert_eq!(rx.pending_sack_len, 0);

        let mut sender_tracker = unbezel_stream_core::GilbertElliottTracker::new(
            unbezel_stream_core::GilbertElliottConfig {
                reorder_window: 12,
                ..unbezel_stream_core::GilbertElliottConfig::default()
            },
        );
        for seq in 0u16..=100 {
            sender_tracker.on_packet_seq(seq);
        }
        let mut last_high = 100u16;
        let mut acks = 0usize;
        while let Some(raw) = peer.try_recv_datagram().unwrap() {
            let ack = unbezel_stream_proto::decode_feedback_ack(&raw[HEADER_LEN..]).unwrap();
            let jump = seq_diff(ack.highest_packet_seq, last_high);
            assert!(
                jump <= 64,
                "recovered SACK checkpoint jumped {jump} > 64 packets (last={last_high}, cur={})",
                ack.highest_packet_seq
            );
            for back in (1u16..=64).rev() {
                if ((ack.sack_bitmap >> (back - 1)) & 1) != 0 {
                    sender_tracker.on_packet_seq(ack.highest_packet_seq.wrapping_sub(back));
                }
            }
            sender_tracker.on_packet_seq(ack.highest_packet_seq);
            last_high = ack.highest_packet_seq;
            acks += 1;
        }
        assert!(acks >= 4);
        assert_eq!(
            sender_tracker.total_lost(),
            1,
            "sender must still observe the single lost audio packet after control TX saturation clears"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hybrid_roi_clears_on_fullscreen_video_skips_and_flushes_old_roi_before_switching() {
        let (w, h) = (256u32, 128u32);
        let (rx_pair, _peer) = InMemoryQuicDatagramPair::connected(128, 1500);
        let transport = Arc::new(QuicDatagramFallback::new(
            rx_pair,
            QuicDatagramConfig::default(),
            None,
        ));
        let mut rx = UspReceiver::with_transport(
            ReceiverConfig::new(w, h, 60, StreamMode::HybridAdaptive),
            transport as Arc<dyn MediaDatagramTransport>,
            None,
        )
        .unwrap();

        let make_solid_decoded = |b: u8, g: u8, r: u8| -> DecodedFrame {
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            for px in pixels.as_chunks_mut::<4>().0 {
                px[0] = b;
                px[1] = g;
                px[2] = r;
                px[3] = 255;
            }
            DecodedFrame {
                frame_id: 0,
                width: w,
                height: h,
                pixel_format: unbezel_stream_hw::PixelFormat::Bgra8,
                capture_ts_us: 0,
                decode_done_ts_us: 0,
                decode_latency_us: 100,
                surface: Arc::new(
                    unbezel_stream_hw::CpuFrameSurface::from_bgra(w, h, pixels).unwrap(),
                ),
            }
        };

        // Seed compositor with solid blue [200, 10, 10, 255] at fid=0 (`desktop.next = Some(1)`).
        let seed_bgra = {
            let mut p = vec![0u8; (w * h * 4) as usize];
            for px in p.as_chunks_mut::<4>().0 {
                px[0] = 200;
                px[1] = 10;
                px[2] = 10;
                px[3] = 255;
            }
            p
        };
        rx.compositor
            .as_mut()
            .unwrap()
            .apply_raw_rect(
                HybridRect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
                &seed_bgra,
                (w * 4) as usize,
            )
            .unwrap();
        rx.desktop.decoded(0, 0, true, true);
        rx.compositor_has_base = true;
        rx.compositor_sharp_valid = true;
        let gen0 = rx.compositor_generation();

        // 1. Stage Priority-0 ROI for fid=1 (left half [0..128]) AND preemptive ROI for fid=2
        //    (right half [128..256]) BEFORE fid=1 even finishes decoding!
        rx.stage_video_region_rect(1, true, false, 0, 0, 128, 128, 64, 1);
        rx.stage_video_region_rect(2, true, false, 128, 0, 128, 128, 64, 1);
        assert!(rx.hybrid_roi_mask().is_none());

        // Decode video fid=1 (solid green [10, 220, 10]) -> activates fid=1 ROI [0..128] only!
        rx.finish_decoded_video_frame(
            VideoMeta {
                frame_id: 1,
                end_fid: 1,
                capture_ts_us: 1000,
                recovered_symbols: 0,
                is_keyframe: true,
                is_resync: true,
                is_ltr_anchor: false,
            },
            make_solid_decoded(10, 220, 10),
        );
        assert_eq!(
            rx.hybrid_video_regions(),
            &[HybridRect {
                x: 0,
                y: 0,
                width: 128,
                height: 128,
            }]
        );
        assert!(rx.hybrid_roi_mask().is_some());

        // 2. Decode video fid=2 (solid red [10, 10, 230]) with shifted ROI [128..256]:
        //    must flush fid=1 (green) into compositor's OLD ROI [0..128] BEFORE switching!
        rx.finish_decoded_video_frame(
            VideoMeta {
                frame_id: 2,
                end_fid: 2,
                capture_ts_us: 2000,
                recovered_symbols: 0,
                is_keyframe: false,
                is_resync: false,
                is_ltr_anchor: false,
            },
            make_solid_decoded(10, 10, 230),
        );
        assert_eq!(
            rx.hybrid_video_regions(),
            &[HybridRect {
                x: 128,
                y: 0,
                width: 128,
                height: 128,
            }]
        );
        assert!(
            rx.compositor_generation() > gen0,
            "flushing old ROI before ROI switch must bump compositor_generation"
        );
        let fb = rx.compositor().unwrap().framebuffer();
        let p_left = (10 * w as usize + 10) * 4;
        assert_eq!(&fb[p_left..p_left + 3], &[10, 220, 10]);
        let p_right = (10 * w as usize + 200) * 4;
        assert_eq!(&fb[p_right..p_right + 3], &[200, 10, 10]);

        // 3. Full-screen video fid=3 arrives WITHOUT any matching VideoRegionRect (even if
        //    `clear_video_region_roi` was lost on the wire!): ROI must clear immediately AND
        //    subsequent flush must overwrite the entire compositor (`roi_only = false`).
        rx.finish_decoded_video_frame(
            VideoMeta {
                frame_id: 3,
                end_fid: 3,
                capture_ts_us: 3000,
                recovered_symbols: 0,
                is_keyframe: false,
                is_resync: false,
                is_ltr_anchor: false,
            },
            make_solid_decoded(90, 90, 90),
        );
        assert!(
            rx.hybrid_roi_mask().is_none(),
            "full-screen video without matching ROI batch must clear hybrid_roi_mask immediately"
        );
        assert!(!rx.compositor_sharp_valid);
        rx.flush_deferred_video_to_compositor();
        let fb_after = rx.compositor().unwrap().framebuffer();
        assert_eq!(&fb_after[p_left..p_left + 3], &[90, 90, 90]);
        assert_eq!(&fb_after[p_right..p_right + 3], &[90, 90, 90]);

        // 4. Re-arm sharp compositor at fid=4 (`desktop.next = Some(5)`), then skip fid=5 (e.g.
        //    dropped intermediate Desktop frame) and deliver ROI video fid=6: skipped desktop must
        //    invalidate `compositor_sharp_valid` and refuse to overlay stale sharp tiles!
        rx.desktop.decoded(4, 4000, true, true);
        rx.compositor_sharp_valid = true;
        rx.stage_video_region_rect(6, true, false, 0, 0, 128, 128, 64, 0);
        rx.finish_decoded_video_frame(
            VideoMeta {
                frame_id: 6,
                end_fid: 6,
                capture_ts_us: 6000,
                recovered_symbols: 0,
                is_keyframe: false,
                is_resync: false,
                is_ltr_anchor: false,
            },
            make_solid_decoded(40, 40, 200),
        );
        assert!(
            rx.hybrid_roi_mask().is_none(),
            "video frame skipping an unapplied desktop frame must not overlay stale compositor ROI"
        );
        assert!(!rx.compositor_sharp_valid);
    }
}
