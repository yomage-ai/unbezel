//! Public and crate-internal data types, protocol constants, negotiation helpers, and worker
//! lifecycle primitives for the USP streaming orchestration layer.

use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use unbezel_core::OrderedMutex;
use unbezel_platform::{EncodedVideoCodec, ScreenCapture};
use unbezel_proto::{DeviceId, DisplaySpec, MonitorRect};
use unbezel_stream::{
    BitDepth, ChromaFormat, CodecMode, StreamAccept, StreamCapabilities, StreamError, StreamMode,
    StreamOffer, TransportMode, VideoCodec, negotiate_stream_accept, wire_to_video_codec,
};
#[cfg(any(target_os = "ios", target_os = "android"))]
use unbezel_stream_hw::hardware_capabilities;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use unbezel_stream_hw::has_hardware_hevc_444_encoder;
use unbezel_stream_hw::{HwError, has_hardware_hevc_444_decoder, has_hardware_video_decoder};
use unbezel_stream_proto::StreamRejectReason;
use unbezel_stream_transport::{SAFE_ETHERNET_MTU, TransportError, TransportKind};
use unbezel_transport::PeerFingerprint;

use crate::control_writer::PeerControlTx;

use super::worker_stop::WorkerStop;

/// Re-exported USP streaming mode so downstream crates (e.g. `unbezel-app`) do not need direct
/// `unbezel-stream-proto` imports.
pub use unbezel_stream::StreamMode as UspStreamMode;

/// Maximum serialized control-plane payload size accepted in `StreamOffer` / `StreamAccept`.
pub(super) const MAX_NEGOTIATION_PAYLOAD_BYTES: usize = 64 * 1024;
/// Default max stream width when auto-negotiating over a WAN relay circuit (preserves crisp
/// native 2560×1440 QHD / 2560×1654 Retina pixels without blurry 1920 downscaling).
pub(crate) const WAN_RELAY_DEFAULT_MAX_WIDTH: u32 = 2560;
/// RTT threshold above which WAN relay streams default to 30 fps to prevent proxy/NAT queue bloat.
pub(super) const WAN_RELAY_HIGH_RTT_THRESHOLD_US: u64 = 80_000;
pub(super) const WAN_RELAY_HIGH_RTT_MAX_FPS: u32 = 30;
/// WAN relay congestion-control envelope tuned for sharp 2K/4K desktop text without UDP burst cliffs.
/// Low-RTT P2P WAN (< 40 ms, e.g. metro direct QUIC) starts at 12 Mbps so 1440p desktop frames
/// render crisply from frame 0 while high-RTT/relayed circuits start conservatively at 8 Mbps.
pub(super) const WAN_RELAY_LOW_RTT_THRESHOLD_US: u64 = 40_000;
pub(super) const WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS: u64 = 12_000_000;
pub(super) const WAN_RELAY_INITIAL_BITRATE_BPS: u64 = 8_000_000;
pub(super) const WAN_RELAY_MIN_BITRATE_BPS: u64 = 2_000_000;
pub(super) const WAN_RELAY_MAX_BITRATE_BPS: u64 = 32_000_000;
/// Microsecond pacer burst allowance on LAN/Wi-Fi (`2 ms`) so VBR/keyframe bursts smooth across
/// Wi-Fi AP buffers without ever throttling high-bitrate LAN streams.
pub(super) const PRODUCTION_LAN_PACER_BURST_US: u64 = 2_000;
/// Microsecond pacer burst allowance on WAN relay (`20 ms`) so coarse Windows OS timer ticks
/// (`15.6 ms`) never discard earned pacing credits or throttle throughput to 1 packet per tick.
pub(super) const WAN_RELAY_PACER_BURST_US: u64 = 20_000;
/// Responsive 4:4:4 `SettleRefine` batch cap on WAN relay (protected by TX queue backpressure in
/// `UspSender`) so static text converges to lossless clarity in ~0.5 s without queue overflow.
pub(super) const WAN_RELAY_SETTLE_DELAY_FRAMES: u16 = 6;
pub(super) const WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME: usize = 48;
/// Preserve one full 64x64 tile of progress per tick at the minimum WAN bitrate, then yield to
/// fresh input.
pub(super) const WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME: usize = 16 * 1024 + 16;
/// WAN relay receiver/sender packet reordering tolerance and FEC parity overhead ceiling.
pub(super) const WAN_RELAY_REORDER_WINDOW: u8 = 64;
pub(super) const WAN_RELAY_FEC_MAX_OVERHEAD_RATIO: f64 = 0.35;
pub(super) const WAN_RELAY_FEC_MAX_PARITY_M: u8 = 16;
/// Sender stops automatically if active video transmission gets zero receiver feedback for this long.
pub(super) const SENDER_FEEDBACK_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const SENDER_FEEDBACK_SILENCE_MIN_FRAMES: u32 = 10;
/// Negotiation timeout before an unanswered `StreamOffer` is cleaned up.
pub(super) const OFFER_NEGOTIATION_TTL: Duration = Duration::from_secs(10);
/// Telemetry push cadence (ensures UI metrics stay fresh even during 0-byte static idle periods).
pub(super) const TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum consecutive non-timeout capture errors before terminating the sender cleanly.
pub(super) const MAX_CONSECUTIVE_CAPTURE_ERRORS: u32 = 10;
/// Maximum consecutive transient send/receive errors before terminating an active USP session.
pub(super) const MAX_CONSECUTIVE_STREAM_ERRORS: u32 = 20;
/// Production UDP packet pool & ring capacity sized for 3440×1440 / 4K burst headroom.
pub(super) const PRODUCTION_UDP_POOL_CAPACITY: usize = 4096;
/// Production receiver reassembler ring slot capacity (power of two).
pub(super) const PRODUCTION_REASSEMBLER_SLOTS: usize = 64;
/// Progressive `SettleRefine` debounce delay in stationary frames (~167 ms @ 60 Hz).
pub(super) const PRODUCTION_SETTLE_DELAY_FRAMES: u16 = 10;
/// Progressive `SettleRefine` per-frame tile cap tuned so 3342×2160 / 3440×1440 screens settle
/// in ~0.3 s (~19 ticks) while keeping typical desktop settle batches within 1–2 FEC blocks.
pub(super) const PRODUCTION_MAX_SETTLE_TILES_PER_FRAME: usize = 96;
/// Strict per-frame wire byte cap (`128 KiB`) for LAN/Wi-Fi `SettleRefine` batches.
pub(super) const PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME: usize = 128 * 1024;
/// Sparse localized edits (typing, blinking cursor, status clock) touching at most this many
/// `64x64` tiles without scroll blits allow stationary lossy tiles to keep sharpening concurrently.
pub(super) const PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES: usize = 8;
/// How long to retain the latest captured frame during static idle so an immediate
/// `REQUEST_KEYFRAME` from the viewer can be served even when OS capture emits zero frames.
pub(super) const STATIC_IDLE_KEYFRAME_HOLD: Duration = Duration::from_secs(2);
/// Minimum spacing between static-idle keyframe resends to avoid duplicate-ACK floods.
pub(super) const STATIC_IDLE_KEYFRAME_RESEND_COOLDOWN: Duration = Duration::from_millis(80);
/// Default upper width cap for USP live streams (native 1080p, 2K, 3440×1440 ultrawide, and 4K).
pub const DEFAULT_USP_MAX_WIDTH: u32 = 3840;
/// Default upper long-edge cap for compact Phone Drawer streams (matches ~1:1 `HiDPI` drawer size
/// while cutting Android encode, UDP packetization, and Windows GPU readback bandwidth by ~55%).
pub const PHONE_DRAWER_DEFAULT_MAX_LONG_EDGE: u32 = 1280;
/// Maximum negotiated stream width in pixels.
pub(super) const MAX_STREAM_WIDTH: u32 = 3840;
/// Maximum negotiated stream height in pixels.
pub(super) const MAX_STREAM_HEIGHT: u32 = 2160;
/// Minimum negotiated even dimension in pixels.
pub(super) const MIN_STREAM_DIM: u32 = 64;
/// How long a flushed receiver hardware decoder is cached warm for instant reuse across reopen cycles.
pub(super) const RECEIVER_DECODER_CACHE_TTL: Duration = Duration::from_secs(300);
/// Conservative QUIC datagram MTU ceiling when falling back from raw UDP.
pub(super) const QUIC_FALLBACK_DEFAULT_MTU: usize = 1200;
/// How long to remember that direct UDP failed for a peer before retrying raw UDP.
pub(super) const UDP_UNREACHABLE_REMEMBER_TTL: Duration = Duration::from_secs(120);
/// Maximum queued raw QUIC fallback media datagrams buffered per peer session.
pub(super) const PEER_QUIC_MEDIA_QUEUE_CAPACITY: usize = 2048;
/// Per-packet buffer size for QUIC datagram fallback pools (`<= 1500 B` MTU, avoids 9 KiB jumbo waste).
pub(super) const PEER_QUIC_POOL_BUF_SIZE: usize = 2048;
/// Reserved QUIC datagram send-buffer headroom (`32 KiB`) kept free for KVM input and urgent ACKs
/// while pacing bulk video/settle datagrams over a shared `PeerSession`.
pub(super) const PEER_QUIC_URGENT_HEADROOM_BYTES: usize = 32 * 1024;
/// Upper cap (`64 KiB`, ~54 MTU datagrams) on unsent non-urgent media queued inside Quinn's 2 MiB
/// datagram send buffer so bursts remain visible to `tx_queue_len()`, `TxQueueWaitRing`, and
/// urgent audio/ACK preemption instead of accumulating an unmeasured multi-hundred-ms backlog.
pub(super) const PEER_QUIC_MAX_BUFFERED_BYTES: usize = 64 * 1024;
/// Ordered control-stream capability hint prefix indicating a relayed peer fell back to
/// `QuicDatagramFallback` for a given `session_id` (ignored harmlessly by older peers).
pub(crate) const USP_RELAY_QUIC_FALLBACK_PREFIX: &str = "__unbezel_usp_quic_fallback_v1__:";
/// Non-fatal rejection/stop reason sent when a speculative edge-approach prewarm arrives while
/// the sender's display is asleep (so accidental edge brushes never wake a sleeping monitor).
pub const USP_PREWARM_SKIPPED_DISPLAY_ASLEEP: &str = "prewarm_skipped_display_asleep";
/// Backward-compatible trailing extension magic appended to `WireStreamOfferPayload` ONLY when
/// optional flags (e.g. speculative edge prewarm) are set. Older `v0.3.17` receivers decode via
/// `postcard::from_bytes`, which ignores trailing bytes; newer receivers parse the trailer via
/// `decode_frame_with_remainder` and default missing trailers to `speculative_prewarm = false`.
const WIRE_OFFER_EXT_MAGIC: [u8; 4] = *b"UOE1";
const WIRE_OFFER_FLAG_PREWARM: u8 = 1 << 0;

/// Selects how [`crate::DeskHubRuntime`] acquires screen frames when acting as a USP sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UspCaptureMode {
    /// Production default: real OS hardware capture (`ScreenCaptureKit` on macOS, DXGI on Windows).
    /// Reports an explicit OS permission error when Screen Recording TCC is denied; falls back to
    /// [`Self::PlatformScreenCapture`] only when hardware capture is unsupported on the host OS.
    #[default]
    Native,
    /// Polls the runtime's [`ScreenCapture`] trait and decodes PNG into BGRA8 frames.
    PlatformScreenCapture,
    /// Deterministic zero-permission synthetic desktop capture (for CI & headless integration tests).
    Synthetic,
}

/// Parameters requested when initiating a USP live stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UspStreamRequest {
    /// Optional monotonic caller-assigned attempt ID for correlating `Started`/`Frame`/`Stopped`
    /// notifications across rapid Stop→Start or mode-switch transitions (`0` = unspecified).
    pub request_id: u64,
    /// Desired USP operating mode (`HybridAdaptive`, `UltraLowLatencyVideo`, or `SharpDesktop`).
    pub mode: StreamMode,
    /// Upper width cap in pixels (clamped to even dimensions >= 64).
    pub max_width: u32,
    /// Target frame rate in Hz (`1..=120`).
    pub target_fps: u32,
    /// Zero-based physical display index to capture (`0` = primary display, clamped to `0..=15`
    /// and carried in `StreamOffer::stream_id` for 100% wire compatibility).
    pub display_index: u32,
    /// Requests synchronized 5 ms 48 kHz stereo audio streaming alongside video.
    pub enable_audio: bool,
}

impl Default for UspStreamRequest {
    fn default() -> Self {
        Self {
            request_id: 0,
            mode: StreamMode::HybridAdaptive,
            max_width: DEFAULT_USP_MAX_WIDTH,
            target_fps: 60,
            display_index: 0,
            enable_audio: false,
        }
    }
}

/// Live USP telemetry snapshot surfaced to the desktop viewer and diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamTelemetrySnapshot {
    pub session_id: u64,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub rtt_us: u64,
    pub loss_pct: f32,
    pub fec_recovered: u64,
    pub idle_ratio: f32,
    pub mode_label: String,
    /// Time in microseconds spent preparing/converting the opaque RGBA8 viewer frame on the
    /// receiver worker thread (`0` if no frame has been prepared yet).
    #[serde(default)]
    pub frame_prep_us: u64,
    /// `true` when running over RFC 9221 QUIC unreliable datagram fallback instead of direct UDP.
    #[serde(default)]
    pub quic_fallback: bool,
    /// `true` when 5 ms low-latency audio streaming was negotiated for this session.
    #[serde(default)]
    pub audio_active: bool,
    /// Total decoded audio frames played (or muted-drained) in this session.
    #[serde(default)]
    pub audio_frames_rx: u64,
    /// Total PLC-synthesized audio frames recovered after packet drops.
    #[serde(default)]
    pub audio_plc_frames: u64,
    /// `true` when running over the zero-trust E2E-encrypted UDP relay (`UBRL`) for WAN traversal.
    #[serde(default)]
    pub relay_active: bool,
    /// `true` when the latest video frame arrived on a zero-copy GPU surface (`IOSurface` / D3D11).
    #[serde(default)]
    pub gpu_zero_copy: bool,
    /// `true` when GPU Contrast-Adaptive Sharpening (`FidelityFX CAS` over Metal) processed video.
    #[serde(default)]
    pub gpu_cas_active: bool,
    /// Hardware video decoder latency for the latest video frame in microseconds.
    #[serde(default)]
    pub decode_us: u64,
    /// Inter-frame arrival cadence on the receiver in microseconds.
    #[serde(default)]
    pub frame_interval_us: u64,
    /// 99th-percentile transport RTT in microseconds (`0` when unavailable).
    #[serde(default)]
    pub rtt_p99_us: u64,
    /// Completed visual events ready for presentation, excluding FEC fragments.
    #[serde(default)]
    pub visual_events: u64,
    /// Number of those events carrying a verified video or desktop keyframe.
    #[serde(default)]
    pub visual_keyframes: u64,
    /// Completed reassembly blocks, including multi-block frames. Retained for compatibility.
    #[serde(default)]
    pub frames_completed: u64,
    /// Cumulative incomplete frames evicted/dropped in this session.
    #[serde(default)]
    pub frames_dropped: u64,
    /// Negotiated video codec label (e.g. `"H264"`, `"HEVC"`, `"Hybrid"`).
    #[serde(default)]
    pub codec_label: String,
    /// Startup latency: `StreamOffer` sent -> `StreamAccept` received (ms).
    #[serde(default)]
    pub startup_offer_to_accept_ms: u64,
    /// Startup latency: `StreamOffer` sent -> first decoded visual frame ready (ms).
    #[serde(default)]
    pub startup_first_frame_ms: u64,
    /// Delivered CPU RGBA bitmap pixel width when pre-scaled off the UI thread (`0` = same as
    /// source `width` or presented directly via a native GPU layer).
    #[serde(default)]
    pub presented_width: u32,
    /// Delivered CPU RGBA bitmap pixel height when pre-scaled off the UI thread (`0` = same as
    /// source `height` or presented directly via a native GPU layer).
    #[serde(default)]
    pub presented_height: u32,
    /// Cumulative wire bytes received on the USP media transport in this session.
    #[serde(default)]
    pub rx_bytes: u64,
    /// Cumulative wire bytes transmitted on the USP media transport in this session.
    #[serde(default)]
    pub tx_bytes: u64,
}

impl StreamTelemetrySnapshot {
    /// Short label for the active datagram transport (`"UDP"`, `"Relay"`, or `"QUIC"`).
    pub const fn transport_label(&self) -> &'static str {
        if self.relay_active {
            "Relay"
        } else if self.quic_fallback {
            "QUIC"
        } else {
            "UDP"
        }
    }
}

/// Pre-converted alpha-preserving RGBA8 hardware cursor bitmap ready for zero-copy CPUI `Bitmap`.
#[derive(Debug, Clone)]
pub struct UspCursorShapeRgba {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Arc<[u8]>,
}

/// Decoupled hardware cursor position, visibility, and optional LRU-miss shape bitmap update.
#[derive(Debug, Clone)]
pub struct UspCursorUpdate {
    pub request_id: u64,
    pub session_id: u64,
    pub source: Option<DeviceId>,
    /// Cursor X coordinate in stream framebuffer pixels.
    pub x: i32,
    /// Cursor Y coordinate in stream framebuffer pixels.
    pub y: i32,
    pub visible: bool,
    /// Deterministic 64-bit shape cache identifier (`0` if unspecified).
    pub shape_id: u64,
    /// Present only on receiver shape cache miss (`None` for 16-byte move-only updates).
    pub shape: Option<UspCursorShapeRgba>,
}

/// Decoded live screen frame delivered by a USP receiver (tightly packed opaque RGBA8, zero PNG
/// roundtrip, zero extra copy into `cpui::Bitmap::from_rgba`).
#[derive(Debug, Clone)]
pub struct UspDecodedFrame {
    pub request_id: u64,
    pub session_id: u64,
    /// `None` for local encrypted UDP loopback self-test, `Some(peer_id)` for a remote peer.
    pub source: Option<DeviceId>,
    pub frame_id: u32,
    pub width: u32,
    pub height: u32,
    /// Pixel width of `rgba` (equals `width` when unscaled, the viewer's physical draw width when
    /// pre-scaled off the UI thread, or `0` when `rgba` is empty for zero-copy GPU layers).
    pub rgba_width: u32,
    /// Pixel height of `rgba` (equals `height` when unscaled, the viewer's physical draw height
    /// when pre-scaled off the UI thread, or `0` when `rgba` is empty for zero-copy GPU layers).
    pub rgba_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    /// Zero-based display index streamed (`0` = primary).
    pub display_index: u32,
    /// Virtual desktop logical X origin of the streamed display (`0.0` for primary/single display).
    pub logical_origin_x: f32,
    /// Virtual desktop logical Y origin of the streamed display (`0.0` for primary/single display).
    pub logical_origin_y: f32,
    /// Tightly packed opaque RGBA8 pixel data (`width * height * 4` bytes) ready for zero-copy
    /// handoff into `cpui::Bitmap::from_rgba`. Empty when `gpu_surface` carries a zero-copy GPU
    /// `IOSurface` directly to the native compositor.
    pub rgba: Arc<[u8]>,
    /// Backward-compatible alias sharing the exact same `Arc<[u8]>` pixel buffer (0 extra bytes /
    /// 0 extra copies) for legacy callers/tests checking `frame.bgra`.
    pub bgra: Arc<[u8]>,
    /// Optional zero-copy GPU display surface (e.g. sRGB BGRA8 `IOSurface`-backed `MacSurface`
    /// output by `MacMetalSurfacePresenter::compose_hybrid_cas_to_surface`), eliminating GPU->CPU
    /// readback and CPU bitmap downscaling when presented through a native `CALayer`.
    pub gpu_surface: Option<Arc<dyn unbezel_stream_hw::FrameSurface>>,
    pub telemetry: StreamTelemetrySnapshot,
}

/// Human-readable short transport label for telemetry display.
pub const fn transport_mode_label(mode: TransportMode) -> &'static str {
    match mode {
        TransportMode::RawUdp => "UDP",
        TransportMode::QuicDatagramFallback => "QUIC",
    }
}

/// Human-readable Chinese product label for a USP [`StreamMode`].
pub const fn stream_mode_label(mode: StreamMode) -> &'static str {
    match mode {
        StreamMode::HybridAdaptive => "混合自适应",
        StreamMode::UltraLowLatencyVideo => "极速视频",
        StreamMode::SharpDesktop => "锐利办公",
    }
}

pub(super) fn codec_mode_label(codec: CodecMode) -> &'static str {
    match codec {
        CodecMode::H264 => "H264",
        CodecMode::Hevc => "HEVC",
        CodecMode::Av1 => "AV1",
        CodecMode::YCoCgRLossless
        | CodecMode::BlitOps
        | CodecMode::Opus
        | CodecMode::RawControl => "Hybrid",
    }
}

pub(super) fn transport_kind_label(kind: TransportKind) -> &'static str {
    match kind {
        TransportKind::RawUdp => "UDP",
        TransportKind::QuicDatagram => "QUIC",
        TransportKind::EncryptedRelay => "Relay",
    }
}

/// Compact postcard-encoded payload carried inside `ControlMessage::StreamOffer::offer_bytes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WireStreamOfferPayload {
    pub(super) offer: StreamOffer,
    /// 256-bit CSPRNG nonce exchanged confidentially inside the mTLS 1.3 QUIC control stream.
    pub(super) session_nonce: [u8; 32],
    /// Sender peer's mTLS certificate SHA-256 fingerprint observed by the viewer.
    pub(super) sender_cert_fp: [u8; 32],
}

pub(super) fn encode_wire_stream_offer(
    payload: &WireStreamOfferPayload,
    speculative_prewarm: bool,
) -> Result<Vec<u8>, unbezel_proto::WireError> {
    let mut bytes = unbezel_proto::encode_frame(payload)?;
    if speculative_prewarm {
        bytes.extend_from_slice(&WIRE_OFFER_EXT_MAGIC);
        bytes.push(WIRE_OFFER_FLAG_PREWARM);
    }
    Ok(bytes)
}

pub(super) fn decode_wire_stream_offer(
    bytes: &[u8],
) -> Result<(WireStreamOfferPayload, bool), unbezel_proto::WireError> {
    let (payload, remainder) =
        unbezel_proto::decode_frame_with_remainder::<WireStreamOfferPayload>(bytes)?;
    let speculative_prewarm = remainder.len() > WIRE_OFFER_EXT_MAGIC.len()
        && remainder[..WIRE_OFFER_EXT_MAGIC.len()] == WIRE_OFFER_EXT_MAGIC
        && (remainder[WIRE_OFFER_EXT_MAGIC.len()] & WIRE_OFFER_FLAG_PREWARM) != 0;
    Ok((payload, speculative_prewarm))
}

pub(crate) fn offer_bytes_is_speculative_prewarm(bytes: &[u8]) -> bool {
    bytes.len() <= MAX_NEGOTIATION_PAYLOAD_BYTES
        && decode_wire_stream_offer(bytes).is_ok_and(|(_, is_prewarm)| is_prewarm)
}

/// Compact postcard-encoded payload carried inside `ControlMessage::StreamAccept::accept_bytes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WireStreamAcceptPayload {
    pub(super) accept: StreamAccept,
    pub(super) logical_width: u32,
    pub(super) logical_height: u32,
    pub(super) hardware_accelerated: bool,
}

/// Derives a 32-byte 0-RTT USP media exporter secret from authenticated peer identities,
/// the mTLS certificate binding, and the 256-bit CSPRNG session nonce carried over QUIC.
pub fn derive_usp_exporter_secret(
    viewer_device_id: &str,
    sender_device_id: &str,
    sender_cert_fp: &[u8; 32],
    session_id: u64,
    usp_session_id: &[u8; 16],
    session_nonce: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key("EXPORTER-unbezel-usp-v1-control-0rtt");
    hasher.update(&(viewer_device_id.len() as u32).to_le_bytes());
    hasher.update(viewer_device_id.as_bytes());
    hasher.update(&(sender_device_id.len() as u32).to_le_bytes());
    hasher.update(sender_device_id.as_bytes());
    hasher.update(sender_cert_fp);
    hasher.update(&session_id.to_le_bytes());
    hasher.update(usp_session_id);
    hasher.update(session_nonce);
    *hasher.finalize().as_bytes()
}

/// Parameters needed by [`super::UspStreamManager::start_remote_offer`].
#[derive(Debug)]
pub(crate) struct RemoteOfferParams {
    pub(crate) viewer_id: DeviceId,
    pub(crate) target_peer: DeviceId,
    pub(crate) target_display: DisplaySpec,
    pub(crate) target_monitors: Vec<MonitorRect>,
    pub(crate) target_is_phone: bool,
    pub(crate) remote_addr: SocketAddr,
    pub(crate) remote_cert_fp: PeerFingerprint,
    pub(crate) initial_rtt_us: u64,
    pub(crate) request: UspStreamRequest,
    /// `true` for speculative edge-approach prewarms (`EdgeApproach` `progress >= 0.25`) so the
    /// sender suppresses display-wake calls if its monitor is asleep despite a stale viewer cache.
    pub(crate) speculative_prewarm: bool,
    pub(crate) reply: oneshot::Sender<Result<u64, String>>,
}

/// Parameters needed by [`super::UspStreamManager::handle_incoming_offer`].
#[derive(Debug)]
pub(crate) struct IncomingOfferParams {
    pub(crate) viewer_peer: DeviceId,
    pub(crate) viewer_ip: IpAddr,
    pub(crate) viewer_udp_port: u16,
    pub(crate) session_id: u64,
    pub(crate) offer_bytes: Vec<u8>,
    pub(crate) local_device_id: DeviceId,
    pub(crate) local_display: DisplaySpec,
    pub(crate) local_monitors: Vec<MonitorRect>,
    pub(crate) local_fingerprint: String,
    pub(crate) capture_mode: UspCaptureMode,
    pub(crate) screen_capture: Arc<dyn ScreenCapture>,
    pub(crate) control: PeerControlTx,
}

/// Outcome of starting a local encrypted UDP loopback USP stream.
#[derive(Debug)]
pub(crate) struct StartedLocalStream {
    pub(crate) session_id: u64,
    pub(crate) prev_remote_stop: Option<(DeviceId, u64)>,
}

/// Prepared outbound 0-RTT `StreamOffer` wire payload and bound UDP port.
#[derive(Debug)]
pub(crate) struct PreparedRemoteOffer {
    pub(crate) session_id: u64,
    pub(crate) udp_port: u16,
    pub(crate) offer_bytes: Vec<u8>,
    pub(crate) prev_remote_stop: Option<(DeviceId, u64)>,
    /// `true` when this offer carries a QUIC datagram fallback transport instead of direct UDP or
    /// `UBR3` relay (so the hub can hint the sender before sending `StreamOffer`).
    pub(crate) quic_fallback_only: bool,
}

/// Controls whether raw UDP socket binding is attempted first or skipped directly in favor of
/// `TransportMode::QuicDatagramFallback` or `TransportKind::EncryptedRelay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UdpBindPolicy {
    /// Attempt raw UDP media bind first; fall back to configured WAN Encrypted Relay or
    /// `QuicDatagramFallback` if UDP binding fails.
    PreferRawUdp,
    /// Skip raw UDP bind (e.g. symmetric NAT) and route E2E-encrypted USP over `wan_relay_server`.
    EncryptedRelayOnly,
    /// Skip raw UDP bind (e.g. direct UDP known blocked/unreachable) and negotiate
    /// `TransportMode::QuicDatagramFallback` directly.
    QuicFallbackOnly,
}

pub(super) type PendingSenderResize = Arc<OrderedMutex<Option<(u32, u32, Option<f32>)>>>;

pub(super) struct WorkerHandle {
    pub(super) stop: Arc<WorkerStop>,
    pub(super) threads: Vec<JoinHandle<()>>,
}

impl WorkerHandle {
    pub(super) fn signal_stop(&self) {
        self.stop.cancel();
    }

    pub(super) fn stop_and_join(mut self) {
        self.signal_stop();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }

    pub(super) fn stop_in_background(mut self) {
        self.signal_stop();
        let threads = std::mem::take(&mut self.threads);
        if threads.is_empty() {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("unbezel-usp-reaper".to_owned())
            .spawn(move || {
                for handle in threads {
                    let _ = handle.join();
                }
            });
    }
}

/// Held by every media worker for as long as it runs.
pub(super) struct WorkerCountGuard {
    workers: Arc<AtomicUsize>,
    _fine_timer: unbezel_platform::FineTimerGuard,
}

impl WorkerCountGuard {
    pub(super) fn new(workers: Arc<AtomicUsize>) -> Self {
        Self {
            workers,
            _fine_timer: unbezel_platform::FineTimerGuard::acquire(),
        }
    }
}

impl Drop for WorkerCountGuard {
    fn drop(&mut self) {
        self.workers.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct FinishFlagGuard(pub(super) Arc<AtomicBool>);

impl Drop for FinishFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Maximum time an incoming sender waits for a retiring sender on the same host to finish
/// unwinding and drop its capture source (`IDXGIOutputDuplication` / `SCStream`).
pub(super) const SENDER_CAPTURE_HANDOVER_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Completion fence signaled strictly after a retiring sender thread has dropped its capture source.
pub(super) struct WorkerExitSignal {
    exited: OrderedMutex<bool>,
    cvar: std::sync::Condvar,
}

impl WorkerExitSignal {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            exited: OrderedMutex::new(
                false,
                unbezel_core::LockRank::LEAF,
                "WorkerExitSignal::exited",
            ),
            cvar: std::sync::Condvar::new(),
        })
    }

    pub(super) fn mark_exited(&self) {
        let mut guard = self
            .exited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = true;
        drop(guard);
        self.cvar.notify_all();
    }

    pub(super) fn is_exited(&self) -> bool {
        *self
            .exited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits up to `max_wait` for the retiring worker to drop its capture source, returning
    /// `false` early if `stop` is cancelled on the incoming worker or `max_wait` elapses.
    pub(super) fn wait_until_exited_or_stopped(
        &self,
        stop: &WorkerStop,
        max_wait: std::time::Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + max_wait;
        let mut guard = self
            .exited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*guard {
            if stop.stopped() {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let slice = remaining.min(std::time::Duration::from_millis(20));
            let (next, _) = guard
                .wait_condvar_timeout(&self.cvar, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next;
        }
        true
    }
}

pub(super) struct WorkerExitGuard(pub(super) Arc<WorkerExitSignal>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.0.mark_exited();
    }
}

pub(super) fn is_error_stop_reason(reason: &str) -> bool {
    reason.starts_with("user_denied")
        || reason.starts_with("permission_revoked")
        || reason.starts_with("missing_os_permission")
        || reason.starts_with("stopped_by_host")
        || reason.contains("error")
        || reason.contains("failed")
        || reason.contains("denied")
}

pub(super) fn is_fatal_stream_error(err: &StreamError) -> bool {
    matches!(
        err,
        StreamError::Shutdown
            | StreamError::MissingVideoEncoder
            | StreamError::MissingVideoDecoder
            | StreamError::InvalidConfig(_)
            | StreamError::Transport(TransportError::Closed)
            | StreamError::Hw(HwError::PermissionDenied(_))
    )
}

pub(super) fn random_bytes_16() -> Result<[u8; 16], String> {
    let mut out = [0u8; 16];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| "OS CSPRNG failed generating USP session_id".to_owned())?;
    Ok(out)
}

pub(super) fn random_bytes_32() -> Result<[u8; 32], String> {
    let mut out = [0u8; 32];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| "OS CSPRNG failed generating USP session_nonce".to_owned())?;
    Ok(out)
}

/// Computes even, codec-safe `(stream_w, stream_h, logical_w, logical_h)` from a display spec.
///
/// Honors `HiDPI` `scale_factor` (e.g. macOS Retina `1512×982 @ 2×` -> native `3024×1964` pixels)
/// while keeping `logical_w`/`logical_h` aligned with the OS pointer coordinate space, and scales
/// both axes uniformly under `max_width` and `MAX_STREAM_HEIGHT` (`2160`) so aspect ratio is
/// preserved for 1080p, 2K, 3440×1440 ultrawide, 16:10 Retina, and 4K displays.
pub(super) fn compute_stream_dimensions(
    display: DisplaySpec,
    max_width: u32,
) -> (u32, u32, u32, u32) {
    let logical_w = display.pixel_width.max(1);
    let logical_h = display.pixel_height.max(1);
    let scale = if display.scale_factor.is_finite() && display.scale_factor > 1.0 {
        f64::from(display.scale_factor.clamp(1.0, 4.0))
    } else {
        1.0
    };
    let raw_w = (f64::from(logical_w) * scale)
        .round()
        .max(f64::from(MIN_STREAM_DIM));
    let raw_h = (f64::from(logical_h) * scale)
        .round()
        .max(f64::from(MIN_STREAM_DIM));
    let cap_w = f64::from(max_width.clamp(MIN_STREAM_DIM, MAX_STREAM_WIDTH));
    // For portrait displays (e.g. phones), treat `max_width` as the long-edge cap as well so
    // requesting `1280` for a compact Phone Drawer caps height to `1280` (not `2160`).
    let cap_h = if raw_h > raw_w {
        cap_w.min(f64::from(MAX_STREAM_HEIGHT))
    } else {
        f64::from(MAX_STREAM_HEIGHT)
    };

    // Uniform scale preserving aspect ratio whenever either width or height exceeds its cap.
    let fit_scale = (cap_w / raw_w).min(cap_h / raw_h).min(1.0);
    let scaled_w = (raw_w * fit_scale).round() as u32;
    let scaled_h = (raw_h * fit_scale).round() as u32;

    // Hardware video encoders require even dimensions >= 64.
    let even_w = (scaled_w & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_WIDTH);
    let even_h = (scaled_h & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_HEIGHT);
    (even_w, even_h, logical_w, logical_h)
}

/// Computes 16-aligned hardware-encoder-friendly `(stream_w, stream_h, logical_w, logical_h)` for
/// external pre-encoded mobile video streams (e.g. Android `MediaCodec` where `DisplaySpec`
/// already reports physical pixels and `scale_factor` is display density, NOT a multiplier).
pub(super) fn compute_external_encoded_dimensions(
    display: DisplaySpec,
    offer_max_dim: u32,
) -> (u32, u32, u32, u32) {
    let logical_w = display.pixel_width.max(1);
    let logical_h = display.pixel_height.max(1);
    let cap_long = offer_max_dim.clamp(640, 1920);
    let max_side = logical_w.max(logical_h).max(1);
    let scale = if max_side > cap_long {
        f64::from(cap_long) / f64::from(max_side)
    } else {
        1.0
    };
    let align16 = |v: f64, limit: u32| -> u32 {
        let rounded = (v.round() as u32).clamp(MIN_STREAM_DIM, limit);
        (rounded & !15).clamp(MIN_STREAM_DIM, limit)
    };
    let stream_w = align16(f64::from(logical_w) * scale, MAX_STREAM_WIDTH);
    let stream_h = align16(f64::from(logical_h) * scale, MAX_STREAM_HEIGHT);
    (stream_w, stream_h, logical_w, logical_h)
}

pub(super) fn compute_resized_stream_dims(raw_w: u32, raw_h: u32, max_width: u32) -> (u32, u32) {
    let cap_w = if max_width == 0 {
        MAX_STREAM_WIDTH
    } else {
        max_width.clamp(MIN_STREAM_DIM, MAX_STREAM_WIDTH)
    };
    let mut w = raw_w.clamp(MIN_STREAM_DIM, MAX_STREAM_WIDTH);
    let mut h = raw_h.clamp(MIN_STREAM_DIM, MAX_STREAM_HEIGHT);
    if w > cap_w {
        let ratio = f64::from(cap_w) / f64::from(w);
        w = cap_w;
        h = ((f64::from(h) * ratio).round() as u32).clamp(MIN_STREAM_DIM, MAX_STREAM_HEIGHT);
    }
    if h > MAX_STREAM_HEIGHT {
        let ratio = f64::from(MAX_STREAM_HEIGHT) / f64::from(h);
        h = MAX_STREAM_HEIGHT;
        w = ((f64::from(w) * ratio).round() as u32).clamp(MIN_STREAM_DIM, cap_w);
    }
    ((w & !1).max(MIN_STREAM_DIM), (h & !1).max(MIN_STREAM_DIM))
}

pub(super) fn resolve_display_selection(
    display: DisplaySpec,
    monitors: &[MonitorRect],
    requested_index: u32,
) -> (u32, DisplaySpec, f32, f32) {
    let idx = requested_index.min(15) as usize;
    if let Some(m) = monitors.get(idx)
        && m.width >= MIN_STREAM_DIM
        && m.height >= MIN_STREAM_DIM
    {
        let scale = if display.scale_factor.is_finite() && display.scale_factor >= 1.0 {
            display.scale_factor
        } else {
            1.0
        };
        let mut selected = display;
        selected.pixel_width = m.width;
        selected.pixel_height = m.height;
        selected.scale_factor = scale;
        return (idx as u32, selected, m.x as f32, m.y as f32);
    }
    (0, display, 0.0, 0.0)
}

pub(super) fn external_encoded_usp_capabilities(offer: &StreamOffer) -> StreamCapabilities {
    let mut caps = StreamCapabilities::desktop_default();
    caps.max_mtu = SAFE_ETHERNET_MTU as u16;
    caps.supports_jumbo_mtu = false;
    caps.supports_audio_opus = false;
    caps.supports_hardware_cursor = false;
    caps.supports_ltr = false;
    caps.supports_ltr_recovery = false;
    caps.supports_hdr = false;
    caps.max_slices_per_frame = 1;
    caps.supported_chroma_formats = vec![ChromaFormat::Yuv420];
    caps.supported_bit_depths = vec![BitDepth::Bit8];
    caps.supported_modes = vec![
        StreamMode::UltraLowLatencyVideo,
        StreamMode::HybridAdaptive,
        StreamMode::SharpDesktop,
    ];
    // Prefer universal low-latency H.264 (native HW decode on every macOS & Windows machine)
    // whenever the viewer offers H.264, falling back to HEVC only if H.264 was not offered.
    caps.supported_codecs = if offer
        .capabilities
        .supported_codecs
        .contains(&CodecMode::H264)
    {
        vec![CodecMode::H264]
    } else {
        vec![CodecMode::Hevc, CodecMode::H264]
    };
    caps
}

pub(super) const fn encoded_codec_to_wire(codec: EncodedVideoCodec) -> CodecMode {
    match codec {
        EncodedVideoCodec::H264 => CodecMode::H264,
        EncodedVideoCodec::Hevc => CodecMode::Hevc,
    }
}

pub(super) const fn encoded_codec_to_hw(codec: EncodedVideoCodec) -> VideoCodec {
    match codec {
        EncodedVideoCodec::H264 => VideoCodec::H264,
        EncodedVideoCodec::Hevc => VideoCodec::Hevc,
    }
}

pub(super) fn filter_supported_video_codecs(
    codecs: Vec<CodecMode>,
    supports_video: impl Fn(VideoCodec) -> bool,
) -> Vec<CodecMode> {
    codecs
        .into_iter()
        .filter(|c| match wire_to_video_codec(*c) {
            Some(vc) => supports_video(vc),
            None => true,
        })
        .collect()
}

pub(super) fn has_hw_video_codec(codecs: &[CodecMode]) -> bool {
    codecs.iter().any(|c| wire_to_video_codec(*c).is_some())
}

/// Coerces viewer-requested video modes to `SharpDesktop` (tile/hybrid lossless-sharp path) when
/// the local viewer advertises zero hardware video decoders (e.g. mobile builds or hosts without
/// HW decode) while supporting `SharpDesktop`, preventing `NoCommonCodec` rejections.
pub(super) fn resolve_viewer_offer_mode(
    requested: StreamMode,
    viewer_caps: &StreamCapabilities,
) -> StreamMode {
    if requested != StreamMode::SharpDesktop
        && !has_hw_video_codec(&viewer_caps.supported_codecs)
        && viewer_caps
            .supported_modes
            .contains(&StreamMode::SharpDesktop)
    {
        StreamMode::SharpDesktop
    } else {
        requested
    }
}

/// Negotiates a sender `StreamAccept` against `offer` and `local_caps`, gracefully falling back
/// to `StreamMode::SharpDesktop` (`YCoCgRLossless` hybrid tiles) when a peer without hardware
/// video codecs (such as a mobile client) requests `HybridAdaptive` or `UltraLowLatencyVideo`
/// while supporting `SharpDesktop` / `YCoCgRLossless`.
pub(super) fn negotiate_sender_stream_accept(
    offer: &StreamOffer,
    local_caps: &StreamCapabilities,
    provisional_port: u16,
) -> StreamAccept {
    let mut accept = negotiate_stream_accept(offer, local_caps, provisional_port);
    if accept.accepted {
        if accept.selected_transport == TransportMode::QuicDatagramFallback {
            accept.selected_chroma = ChromaFormat::Yuv420;
        }
        return accept;
    }
    let can_fallback_sharp = matches!(
        accept.reject_reason,
        Some(StreamRejectReason::NoCommonCodec | StreamRejectReason::UnsupportedMode)
    ) && offer.preferred_mode != StreamMode::SharpDesktop
        && local_caps
            .supported_modes
            .contains(&StreamMode::SharpDesktop)
        && (offer
            .capabilities
            .supported_modes
            .contains(&StreamMode::SharpDesktop)
            || offer
                .capabilities
                .supported_codecs
                .contains(&CodecMode::YCoCgRLossless));
    if !can_fallback_sharp {
        return accept;
    }
    let mut sharp_offer = offer.clone();
    sharp_offer.preferred_mode = StreamMode::SharpDesktop;
    negotiate_stream_accept(&sharp_offer, local_caps, provisional_port)
}

pub(super) fn recommended_lan_initial_bitrate_bps(
    width: u32,
    height: u32,
    fps: u32,
    chroma: ChromaFormat,
) -> u64 {
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    let mut bps = if pixels <= 1920 * 1080 {
        24_000_000u64
    } else if pixels <= 2560 * 1600 {
        36_000_000u64
    } else {
        50_000_000u64
    };
    if chroma == ChromaFormat::Yuv444 {
        bps = (bps * 4) / 3;
    }
    if fps > 60 {
        bps = (bps * 5) / 4;
    }
    bps.clamp(20_000_000, 100_000_000)
}

pub(super) fn local_usp_capabilities() -> StreamCapabilities {
    let mut caps = StreamCapabilities::desktop_default();
    caps.max_mtu = SAFE_ETHERNET_MTU as u16;
    caps.supports_jumbo_mtu = false;
    caps.supports_audio_opus = true;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        caps.supported_chroma_formats = if caps.supported_codecs.contains(&CodecMode::Hevc)
            && has_hardware_hevc_444_encoder()
        {
            vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420]
        } else {
            vec![ChromaFormat::Yuv420]
        };
    }
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        let hw = hardware_capabilities();
        let mut codecs = Vec::with_capacity(5);
        if hw.hevc_decode {
            codecs.push(CodecMode::Hevc);
        }
        if hw.h264_decode {
            codecs.push(CodecMode::H264);
        }
        codecs.push(CodecMode::YCoCgRLossless);
        codecs.push(CodecMode::BlitOps);
        if hw.low_latency_audio {
            codecs.push(CodecMode::Opus);
        }
        let has_video = hw.hevc_decode || hw.h264_decode;
        caps.supported_codecs = codecs;
        caps.supported_modes = if has_video {
            vec![
                StreamMode::HybridAdaptive,
                StreamMode::UltraLowLatencyVideo,
                StreamMode::SharpDesktop,
            ]
        } else {
            vec![StreamMode::SharpDesktop, StreamMode::HybridAdaptive]
        };
        caps.supported_chroma_formats = if hw.hevc_decode && hw.hevc_444_decode {
            vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420]
        } else {
            vec![ChromaFormat::Yuv420]
        };
        caps.supported_bit_depths = if hw.hevc_decode && hw.hevc_main10_decode {
            vec![BitDepth::Bit10, BitDepth::Bit8]
        } else {
            vec![BitDepth::Bit8]
        };
        caps.max_fps = hw.display_refresh_hz.clamp(60, 120) as u16;
        caps.supports_ltr = has_video;
        caps.supports_ltr_recovery = has_video;
        caps.supports_audio_opus = hw.low_latency_audio;
        caps.supports_cursor_overlay = hw.hardware_cursor_overlay;
        caps.supports_hardware_cursor = hw.hardware_cursor_overlay;
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "ios",
        target_os = "android"
    )))]
    {
        caps.supported_codecs = vec![CodecMode::YCoCgRLossless, CodecMode::BlitOps];
        caps.supported_modes = vec![StreamMode::SharpDesktop, StreamMode::HybridAdaptive];
        caps.supported_chroma_formats = vec![ChromaFormat::Yuv420];
        caps.supported_bit_depths = vec![BitDepth::Bit8];
        caps.supports_ltr_recovery = false;
    }
    caps
}

/// Capabilities advertised by the local viewer when initiating a `StreamOffer`.
///
/// Filters hardware video codecs against real host decoder availability so Windows hosts without
/// optional codec extensions (e.g. Microsoft HEVC Video Extensions) cleanly negotiate H.264, and
/// prioritizes full-resolution 4:4:4 chroma only when hardware HEVC 4:4:4 decode is verified.
pub(super) fn local_viewer_usp_capabilities() -> StreamCapabilities {
    let mut caps = local_usp_capabilities();
    caps.supported_codecs =
        filter_supported_video_codecs(caps.supported_codecs, has_hardware_video_decoder);
    caps.supported_chroma_formats =
        if caps.supported_codecs.contains(&CodecMode::Hevc) && has_hardware_hevc_444_decoder() {
            vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420]
        } else {
            vec![ChromaFormat::Yuv420]
        };
    caps
}

pub(super) fn hw_chroma_to_wire(chroma: unbezel_stream_hw::ChromaFormat) -> ChromaFormat {
    match chroma {
        unbezel_stream_hw::ChromaFormat::Yuv420 => ChromaFormat::Yuv420,
        unbezel_stream_hw::ChromaFormat::Yuv444 => ChromaFormat::Yuv444,
    }
}

pub(super) fn hw_bit_depth_to_wire(bit_depth: unbezel_stream_hw::BitDepth) -> BitDepth {
    match bit_depth {
        unbezel_stream_hw::BitDepth::Bit8 => BitDepth::Bit8,
        unbezel_stream_hw::BitDepth::Bit10 => BitDepth::Bit10,
    }
}
