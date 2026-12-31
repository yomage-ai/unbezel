//! 0-RTT USP (`unbezel-stream`) live screen streaming orchestration for [`crate::DeskHubRuntime`].
//!
//! Wires Unbezel's authenticated mTLS 1.3 QUIC control plane (`ControlMessage::StreamOffer` /
//! `StreamAccept` / `StreamStop` / `StreamRejected`) to encrypted UDP media transport
//! (`UspSender` / `UspReceiver`), supporting:
//! - True 0-RTT media key derivation bound to authenticated peer identities + 256-bit CSPRNG nonce.
//! - Strict permission enforcement identical to `CaptureScreen` (including live revocation).
//! - Real native capture & hardware encode/decode (`ScreenCaptureKit` + `VideoToolbox` on macOS,
//!   DXGI + Media Foundation on Windows) with clean OS permission error reporting and safe fallback.
//! - Local encrypted UDP loopback self-test (`target = None`).
//! - Deterministic thread & UDP socket teardown on `StreamStop`, disconnect, revocation, or shutdown.

use std::{
    collections::{HashMap, VecDeque},
    io::Cursor,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Condvar, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use bytes::Bytes;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_platform::{
    EncodedVideoCodec, EncodedVideoStreamConfig, EncodedVideoStreamHandle, ScreenCapture,
};
use unbezel_proto::{
    ControlMessage, DeviceId, DisplaySpec, ImageFormat, MonitorRect, ScreenCaptureRequest,
    decode_frame, encode_frame,
};
use unbezel_stream::{
    AudioConfig, BitDepth, ChromaFormat, CodecMode, CursorShape, LinkProfile,
    MediaDatagramTransport, PollMode, ReceivedFrame, ReceiverConfig, SenderConfig,
    SessionCredentials, StreamAccept, StreamCapabilities, StreamError, StreamMode, StreamOffer,
    TransportMode, UspReceiver, UspSender, VideoCodec, VsyncPllConfig, build_stream_offer,
    negotiate_stream_accept, video_codec_to_wire, wire_to_bit_depth, wire_to_chroma,
    wire_to_video_codec,
};
use unbezel_stream_hw::{
    AudioCaptureSource, AudioRenderSink, CaptureConfig, CapturedFrame, CpuFrameSurface,
    CursorCaptureConfig, CursorCaptureSource, DecodeConfig, EncodeConfig, HardwareVideoDecoder,
    HardwareVideoEncoder, HwError, HwResult, NullAudioRenderSink, PixelFormat,
    SyntheticAudioCaptureSource, SyntheticCaptureSource, SyntheticCursorSource, VideoCaptureSource,
    create_hardware_audio_capture, create_hardware_audio_renderer, create_hardware_capture,
    create_hardware_cursor_capture, create_hardware_decoder, create_hardware_encoder_with_ltr,
    has_hardware_hevc_444_decoder, has_hardware_hevc_444_encoder, has_hardware_video_decoder,
    monotonic_now_us,
};
use unbezel_stream_proto::StreamRejectReason;
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MicrosecondPacer, MtuConfig, NoopPacer, PacerHook, QuicDatagramBackend,
    QuicDatagramConfig, QuicDatagramFallback, QuicPacedTxConfig, RelayMediaTransport,
    RelayTransportConfig,
    SAFE_ETHERNET_MTU, SessionRole, TransportError, TransportKind, Ubr3MediaTransport,
    Ubr3TransportConfig, UdpMediaTransport, UdpTransportConfig, derive_relay_session_id,
};
use unbezel_transport::{PeerFingerprint, PeerSession, RelayControlEndpoint, RelayLease};

use crate::{
    control_writer::PeerControlTx,
    hub::HubNotification,
    log_store::UnbezelLogStore,
    telemetry::{
        TraceEventKind, UspDiagnosticsRegistry, UspSecondSample, UspStartupTiming,
        UspStreamDiagnostics,
    },
};

mod worker_stop;
use worker_stop::WorkerStop;

#[cfg(any(target_os = "windows", test))]
mod win_secure_capture;

#[cfg(test)]
mod contracts;
#[cfg(test)]
mod pipeline;
#[cfg(test)]
pub(crate) mod revocation;
#[cfg(test)]
mod sender_commit;

fn codec_mode_label(codec: CodecMode) -> &'static str {
    match codec {
        CodecMode::H264 => "H264",
        CodecMode::Hevc => "HEVC",
        CodecMode::Av1 => "AV1",
        CodecMode::YCoCgRLossless | CodecMode::BlitOps | CodecMode::Opus | CodecMode::RawControl => {
            "Hybrid"
        }
    }
}

fn transport_kind_label(kind: TransportKind) -> &'static str {
    match kind {
        TransportKind::RawUdp => "UDP",
        TransportKind::QuicDatagram => "QUIC",
        TransportKind::EncryptedRelay => "Relay",
    }
}

/// Re-exported USP streaming mode so downstream crates (e.g. `unbezel-app`) do not need direct
/// `unbezel-stream-proto` imports.
pub use unbezel_stream::StreamMode as UspStreamMode;

/// Process-level opt-in for zero-copy GPU surface delivery (`UspDecodedFrame::gpu_surface`) on
/// macOS desktop viewers, skipping GPU->CPU RGBA8 readback (`getBytes`) on `VideoToolbox -> Metal -> CALayer`.
static PREFER_GPU_SURFACE: AtomicBool = AtomicBool::new(false);

/// Enables or disables zero-copy GPU surface handoff on the USP receiver worker.
///
/// Defaults to `false` so headless tests, CLI callers, and non-macOS consumers continue receiving
/// populated CPU `rgba` buffers without change.
pub fn set_usp_prefer_gpu_surface(enabled: bool) {
    PREFER_GPU_SURFACE.store(enabled, Ordering::Release);
}

#[cfg(target_os = "macos")]
fn prefer_gpu_surface() -> bool {
    PREFER_GPU_SURFACE.load(Ordering::Acquire)
}

/// Presentation mode requested by the active desktop viewer for the USP receiver worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UspViewerPresentation {
    /// Deliver zero-copy GPU surfaces directly to the native OS compositor (`MacVideoLayerHost`
    /// `CALayer`) with zero GPU->CPU readback.
    NativeGpuLayer,
    /// Deliver pre-scaled opaque CPU RGBA8 bitmaps matched 1:1 to `(width, height)` physical draw
    /// pixels off the UI thread (using `FrameSurface::read_rgba_scaled_into` when supported or the
    /// persistent-pool fast fixed-point CPU scaler otherwise).
    CpuScaled { width: u32, height: u32 },
}

/// Minimum and maximum physical pixel dimensions accepted for off-UI-thread viewer pre-scaling.
const MIN_VIEWER_TARGET_DIM: u32 = 16;
const MAX_VIEWER_TARGET_DIM: u32 = 7680;
const MAX_VIEWER_TARGET_PIXELS: u64 = 7680 * 4320;
/// High-bit tag in `USP_VIEWER_PRESENTATION` selecting zero-copy native GPU layer presentation.
const VIEWER_PRESENTATION_NATIVE_GPU_BIT: u64 = 1u64 << 63;
/// Pixel threshold above which background CPU scaling parallelizes across persistent workers.
const PARALLEL_SCALE_MIN_PIXELS: usize = 512 * 1024;

/// Packed viewer presentation mode read lock-free by the USP receiver worker:
/// - `0` = unset / legacy default (respects `PREFER_GPU_SURFACE` and passes through source dims)
/// - `VIEWER_PRESENTATION_NATIVE_GPU_BIT` = explicit `NativeGpuLayer`
/// - `(w << 32) | h` (bit 63 clear, `w, h > 0`) = explicit `CpuScaled { width: w, height: h }`
static USP_VIEWER_PRESENTATION: AtomicU64 = AtomicU64::new(0);
static NEXT_VIEWER_PRESENTATION_OWNER: AtomicU64 = AtomicU64::new(1);
static VIEWER_PRESENTATION_OWNER: OnceLock<OrderedMutex<u64>> = OnceLock::new();
static SESSION_VIEWER_PRESENTATIONS: OnceLock<OrderedMutex<HashMap<u64, Arc<AtomicU64>>>> =
    OnceLock::new();

fn viewer_presentation_owner_lock() -> &'static OrderedMutex<u64> {
    VIEWER_PRESENTATION_OWNER
        .get_or_init(|| OrderedMutex::new(0, LockRank::LEAF, "usp_viewer_presentation_owner"))
}

fn session_viewer_presentations_lock() -> &'static OrderedMutex<HashMap<u64, Arc<AtomicU64>>> {
    SESSION_VIEWER_PRESENTATIONS.get_or_init(|| {
        OrderedMutex::new(
            HashMap::new(),
            LockRank::LEAF,
            "usp_session_viewer_presentations",
        )
    })
}

fn get_or_create_session_presentation_slot(session_id: u64) -> Arc<AtomicU64> {
    if session_id == 0 {
        return Arc::new(AtomicU64::new(0));
    }
    if let Ok(mut map) = session_viewer_presentations_lock().lock() {
        return Arc::clone(
            map.entry(session_id)
                .or_insert_with(|| Arc::new(AtomicU64::new(0))),
        );
    }
    Arc::new(AtomicU64::new(0))
}

/// Publishes an explicit receiver presentation mode (`NativeGpuLayer` or `CpuScaled`) scoped to
/// a single active USP `session_id` so multiple concurrent slide viewports on heterogeneous
/// monitors never clobber each other's off-UI-thread pre-scaling target.
pub fn set_usp_viewer_presentation_for_session(
    session_id: u64,
    presentation: UspViewerPresentation,
) {
    if session_id == 0 {
        return;
    }
    let packed = pack_viewer_presentation(Some(presentation));
    let slot = get_or_create_session_presentation_slot(session_id);
    slot.store(packed, Ordering::Release);
}

/// Clears the per-session viewer presentation override for `session_id` (zeroing the live
/// atomic slot so the receiver worker falls back immediately without detaching its shared `Arc`,
/// allowing subsequent `set_usp_viewer_presentation_for_session` updates during keep-warm reopen
/// or Slide<->Window handoff to take effect live on the running worker).
pub fn clear_usp_viewer_presentation_for_session(session_id: u64) {
    if session_id == 0 {
        return;
    }
    if let Ok(map) = session_viewer_presentations_lock().lock()
        && let Some(slot) = map.get(&session_id)
    {
        slot.store(0, Ordering::Release);
    }
}

/// Removes and zeroes the per-session presentation slot for `session_id` once the session has
/// permanently ended (stop/fail/prune/shutdown/worker-exit) so map entries never leak.
pub(crate) fn remove_usp_viewer_presentation_slot(session_id: u64) {
    if session_id == 0 {
        return;
    }
    if let Ok(mut map) = session_viewer_presentations_lock().lock()
        && let Some(slot) = map.remove(&session_id)
    {
        slot.store(0, Ordering::Release);
    }
}

/// Returns the per-session presentation override configured for `session_id`, if any.
pub fn usp_viewer_presentation_for_session(session_id: u64) -> Option<UspViewerPresentation> {
    if session_id == 0 {
        return None;
    }
    let packed = session_viewer_presentations_lock()
        .lock()
        .ok()
        .and_then(|map| map.get(&session_id).map(|slot| slot.load(Ordering::Acquire)))
        .unwrap_or(0);
    unpack_viewer_presentation(packed)
}

/// Packs an optional `(width, height)` physical pixel target into a lock-free `u64`
/// (`0` = unset / disabled), clamping dimensions to sane display bounds (bit 63 always `0`).
fn pack_viewer_target_px(target: Option<(u32, u32)>) -> u64 {
    let Some((raw_w, raw_h)) = target else {
        return 0;
    };
    if raw_w == 0 || raw_h == 0 {
        return 0;
    }
    let mut w = raw_w.clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
    let mut h = raw_h.clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
    let px = u64::from(w) * u64::from(h);
    if px > MAX_VIEWER_TARGET_PIXELS {
        let scale = (MAX_VIEWER_TARGET_PIXELS as f64 / px as f64).sqrt();
        w = ((f64::from(w) * scale).floor() as u32)
            .clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
        h = ((f64::from(h) * scale).floor() as u32)
            .clamp(MIN_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_DIM);
    }
    (u64::from(w) << 32) | u64::from(h)
}

/// Unpacks a packed `u64` CPU target into `Option<(width, height)>`.
const fn unpack_viewer_target_px(packed: u64) -> Option<(u32, u32)> {
    if packed == 0 || (packed & VIEWER_PRESENTATION_NATIVE_GPU_BIT) != 0 {
        return None;
    }
    let w = (packed >> 32) as u32;
    let h = packed as u32;
    if w == 0 || h == 0 { None } else { Some((w, h)) }
}

fn pack_viewer_presentation(presentation: Option<UspViewerPresentation>) -> u64 {
    match presentation {
        None => 0,
        Some(UspViewerPresentation::NativeGpuLayer) => VIEWER_PRESENTATION_NATIVE_GPU_BIT,
        Some(UspViewerPresentation::CpuScaled { width, height }) => {
            pack_viewer_target_px(Some((width, height)))
        }
    }
}

const fn unpack_viewer_presentation(packed: u64) -> Option<UspViewerPresentation> {
    if packed == 0 {
        return None;
    }
    if (packed & VIEWER_PRESENTATION_NATIVE_GPU_BIT) != 0 {
        return Some(UspViewerPresentation::NativeGpuLayer);
    }
    match unpack_viewer_target_px(packed) {
        Some((width, height)) => Some(UspViewerPresentation::CpuScaled { width, height }),
        None => None,
    }
}

/// Allocates a globally unique non-zero ownership token for a desktop viewer stream attempt so
/// stale stop notifications from an earlier session can never clear a newer session's scaling state.
pub fn allocate_usp_viewer_presentation_owner() -> u64 {
    let mut id = NEXT_VIEWER_PRESENTATION_OWNER.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        id = NEXT_VIEWER_PRESENTATION_OWNER
            .fetch_add(1, Ordering::Relaxed)
            .max(1);
    }
    id
}

/// Atomically publishes `presentation` for `owner_id`, updating the lock-free receiver atomic.
pub fn set_usp_viewer_presentation_for_owner(owner_id: u64, presentation: UspViewerPresentation) {
    if owner_id == 0 {
        return;
    }
    let packed = pack_viewer_presentation(Some(presentation));
    if let Ok(mut owner) = viewer_presentation_owner_lock().lock() {
        *owner = owner_id;
        USP_VIEWER_PRESENTATION.store(packed, Ordering::Release);
    }
}

/// Clears the active viewer presentation state **only** if `owner_id` still owns it (no-op if a
/// newer viewer session has already claimed ownership).
pub fn clear_usp_viewer_presentation_for_owner(owner_id: u64) {
    if owner_id == 0 {
        return;
    }
    if let Ok(mut owner) = viewer_presentation_owner_lock().lock()
        && *owner == owner_id
    {
        *owner = 0;
        USP_VIEWER_PRESENTATION.store(0, Ordering::Release);
    }
}

/// Returns the currently configured viewer presentation mode (lock-free).
pub fn usp_viewer_presentation() -> Option<UspViewerPresentation> {
    unpack_viewer_presentation(USP_VIEWER_PRESENTATION.load(Ordering::Acquire))
}

/// Sets (or clears with `None`) the active viewer's exact physical pixel draw size for CPU RGBA
/// presentation so the USP receiver worker pre-scales frames off the UI thread to match 1:1.
pub fn set_usp_viewer_target_px(target: Option<(u32, u32)>) {
    let packed = pack_viewer_target_px(target);
    if let Ok(mut owner) = viewer_presentation_owner_lock().lock() {
        *owner = 0;
        USP_VIEWER_PRESENTATION.store(packed, Ordering::Release);
    }
}

/// Returns the currently configured CPU viewer target physical pixel size, if any.
pub fn usp_viewer_target_px() -> Option<(u32, u32)> {
    unpack_viewer_target_px(USP_VIEWER_PRESENTATION.load(Ordering::Acquire))
}

/// Resolves receiver-side GPU-surface eligibility and CPU scaling target from the explicit viewer
/// presentation state and process-level `default_prefer_gpu` fallback.
fn resolve_receiver_presentation(
    presentation: Option<UspViewerPresentation>,
    default_prefer_gpu: bool,
    src_w: u32,
    src_h: u32,
) -> (bool, Option<(u32, u32)>) {
    match presentation {
        Some(UspViewerPresentation::CpuScaled { width, height }) => (
            false,
            resolve_viewer_scale_target(src_w, src_h, Some((width, height))),
        ),
        Some(UspViewerPresentation::NativeGpuLayer) | None => (default_prefer_gpu, None),
    }
}

/// Resolves whether a `(src_w, src_h)` frame should be pre-scaled for `target`, returning
/// `Some((dst_w, dst_h))` when scaling is needed or `None` for 1:1 passthrough.
///
/// When `target` matches the source aspect ratio within rounding tolerance (`<= 4%` or `<= 2.5 px`),
/// it is returned verbatim so `cpui` hits its exact 1:1 blit path. When `target` carries a stale
/// orientation/aspect from an earlier stream, the source is aspect-fitted inside `target` so the
/// frame is never stretched.
pub fn resolve_viewer_scale_target(
    src_w: u32,
    src_h: u32,
    target: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let (dst_w, dst_h) = target?;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let expected_h = (f64::from(dst_w) * f64::from(src_h)) / f64::from(src_w);
    let diff_h = (expected_h - f64::from(dst_h)).abs();
    let tol_h = (expected_h * 0.04).max(2.5);
    let (eff_w, eff_h) = if diff_h <= tol_h {
        (dst_w, dst_h)
    } else {
        let scale = (f64::from(dst_w) / f64::from(src_w)).min(f64::from(dst_h) / f64::from(src_h));
        let fitted_w = ((f64::from(src_w) * scale).round() as u32).max(1);
        let fitted_h = ((f64::from(src_h) * scale).round() as u32).max(1);
        (fitted_w, fitted_h)
    };
    if eff_w == src_w && eff_h == src_h {
        None
    } else {
        Some((eff_w, eff_h))
    }
}

/// Decides whether a receiver inter-frame interval represents a real stutter (`rx_frame_stall`)
/// rather than an intentional `Video -> Desktop/SettleRefine` stationary debounce window
/// (`WAN_RELAY_SETTLE_DELAY_FRAMES = 6` / `PRODUCTION_SETTLE_DELAY_FRAMES = 10`, ~100–220 ms).
const fn should_trigger_rx_frame_stall(
    frame_interval_us: u64,
    recent_active_rx_frames: u32,
    last_visual_from_desktop: bool,
    visual_from_desktop: bool,
) -> bool {
    if recent_active_rx_frames < 5 || frame_interval_us >= 2_000_000 {
        return false;
    }
    let is_video_to_settle_transition = !last_visual_from_desktop && visual_from_desktop;
    if is_video_to_settle_transition {
        frame_interval_us >= 300_000
    } else {
        frame_interval_us >= 120_000
    }
}

/// Computes sender-side p99 RTT in microseconds, falling back to a bounded 60-sample rolling
/// window of 1 Hz congestion/QUIC RTT observations when the raw UDP transport histogram is empty
/// (e.g. `DirectWan` P2P QUIC datagram sessions).
fn resolve_sender_rtt_p99_us(
    transport_p99_us: u64,
    observed_rtt_us: u64,
    rolling_samples: &mut VecDeque<u64>,
) -> u64 {
    if transport_p99_us > 0 {
        return transport_p99_us;
    }
    if observed_rtt_us > 0 {
        if rolling_samples.len() >= 60 {
            rolling_samples.pop_front();
        }
        rolling_samples.push_back(observed_rtt_us);
    }
    if rolling_samples.is_empty() {
        return 0;
    }
    let mut sorted: Vec<u64> = rolling_samples.iter().copied().collect();
    sorted.sort_unstable();
    let idx = ((sorted.len() * 99) / 100).min(sorted.len() - 1);
    sorted[idx]
}

/// Maximum serialized control-plane payload size accepted in `StreamOffer` / `StreamAccept`.
const MAX_NEGOTIATION_PAYLOAD_BYTES: usize = 64 * 1024;
/// Default max stream width when auto-negotiating over a WAN relay circuit (preserves crisp
/// native 2560×1440 QHD / 2560×1654 Retina pixels without blurry 1920 downscaling).
pub(crate) const WAN_RELAY_DEFAULT_MAX_WIDTH: u32 = 2560;
/// RTT threshold above which WAN relay streams default to 30 fps to prevent proxy/NAT queue bloat.
const WAN_RELAY_HIGH_RTT_THRESHOLD_US: u64 = 80_000;
const WAN_RELAY_HIGH_RTT_MAX_FPS: u32 = 30;
/// WAN relay congestion-control envelope tuned for sharp 2K/4K desktop text without UDP burst cliffs.
/// Low-RTT P2P WAN (< 40 ms, e.g. metro direct QUIC) starts at 12 Mbps so 1440p desktop frames
/// render crisply from frame 0 while high-RTT/relayed circuits start conservatively at 8 Mbps.
const WAN_RELAY_LOW_RTT_THRESHOLD_US: u64 = 40_000;
const WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS: u64 = 12_000_000;
const WAN_RELAY_INITIAL_BITRATE_BPS: u64 = 8_000_000;
const WAN_RELAY_MIN_BITRATE_BPS: u64 = 2_000_000;
const WAN_RELAY_MAX_BITRATE_BPS: u64 = 32_000_000;
/// Microsecond pacer burst allowance on LAN/Wi-Fi (`2 ms`) so VBR/keyframe bursts smooth across
/// Wi-Fi AP buffers without ever throttling high-bitrate LAN streams.
const PRODUCTION_LAN_PACER_BURST_US: u64 = 2_000;
/// Microsecond pacer burst allowance on WAN relay (`20 ms`) so coarse Windows OS timer ticks
/// (`15.6 ms`) never discard earned pacing credits or throttle throughput to 1 packet per tick.
const WAN_RELAY_PACER_BURST_US: u64 = 20_000;
/// Responsive 4:4:4 `SettleRefine` batch cap on WAN relay (protected by TX queue backpressure in
/// `UspSender`) so static text converges to lossless clarity in ~0.5 s without queue overflow.
const WAN_RELAY_SETTLE_DELAY_FRAMES: u16 = 6;
const WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME: usize = 48;
/// Strict per-frame wire byte cap (`48 KiB`, ~40 packets @ 1200 B MTU) for WAN/QUIC `SettleRefine`
/// bursts so lossless desktop sharpening stays inside a single FEC block without saturating QUIC
/// or relay buffers.
// At the minimum WAN bitrate 48 KiB monopolizes the wire for ~200 ms.
// Preserve one full 64x64 tile of progress per tick, then yield to fresh input.
const WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME: usize = 16 * 1024 + 16;
/// WAN relay receiver/sender packet reordering tolerance and FEC parity overhead ceiling.
const WAN_RELAY_REORDER_WINDOW: u8 = 64;
const WAN_RELAY_FEC_MAX_OVERHEAD_RATIO: f64 = 0.35;
const WAN_RELAY_FEC_MAX_PARITY_M: u8 = 16;
/// Sender stops automatically if active video transmission gets zero receiver feedback for this long.
const SENDER_FEEDBACK_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
const SENDER_FEEDBACK_SILENCE_MIN_FRAMES: u32 = 10;
/// Negotiation timeout before an unanswered `StreamOffer` is cleaned up.
const OFFER_NEGOTIATION_TTL: Duration = Duration::from_secs(10);
/// Telemetry push cadence (ensures UI metrics stay fresh even during 0-byte static idle periods).
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum consecutive non-timeout capture errors before terminating the sender cleanly.
const MAX_CONSECUTIVE_CAPTURE_ERRORS: u32 = 10;
/// Maximum consecutive transient send/receive errors before terminating an active USP session.
const MAX_CONSECUTIVE_STREAM_ERRORS: u32 = 20;
/// Production UDP packet pool & ring capacity sized for 3440×1440 / 4K burst headroom.
const PRODUCTION_UDP_POOL_CAPACITY: usize = 4096;
/// Production receiver reassembler ring slot capacity (power of two).
const PRODUCTION_REASSEMBLER_SLOTS: usize = 64;
/// Progressive `SettleRefine` debounce delay in stationary frames (~167 ms @ 60 Hz).
const PRODUCTION_SETTLE_DELAY_FRAMES: u16 = 10;
/// Progressive `SettleRefine` per-frame tile cap tuned so 3342×2160 / 3440×1440 screens settle
/// in ~0.3 s (~19 ticks) while keeping typical desktop settle batches within 1–2 FEC blocks.
const PRODUCTION_MAX_SETTLE_TILES_PER_FRAME: usize = 96;
/// Strict per-frame wire byte cap (`128 KiB`) for LAN/Wi-Fi `SettleRefine` batches.
const PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME: usize = 128 * 1024;
/// Sparse localized edits (typing, blinking cursor, status clock) touching at most this many
/// `64x64` tiles without scroll blits allow stationary lossy tiles to keep sharpening concurrently.
const PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES: usize = 8;
/// How long to retain the latest captured frame during static idle so an immediate
/// `REQUEST_KEYFRAME` from the viewer can be served even when OS capture emits zero frames.
const STATIC_IDLE_KEYFRAME_HOLD: Duration = Duration::from_secs(2);
/// Minimum spacing between static-idle keyframe resends to avoid duplicate-ACK floods.
const STATIC_IDLE_KEYFRAME_RESEND_COOLDOWN: Duration = Duration::from_millis(80);
/// Default upper width cap for USP live streams (native 1080p, 2K, 3440×1440 ultrawide, and 4K).
pub const DEFAULT_USP_MAX_WIDTH: u32 = 3840;
/// Default upper long-edge cap for compact Phone Drawer streams (matches ~1:1 `HiDPI` drawer size
/// while cutting Android encode, UDP packetization, and Windows GPU readback bandwidth by ~55%).
pub const PHONE_DRAWER_DEFAULT_MAX_LONG_EDGE: u32 = 1280;
/// Maximum negotiated stream width in pixels.
const MAX_STREAM_WIDTH: u32 = 3840;
/// Maximum negotiated stream height in pixels.
const MAX_STREAM_HEIGHT: u32 = 2160;
/// Minimum negotiated even dimension in pixels.
const MIN_STREAM_DIM: u32 = 64;
/// How long a flushed receiver hardware decoder is cached warm for instant reuse across reopen cycles.
const RECEIVER_DECODER_CACHE_TTL: Duration = Duration::from_secs(300);
/// Conservative QUIC datagram MTU ceiling when falling back from raw UDP.
const QUIC_FALLBACK_DEFAULT_MTU: usize = 1200;
/// How long to remember that direct UDP failed for a peer before retrying raw UDP.
const UDP_UNREACHABLE_REMEMBER_TTL: Duration = Duration::from_secs(120);
/// Maximum queued raw QUIC fallback media datagrams buffered per peer session.
const PEER_QUIC_MEDIA_QUEUE_CAPACITY: usize = 2048;
/// Per-packet buffer size for QUIC datagram fallback pools (`<= 1500 B` MTU, avoids 9 KiB jumbo waste).
const PEER_QUIC_POOL_BUF_SIZE: usize = 2048;
/// Reserved QUIC datagram send-buffer headroom (`32 KiB`) kept free for KVM input and urgent ACKs
/// while pacing bulk video/settle datagrams over a shared `PeerSession`.
const PEER_QUIC_URGENT_HEADROOM_BYTES: usize = 32 * 1024;
/// Upper cap (`64 KiB`, ~54 MTU datagrams) on unsent non-urgent media queued inside Quinn's 2 MiB
/// datagram send buffer so bursts remain visible to `tx_queue_len()`, `TxQueueWaitRing`, and
/// urgent audio/ACK preemption instead of accumulating an unmeasured multi-hundred-ms backlog.
const PEER_QUIC_MAX_BUFFERED_BYTES: usize = 64 * 1024;
/// Ordered control-stream capability hint prefix indicating a relayed peer fell back to
/// `QuicDatagramFallback` for a given `session_id` (ignored harmlessly by older peers).
pub(crate) const USP_RELAY_QUIC_FALLBACK_PREFIX: &str = "__unbezel_usp_quic_fallback_v1__:";

/// Only the latest preparation on this peer connection can install a sender.
/// The local generation also distinguishes repeated offers with the same wire ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RelaySetup {
    pub(crate) session_id: u64,
    generation: u64,
}

#[derive(Default)]
pub(crate) struct RelayOffers {
    generation: u64,
    pending: Option<RelaySetup>,
}

impl RelayOffers {
    pub(crate) fn begin(&mut self, session_id: u64) -> RelaySetup {
        self.generation = self.generation.wrapping_add(1);
        let setup = RelaySetup { session_id, generation: self.generation };
        self.pending = Some(setup);
        setup
    }

    pub(crate) fn cancel(&mut self, id: u64) {
        if self.pending.is_some_and(|offer| offer.session_id == id) {
            self.pending = None;
        }
    }

    pub(crate) fn revoke(&mut self) -> Option<u64> {
        self.pending.take().map(|offer| offer.session_id)
    }

    pub(crate) fn complete(&mut self, setup: RelaySetup) -> bool {
        self.pending.take_if(|pending| *pending == setup).is_some()
    }
}

/// Both UBR3 and QUIC use the same wire transport tag. The ordered hint
/// must be queued successfully before the corresponding offer or accept.
pub(crate) fn announce_quic_fallback(
    session_id: u64,
    send: impl FnOnce(ControlMessage) -> Result<(), String>,
) -> Result<(), String> {
    send(ControlMessage::TableSyncRequest {
        circle_id: format!("{USP_RELAY_QUIC_FALLBACK_PREFIX}{session_id}"),
    })
}

/// Pre-validated `UBR3` `"media"` circuit socket ready to attach to a [`Ubr3MediaTransport`].
pub(crate) struct PreboundUbr3Relay {
    pub(crate) socket: std::net::UdpSocket,
    pub(crate) lease: RelayLease,
}

impl std::fmt::Debug for PreboundUbr3Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreboundUbr3Relay")
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

/// Reserves a `"media"` circuit on `endpoint` and completes 1-RTT `UBRC` return-routability
/// path validation on a fresh unconnected UDP socket.
pub(crate) async fn prepare_ubr3_media_socket(
    endpoint: &RelayControlEndpoint,
    local_fp: PeerFingerprint,
    peer_fp: PeerFingerprint,
    replace: bool,
    wait_for_peer: bool,
    validate_timeout: Duration,
) -> Result<PreboundUbr3Relay, String> {
    let ttl_secs = 3600;
    #[cfg(feature = "verify-stream")]
    let ttl_secs = crate::verify_stream::lease_secs().unwrap_or(ttl_secs);
    let lease = unbezel_transport::rendezvous_via_relay_purpose(
        endpoint,
        local_fp,
        peer_fp,
        "media",
        Some(ttl_secs),
        replace,
    )
    .await
    .map_err(|e| format!("relay media rendezvous failed: {e}"))?;
    #[cfg(feature = "verify-stream")]
    crate::verify_stream::record_media(lease.circuit.id);
    let bind_addr = match lease.udp_addr {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let socket = std::net::UdpSocket::bind(bind_addr)
        .map_err(|e| format!("bind UBR3 media UDP socket failed: {e}"))?;
    let ticket = unbezel_relay_proto::Ticket::new(lease.circuit, &lease.secret);
    unbezel_transport::validate_relay_path(
        &socket,
        lease.udp_addr,
        &ticket,
        lease.side,
        validate_timeout,
        wait_for_peer,
    )
    .await
    .map_err(|e| format!("relay media UBRC path validation failed: {e}"))?;
    Ok(PreboundUbr3Relay { socket, lease })
}

#[derive(Debug)]
struct PeerQuicInboxState {
    queue: VecDeque<Bytes>,
    epoch: u64,
    active: bool,
    closed_permanently: bool,
}

impl PeerQuicInboxState {
    fn pop(&mut self, epoch: u64) -> Result<Option<Bytes>, TransportError> {
        // Activation, ownership check and dequeue all use the same mutex.
        if self.closed_permanently || !self.active || self.epoch != epoch {
            return Err(TransportError::Closed);
        }
        Ok(self.queue.pop_front())
    }
}

/// Per-peer demultiplexed QUIC datagram inbox fed by `hub.rs`'s single `recv_raw_datagram` loop
/// so `QuicDatagramFallback` shares a relayed [`PeerSession`] without contending with KVM input.
#[derive(Debug, Clone)]
pub(crate) struct PeerQuicMediaInbox {
    state: Arc<OrderedMutex<PeerQuicInboxState>>,
    not_empty: Arc<Condvar>,
}

impl Default for PeerQuicMediaInbox {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerQuicMediaInbox {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(OrderedMutex::new(
                PeerQuicInboxState {
                    queue: VecDeque::with_capacity(64),
                    epoch: 0,
                    active: false,
                    closed_permanently: false,
                },
                LockRank::MEDIA_INBOX,
                "PeerQuicMediaInbox::state",
            )),
            not_empty: Arc::new(Condvar::new()),
        }
    }

    pub(crate) fn push(&self, data: Bytes) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if !guard.active || guard.closed_permanently {
            return;
        }
        if guard.queue.len() >= PEER_QUIC_MEDIA_QUEUE_CAPACITY {
            guard.queue.pop_front();
        }
        guard.queue.push_back(data);
        drop(guard);
        self.not_empty.notify_one();
    }

    pub(crate) fn close_permanently(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.closed_permanently = true;
            guard.active = false;
            guard.queue.clear();
            drop(guard);
            self.not_empty.notify_all();
        }
    }

    fn activate(&self) -> u64 {
        let Ok(mut guard) = self.state.lock() else {
            return 0;
        };
        guard.epoch = guard.epoch.wrapping_add(1).max(1);
        guard.queue.clear();
        guard.active = !guard.closed_permanently;
        let epoch = guard.epoch;
        drop(guard);
        self.not_empty.notify_all();
        epoch
    }

    fn deactivate(&self, epoch: u64) {
        if let Ok(mut guard) = self.state.lock()
            && guard.epoch == epoch
        {
            guard.active = false;
            guard.queue.clear();
            drop(guard);
            self.not_empty.notify_all();
        }
    }

    fn try_pop(&self, epoch: u64) -> Result<Option<Bytes>, TransportError> {
        let Ok(mut guard) = self.state.lock() else {
            return Err(TransportError::Closed);
        };
        guard.pop(epoch)
    }

    fn pop_timeout(&self, epoch: u64, timeout: Duration) -> Result<Option<Bytes>, TransportError> {
        let deadline = Instant::now() + timeout;
        let Ok(mut guard) = self.state.lock() else {
            return Err(TransportError::Closed);
        };
        loop {
            if let Some(dgram) = guard.pop(epoch)? {
                return Ok(Some(dgram));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let Ok((next_guard, _)) = guard.wait_condvar_timeout(&self.not_empty, remaining) else {
                return Err(TransportError::Closed);
            };
            guard = next_guard;
        }
    }
}

/// [`QuicDatagramBackend`] multiplexing USP fallback datagrams over an existing [`PeerSession`].
pub(crate) struct PeerQuicDatagramBackend {
    session: PeerSession,
    inbox: PeerQuicMediaInbox,
    epoch: u64,
    closed: AtomicBool,
    #[cfg(feature = "verify-stream")]
    faults: Option<(Instant, AtomicU64)>,
}

impl std::fmt::Debug for PeerQuicDatagramBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerQuicDatagramBackend")
            .field("remote_addr", &self.session.remote_addr())
            .field("epoch", &self.epoch)
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PeerQuicDatagramBackend {
    fn new(session: PeerSession, inbox: PeerQuicMediaInbox) -> Self {
        let epoch = inbox.activate();
        Self {
            #[cfg(feature = "verify-stream")]
            faults: (std::env::var_os("UNBEZEL_HOME").is_some()
                && std::env::var("UNBEZEL_TEST_NET").as_deref() == Ok("impaired"))
            .then(|| (Instant::now(), AtomicU64::new(0))),
            session,
            inbox,
            epoch,
            closed: AtomicBool::new(false),
        }
    }
}

impl QuicDatagramBackend for PeerQuicDatagramBackend {
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) || self.session.is_closed() {
            return Err(TransportError::Closed);
        }
        #[cfg(feature = "verify-stream")]
        if let Some((start, counter)) = &self.faults {
            // Isolated media only. Never disrupt the control channel or the host network.
            let elapsed = start.elapsed().as_millis();
            let n = counter.fetch_add(1, Ordering::Relaxed);
            if (2000..8000).contains(&elapsed) {
                if n.is_multiple_of(100) || (6000..6250).contains(&elapsed) {
                    return Ok(());
                }
                if n.is_multiple_of(37) {
                    std::thread::sleep(Duration::from_millis(n % 6));
                }
            }
        }
        self.session
            .send_raw_datagram(data)
            .map_err(|e| TransportError::QuicDatagram(e.to_string()))
    }

    fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        self.inbox.try_pop(self.epoch)
    }

    fn recv_datagram_timeout(&self, timeout: Duration) -> Result<Option<Bytes>, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        self.inbox.pop_timeout(self.epoch, timeout)
    }

    fn max_datagram_size(&self) -> usize {
        self.session
            .max_datagram_size()
            .unwrap_or(QUIC_FALLBACK_DEFAULT_MTU)
    }

    fn send_buffer_space(&self) -> Option<usize> {
        Some(self.session.datagram_send_buffer_space())
    }

    fn peer_addr(&self) -> SocketAddr {
        self.session.remote_addr()
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.inbox.deactivate(self.epoch);
        }
    }
}

impl Drop for PeerQuicDatagramBackend {
    fn drop(&mut self) {
        self.close();
    }
}

/// Builds a viewer-side [`QuicDatagramFallback`] transport riding over an existing mTLS
/// [`PeerSession`] with sufficient pool capacity for 2K/4K receive bursts.
pub(crate) fn build_peer_quic_fallback(
    session: PeerSession,
    inbox: PeerQuicMediaInbox,
) -> Arc<dyn MediaDatagramTransport> {
    let backend = PeerQuicDatagramBackend::new(session, inbox);
    Arc::new(QuicDatagramFallback::new(
        backend,
        QuicDatagramConfig {
            pool_capacity: PEER_QUIC_MEDIA_QUEUE_CAPACITY,
            pool_buf_size: PEER_QUIC_POOL_BUF_SIZE,
        },
        None,
    ))
}

/// Builds a sender-side paced [`QuicDatagramFallback`] transport riding over an existing mTLS
/// [`PeerSession`] with a bounded priority TX queue, live [`MicrosecondPacer`], and QUIC
/// send-buffer headroom backpressure so large frames never self-evict inside Quinn.
pub(crate) fn build_peer_quic_fallback_sender(
    session: PeerSession,
    inbox: PeerQuicMediaInbox,
) -> Arc<dyn MediaDatagramTransport> {
    let backend = PeerQuicDatagramBackend::new(session, inbox);
    let initial_pace = (WAN_RELAY_INITIAL_BITRATE_BPS * 125) / 100;
    let pacer = Arc::new(MicrosecondPacer::new(
        initial_pace,
        WAN_RELAY_PACER_BURST_US,
    ));
    let tx_cfg = QuicPacedTxConfig::with_microsecond_pacer(
        PEER_QUIC_MEDIA_QUEUE_CAPACITY,
        pacer,
        PEER_QUIC_URGENT_HEADROOM_BYTES,
    )
    .with_max_quinn_buffered_bytes(PEER_QUIC_MAX_BUFFERED_BYTES);
    Arc::new(QuicDatagramFallback::new_paced(
        backend,
        QuicDatagramConfig {
            pool_capacity: PEER_QUIC_MEDIA_QUEUE_CAPACITY,
            pool_buf_size: PEER_QUIC_POOL_BUF_SIZE,
        },
        None,
        tx_cfg,
    ))
}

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

/// Compact postcard-encoded payload carried inside `ControlMessage::StreamOffer::offer_bytes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireStreamOfferPayload {
    offer: StreamOffer,
    /// 256-bit CSPRNG nonce exchanged confidentially inside the mTLS 1.3 QUIC control stream.
    session_nonce: [u8; 32],
    /// Sender peer's mTLS certificate SHA-256 fingerprint observed by the viewer.
    sender_cert_fp: [u8; 32],
}

/// Compact postcard-encoded payload carried inside `ControlMessage::StreamAccept::accept_bytes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireStreamAcceptPayload {
    accept: StreamAccept,
    logical_width: u32,
    logical_height: u32,
    hardware_accelerated: bool,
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

/// Parameters needed by [`UspStreamManager::start_remote_offer`].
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
    pub(crate) reply: oneshot::Sender<Result<u64, String>>,
}

/// Parameters needed by [`UspStreamManager::handle_incoming_offer`].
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

struct LoopbackCodecs {
    mode: StreamMode,
    codec: CodecMode,
    chroma: ChromaFormat,
    initial_bitrate_bps: u64,
    encoder: Option<Box<dyn HardwareVideoEncoder>>,
    decoder: Option<Box<dyn HardwareVideoDecoder>>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecoderCacheKey {
    mode: StreamMode,
    codec: CodecMode,
    width: u32,
    height: u32,
    chroma: ChromaFormat,
    bit_depth: BitDepth,
    hdr: bool,
}

struct CachedReceiverDecoder {
    key: DecoderCacheKey,
    decoder: Box<dyn HardwareVideoDecoder>,
    cached_at: Instant,
}

/// Maximum flushed receiver hardware decoders retained warm for instant reopen across concurrent
/// heterogeneous monitors (e.g. Phone Drawer on Monitor A + `FullDisplay` on Monitor B).
const MAX_CACHED_RECEIVER_DECODERS: usize = 4;

type ReceiverDecoderCache = Arc<OrderedMutex<Vec<CachedReceiverDecoder>>>;

struct PrebuiltReceiverDecoder {
    key: DecoderCacheKey,
    handle: JoinHandle<Result<Option<Box<dyn HardwareVideoDecoder>>, String>>,
}

struct PendingViewerStream {
    request_id: u64,
    session_id: u64,
    peer_id: DeviceId,
    remote_ip: IpAddr,
    display_index: u32,
    logical_origin_x: f32,
    logical_origin_y: f32,
    creds: SessionCredentials,
    /// Pre-bound 0-RTT direct UDP media socket (`None` when raw UDP failed/skipped and offer
    /// directly requested `TransportMode::QuicDatagramFallback`).
    udp: Option<Arc<UdpMediaTransport>>,
    /// Optional RFC 9221 QUIC datagram fallback (or `UBR3` relay) transport ready if direct UDP
    /// cannot be used.
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    /// Secondary `QuicDatagramFallback` staged alongside `UBR3` relay so viewer cleanly matches
    /// if the remote sender falls back to `QuicDatagramFallback`.
    quic_backup: Option<Arc<dyn MediaDatagramTransport>>,
    /// Optional hardware video decoder pre-built in parallel with the `StreamOffer` -> `StreamAccept`
    /// RTT so Windows D3D11 + Media Foundation MFT init does not stall receiver startup.
    prebuild_decoder: Option<PrebuiltReceiverDecoder>,
    rtt_us: Arc<AtomicU64>,
    peer_relayed: bool,
    offer_started_at: Instant,
    deadline: Instant,
    reply: Option<oneshot::Sender<Result<u64, String>>>,
}

impl PendingViewerStream {
    fn shutdown_transports_in_background(&mut self) {
        shutdown_optional_transports(self.udp.take(), self.quic_fallback.take());
        if let Some(backup) = self.quic_backup.take() {
            shutdown_transport_in_background(backup);
        }
    }

    fn shutdown_transports_sync(&mut self) {
        if let Some(udp) = self.udp.take() {
            udp.shutdown();
        }
        if let Some(quic) = self.quic_fallback.take() {
            quic.shutdown();
        }
        if let Some(backup) = self.quic_backup.take() {
            backup.shutdown();
        }
    }
}

struct WorkerHandle {
    stop: Arc<WorkerStop>,
    threads: Vec<JoinHandle<()>>,
}

impl WorkerHandle {
    fn signal_stop(&self) {
        self.stop.cancel();
    }

    fn stop_and_join(mut self) {
        self.signal_stop();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }

    fn stop_in_background(mut self) {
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

struct ActiveViewerStream {
    request_id: u64,
    session_id: u64,
    target: Option<DeviceId>,
    rtt_us: Arc<AtomicU64>,
    audio_muted: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    worker: WorkerHandle,
}

type PendingSenderResize = Arc<OrderedMutex<Option<(u32, u32, Option<f32>)>>>;

struct ActiveSenderStream {
    session_id: u64,
    display_index: u32,
    audio_enabled: bool,
    finished: Arc<AtomicBool>,
    pending_resize: PendingSenderResize,
    worker: WorkerHandle,
}

/// Tracks active and pending USP live streams inside [`crate::DeskHubRuntime`].
pub(crate) struct UspStreamManager {
    next_session_id: u64,
    /// Outbound offers awaiting `StreamAccept` keyed by target peer ID (at most one pending offer
    /// per distinct peer, while multiple distinct peers can negotiate concurrently).
    pending_viewers: HashMap<DeviceId, PendingViewerStream>,
    /// Live incoming viewer sessions keyed by `session_id` (symmetrical with multi-sender).
    active_viewers: HashMap<u64, ActiveViewerStream>,
    /// Per-session keep-warm deadlines for parked viewer streams (e.g. collapsed Phone Drawer on
    /// Monitor A while Monitor B keeps streaming another peer).
    keep_warm_deadlines: HashMap<u64, Instant>,
    active_senders: HashMap<DeviceId, ActiveSenderStream>,
    /// Peers for which direct UDP recently failed binding or reachability, prompting immediate
    /// fallback preference until TTL expires or peer reconnects.
    udp_fallback_peers: HashMap<DeviceId, Instant>,
    /// Optional RFC 5389 STUN server for cross-WAN NAT reflexive endpoint discovery.
    wan_stun_server: Option<SocketAddr>,
    /// Optional zero-trust E2E-encrypted UDP relay (`UBRL`) for cross-WAN symmetric NAT fallback.
    wan_relay_server: Option<SocketAddr>,
    use_null_audio_sink: bool,
    active_workers: Arc<AtomicUsize>,
    decoder_cache: ReceiverDecoderCache,
    diag: Arc<UspDiagnosticsRegistry>,
    log_store: Option<Arc<UnbezelLogStore>>,
    notify_tx: mpsc::UnboundedSender<HubNotification>,
}

impl std::fmt::Debug for UspStreamManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UspStreamManager")
            .field("next_session_id", &self.next_session_id)
            .field("pending_viewers", &self.pending_viewers.len())
            .field("active_viewers", &self.active_viewers.len())
            .field("keep_warm_deadlines", &self.keep_warm_deadlines.len())
            .field("active_senders", &self.active_senders.len())
            .field("active_workers", &self.active_worker_count())
            .finish_non_exhaustive()
    }
}

impl Drop for UspStreamManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn random_session_id_start() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(monotonic_now_us());
    let mut prefix = hasher.finish() & 0xFFFF_FFFF_0000_0000;
    if prefix == 0 {
        prefix = 1_u64 << 32;
    }
    prefix | 1
}

impl UspStreamManager {
    pub(crate) fn new(notify_tx: mpsc::UnboundedSender<HubNotification>) -> Self {
        Self {
            next_session_id: random_session_id_start(),
            pending_viewers: HashMap::new(),
            active_viewers: HashMap::new(),
            keep_warm_deadlines: HashMap::new(),
            active_senders: HashMap::new(),
            udp_fallback_peers: HashMap::new(),
            wan_stun_server: None,
            wan_relay_server: None,
            use_null_audio_sink: false,
            active_workers: Arc::new(AtomicUsize::new(0)),
            decoder_cache: Arc::new(OrderedMutex::new(
                Vec::with_capacity(MAX_CACHED_RECEIVER_DECODERS),
                LockRank::MEDIA_INBOX,
                "UspStreamManager::decoder_cache",
            )),
            diag: Arc::new(UspDiagnosticsRegistry::new()),
            log_store: None,
            notify_tx,
        }
    }

    pub(crate) fn set_log_store(&mut self, log_store: Arc<UnbezelLogStore>) {
        self.log_store = Some(log_store);
    }

    pub(crate) fn diag(&self) -> &Arc<UspDiagnosticsRegistry> {
        &self.diag
    }

    pub(crate) fn set_wan_config(
        &mut self,
        stun_server: Option<SocketAddr>,
        relay_server: Option<SocketAddr>,
    ) {
        self.wan_stun_server = stun_server;
        self.wan_relay_server = relay_server;
    }

    #[allow(dead_code)]
    pub(crate) const fn wan_stun_server(&self) -> Option<SocketAddr> {
        self.wan_stun_server
    }

    pub(crate) fn set_use_null_audio_sink(&mut self, use_null: bool) {
        self.use_null_audio_sink = use_null;
    }

    /// Marks `peer_id` as requiring `TransportMode::QuicDatagramFallback` for upcoming offers
    /// until `UDP_UNREACHABLE_REMEMBER_TTL` expires or the peer disconnects.
    pub(crate) fn mark_peer_udp_unreachable(&mut self, peer_id: DeviceId, now: Instant) {
        self.udp_fallback_peers
            .insert(peer_id, now + UDP_UNREACHABLE_REMEMBER_TTL);
    }

    fn should_prefer_quic_fallback(&mut self, peer_id: &DeviceId, now: Instant) -> bool {
        if let Some(&until) = self.udp_fallback_peers.get(peer_id) {
            if now < until {
                return true;
            }
            self.udp_fallback_peers.remove(peer_id);
        }
        false
    }

    pub(crate) fn active_worker_count(&self) -> usize {
        self.active_workers.load(Ordering::Acquire)
    }

    /// Toggles instant output muting on the targeted USP receiver audio sink (or all active
    /// viewers when `session_id` is `None`) without restarting any stream.
    pub(crate) fn set_viewer_audio_muted(&self, session_id: Option<u64>, muted: bool) -> bool {
        if let Some(id) = session_id {
            if let Some(active) = self.active_viewers.get(&id) {
                active.audio_muted.store(muted, Ordering::Release);
                true
            } else {
                false
            }
        } else {
            if self.active_viewers.is_empty() {
                return false;
            }
            for active in self.active_viewers.values() {
                active.audio_muted.store(muted, Ordering::Release);
            }
            true
        }
    }

    #[cfg(test)]
    pub(crate) fn viewer_audio_muted(&self, session_id: u64) -> Option<bool> {
        self.active_viewers
            .get(&session_id)
            .map(|active| active.audio_muted.load(Ordering::Acquire))
    }

    /// Arms or updates a per-session keep-warm expiration timer for `session_id` (e.g. a
    /// collapsed Phone Drawer on Monitor A while Monitor B keeps streaming another peer).
    pub(crate) fn park_viewer_stream_keep_warm(
        &mut self,
        session_id: u64,
        timeout_ms: u64,
        now: Instant,
    ) -> bool {
        let known = self.active_viewers.contains_key(&session_id)
            || self
                .pending_viewers
                .values()
                .any(|pending| pending.session_id == session_id);
        if !known {
            return false;
        }
        self.keep_warm_deadlines
            .insert(session_id, now + Duration::from_millis(timeout_ms));
        true
    }

    /// Cancels keep-warm expiration for `session_id` (or all parked sessions when `None`).
    pub(crate) fn cancel_viewer_keep_warm(&mut self, session_id: Option<u64>) -> bool {
        if let Some(sid) = session_id {
            self.keep_warm_deadlines.remove(&sid).is_some()
        } else {
            let had = !self.keep_warm_deadlines.is_empty();
            self.keep_warm_deadlines.clear();
            had
        }
    }

    /// Cancels any keep-warm expiration timer belonging to `peer_id`.
    pub(crate) fn cancel_viewer_keep_warm_for_peer(&mut self, peer_id: &DeviceId) {
        if let Some(pending) = self.pending_viewers.get(peer_id) {
            self.keep_warm_deadlines.remove(&pending.session_id);
        }
        let sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter_map(|(&sid, active)| (active.target.as_ref() == Some(peer_id)).then_some(sid))
            .collect();
        for sid in sids {
            self.keep_warm_deadlines.remove(&sid);
        }
    }

    /// Returns the earliest pending keep-warm expiration deadline, if any.
    pub(crate) fn next_keep_warm_deadline(&self) -> Option<Instant> {
        self.keep_warm_deadlines.values().copied().min()
    }

    /// Stops ONLY viewer sessions whose keep-warm deadline has elapsed (`<= now`), leaving all
    /// other active/pending viewer streams running uninterrupted.
    pub(crate) fn sweep_expired_keep_warms(&mut self, now: Instant) -> Vec<(DeviceId, u64)> {
        let expired_sids: Vec<u64> = self
            .keep_warm_deadlines
            .iter()
            .filter_map(|(&sid, &deadline)| (deadline <= now).then_some(sid))
            .collect();
        let mut remote_stops = Vec::new();
        for sid in expired_sids {
            self.keep_warm_deadlines.remove(&sid);
            remote_stops.extend(self.stop_viewer_stream(Some(sid), "keep-warm idle expired"));
        }
        remote_stops
    }

    /// Removes any active viewer entries whose receiver worker thread has already exited.
    pub(crate) fn prune_finished_viewers(&mut self) -> Vec<(Option<DeviceId>, u64)> {
        let finished_sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter(|(_, v)| v.finished.load(Ordering::Acquire))
            .map(|(&sid, _)| sid)
            .collect();
        let mut pruned = Vec::with_capacity(finished_sids.len());
        for sid in finished_sids {
            self.keep_warm_deadlines.remove(&sid);
            remove_usp_viewer_presentation_slot(sid);
            if let Some(active) = self.active_viewers.remove(&sid) {
                pruned.push((active.target, sid));
            }
        }
        pruned
    }

    /// Removes any outbound sender entries whose worker threads have already exited.
    /// Returns the peer IDs of all dead sender entries that were pruned.
    pub(crate) fn prune_finished_senders(&mut self) -> Vec<DeviceId> {
        let finished_ids: Vec<DeviceId> = self
            .active_senders
            .iter()
            .filter(|(_, s)| s.finished.load(Ordering::Acquire))
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        for id in &finished_ids {
            self.active_senders.remove(id);
        }
        finished_ids
    }

    /// Returns currently live outbound viewing peers `(peer_id, audio_enabled)`.
    pub(crate) fn active_outgoing_viewers(&mut self) -> Vec<(DeviceId, bool)> {
        let _ = self.prune_finished_senders();
        let mut out: Vec<(DeviceId, bool)> = self
            .active_senders
            .iter()
            .map(|(peer_id, s)| (peer_id.clone(), s.audio_enabled))
            .collect();
        out.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        out
    }

    /// Stops outbound USP sender stream(s) targeting `peer_id` (or all outbound senders when `None`).
    /// Returns `(peer_id, session_id)` pairs so the hub sends `ControlMessage::StreamStop`.
    pub(crate) fn stop_outgoing_senders(
        &mut self,
        peer_id: Option<&DeviceId>,
    ) -> Vec<(DeviceId, u64)> {
        let _ = self.prune_finished_senders();
        let targets: Vec<DeviceId> = match peer_id {
            Some(id) => self
                .active_senders
                .contains_key(id)
                .then(|| id.clone())
                .into_iter()
                .collect(),
            None => self.active_senders.keys().cloned().collect(),
        };
        let mut stopped = Vec::with_capacity(targets.len());
        for id in targets {
            if let Some(sender) = self.active_senders.remove(&id) {
                stopped.push((id, sender.session_id));
                sender.worker.stop_in_background();
            }
        }
        stopped
    }

    /// Requests an active outbound USP sender targeting `peer_id` on `display_index` to
    /// reconfigure its resolution and/or DPI scale cleanly mid-stream without restarting the session.
    pub(crate) fn reconfigure_sender_resolution(
        &mut self,
        peer_id: &DeviceId,
        display_index: u32,
        pixel_width: u32,
        pixel_height: u32,
        scale_factor: Option<f32>,
    ) -> bool {
        let _ = self.prune_finished_senders();
        let Some(sender) = self.active_senders.get(peer_id) else {
            return false;
        };
        if sender.display_index != display_index {
            return false;
        }
        if let Ok(mut slot) = sender.pending_resize.lock() {
            *slot = Some((pixel_width, pixel_height, scale_factor));
            return true;
        }
        false
    }

    /// Updates live QUIC RTT estimates for active/pending remote viewer streams.
    pub(crate) fn observe_peer_rtt(&self, peer_id: &DeviceId, rtt_us: u64) {
        if let Some(pending) = self.pending_viewers.get(peer_id) {
            pending.rtt_us.store(rtt_us, Ordering::Relaxed);
        }
        for active in self.active_viewers.values() {
            if active.target.as_ref() == Some(peer_id) {
                active.rtt_us.store(rtt_us, Ordering::Relaxed);
            }
        }
    }

    fn alloc_session_id(&mut self) -> u64 {
        let id = self.next_session_id.max(1);
        self.next_session_id = id.wrapping_add(1).max(1);
        id
    }

    /// Starts an encrypted UDP local loopback USP stream (`target = None`) for self-testing
    /// capture, codec, FEC, AEAD UDP transport, and BGRA UI rendering without a remote peer.
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_local_loopback(
        &mut self,
        local_device_id: &DeviceId,
        local_display: DisplaySpec,
        local_monitors: &[MonitorRect],
        local_fingerprint: &str,
        capture_mode: UspCaptureMode,
        screen_capture: Arc<dyn ScreenCapture>,
        request: UspStreamRequest,
    ) -> Result<StartedLocalStream, String> {
        // Replacing a local loopback self-test stops ONLY prior local loopback streams, leaving
        // any concurrent remote peer viewer streams uninterrupted.
        self.stop_local_loopback_viewers("replaced by local stream", false);
        let prev_remote_stop = None;
        let session_id = self.alloc_session_id();
        let (eff_display_index, selected_display, logical_origin_x, logical_origin_y) =
            resolve_display_selection(local_display, local_monitors, request.display_index);
        let (width, height, logical_width, logical_height) =
            compute_stream_dimensions(selected_display, request.max_width);
        let fps = request.target_fps.clamp(1, 240);

        let cursor_cfg = CursorCaptureConfig {
            display_origin_x: logical_origin_x,
            display_origin_y: logical_origin_y,
            logical_width,
            logical_height,
            stream_width: width,
            stream_height: height,
        };
        let cursor_source = build_cursor_source(capture_mode, cursor_cfg);
        let hide_os_cursor = cursor_source.is_some();

        // Initialize and start capture BEFORE binding sockets so missing OS permissions fail fast.
        let stop = Arc::new(WorkerStop::default());
        let (mut capture, _) = build_and_start_capture(
            &stop,
            capture_mode,
            screen_capture,
            eff_display_index,
            width,
            height,
            fps,
            !hide_os_cursor,
            request.enable_audio,
        )?;
        let audio_capture =
            build_and_start_audio_capture(&stop, capture_mode, request.enable_audio);

        let usp_session_id = random_bytes_16()?;
        let session_nonce = random_bytes_32()?;
        let local_fp_hash = *blake3::hash(local_fingerprint.as_bytes()).as_bytes();
        let exporter_secret = derive_usp_exporter_secret(
            local_device_id.as_str(),
            local_device_id.as_str(),
            &local_fp_hash,
            session_id,
            &usp_session_id,
            &session_nonce,
        );
        let creds = SessionCredentials::new(exporter_secret, usp_session_id, 0)
            .map_err(|e| format!("failed to build USP credentials: {e}"))?;

        let LoopbackCodecs {
            mode: effective_mode,
            codec: selected_codec,
            chroma: loopback_chroma,
            initial_bitrate_bps: loopback_initial_bps,
            encoder: video_encoder,
            decoder: video_decoder,
        } = build_loopback_codecs(request.mode, width, height, fps);

        let rx_udp = bind_usp_udp_transport(
            &creds,
            SessionRole::Responder,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            true,
        )?;
        let rx_port = rx_udp.local_addr().port();

        let mut sender_cfg = SenderConfig::new(width, height, fps, effective_mode);
        sender_cfg.initial_mtu = SAFE_ETHERNET_MTU;
        sender_cfg.poll_mode = PollMode::Blocking {
            poll_timeout: Duration::from_millis(2),
        };
        configure_production_sender(&mut sender_cfg);
        sender_cfg.cc.initial_bitrate_bps = loopback_initial_bps;
        if let Some(codec) = wire_to_video_codec(selected_codec) {
            sender_cfg.video_codec = codec;
        }
        let sender = UspSender::bind_udp(
            sender_cfg,
            &creds,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            SocketAddr::from((Ipv4Addr::LOCALHOST, rx_port)),
            video_encoder,
        )
        .map_err(|e| {
            let _ = capture.stop();
            rx_udp.shutdown();
            format!("failed to bind local USP sender: {e}")
        })?;
        let tx_port = sender
            .local_addr()
            .ok_or_else(|| "local USP sender missing bound address".to_owned())?
            .port();
        rx_udp.set_peer_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, tx_port)));

        let mut rx_cfg = ReceiverConfig::new(width, height, fps, effective_mode);
        rx_cfg.vsync_pll = VsyncPllConfig::for_refresh_hz(f64::from(
            unbezel_stream_hw::local_display_refresh_hz(),
        ));
        rx_cfg.poll_mode = PollMode::Blocking {
            poll_timeout: Duration::from_millis(2),
        };
        rx_cfg.pool_capacity = PRODUCTION_UDP_POOL_CAPACITY;
        rx_cfg.reassembler_slots = PRODUCTION_REASSEMBLER_SLOTS;
        let receiver = UspReceiver::with_transport(
            rx_cfg,
            Arc::clone(&rx_udp) as Arc<dyn MediaDatagramTransport>,
            video_decoder,
        )
        .map_err(|e| {
            let _ = capture.stop();
            rx_udp.shutdown();
            format!("failed to create local USP receiver: {e}")
        })?;

        let rtt_us = Arc::new(AtomicU64::new(350));
        let audio_muted = Arc::new(AtomicBool::new(false));
        let audio_sink = build_audio_render_sink(capture_mode, request.enable_audio);

        let tx_thread = spawn_sender_worker(SenderWorkerArgs {
            session_id,
            target_width: width,
            target_height: height,
            fps,
            capture,
            cursor_source,
            audio_capture,
            sender,
            stop: Arc::clone(&stop),
            active_workers: Arc::clone(&self.active_workers),
            on_fatal_error: None,
        })?;

        // Emit `UspStreamStarted` BEFORE spawning `rx_thread` so frame 0 can never overtake it.
        let _ = self.notify_tx.send(HubNotification::UspStreamStarted {
            request_id: request.request_id,
            session_id,
            target: None,
            width,
            height,
            mode: effective_mode,
        });

        let loopback_started_at = Instant::now();
        let loopback_codec = codec_mode_label(selected_codec).to_owned();
        self.diag.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "local-loopback".to_owned(),
            session_id,
            transport: "UDP".to_owned(),
            mode: stream_mode_label(effective_mode).to_owned(),
            codec: loopback_codec.clone(),
            width,
            height,
            loopback: true,
            ..UspStreamDiagnostics::default()
        });
        let finished = Arc::new(AtomicBool::new(false));
        let rx_thread = match spawn_receiver_worker(ReceiverWorkerArgs {
            request_id: request.request_id,
            session_id,
            target: None,
            mode: effective_mode,
            codec_label: loopback_codec,
            chroma: loopback_chroma,
            transport_kind: TransportKind::RawUdp,
            logical_width,
            logical_height,
            display_index: eff_display_index,
            logical_origin_x,
            logical_origin_y,
            target_fps: fps,
            audio_enabled: request.enable_audio,
            audio_muted: Arc::clone(&audio_muted),
            audio_sink,
            receiver,
            rtt_us: Arc::clone(&rtt_us),
            offer_started_at: loopback_started_at,
            accept_received_at: loopback_started_at,
            offer_to_accept_ms: 0,
            receiver_decoder_setup_ms: 0,
            decoder_cache_slot: None,
            target_px_override: None,
            finished: Arc::clone(&finished),
            diag: Arc::clone(&self.diag),
            log_store: self.log_store.clone(),
            stop: Arc::clone(&stop),
            active_workers: Arc::clone(&self.active_workers),
            notify_tx: self.notify_tx.clone(),
        }) {
            Ok(t) => t,
            Err(err) => {
                stop.cancel();
                let _ = tx_thread.join();
                self.diag
                    .mark_stream_stopped("receiver", session_id, Some(err.clone()));
                remove_usp_viewer_presentation_slot(session_id);
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id: request.request_id,
                    session_id,
                    target: None,
                    reason: err.clone(),
                    is_error: true,
                });
                return Err(err);
            }
        };

        self.active_viewers.insert(
            session_id,
            ActiveViewerStream {
                request_id: request.request_id,
                session_id,
                target: None,
                rtt_us,
                audio_muted,
                finished,
                worker: WorkerHandle {
                    stop,
                    threads: vec![tx_thread, rx_thread],
                },
            },
        );

        Ok(StartedLocalStream {
            session_id,
            prev_remote_stop,
        })
    }

    /// Initiates a 0-RTT USP stream offer to a connected remote peer.
    ///
    /// Returns [`PreparedRemoteOffer`] so the caller sends `ControlMessage::StreamStop`
    /// (if replacing an older stream) followed by `ControlMessage::StreamOffer`.
    pub(crate) fn start_remote_offer(
        &mut self,
        params: RemoteOfferParams,
    ) -> Result<PreparedRemoteOffer, String> {
        self.start_remote_offer_with_transport(params, UdpBindPolicy::PreferRawUdp, None)
    }

    /// Initiates a 0-RTT USP stream offer with explicit UDP bind policy and optional RFC 9221
    /// QUIC datagram fallback transport.
    pub(crate) fn start_remote_offer_with_transport(
        &mut self,
        params: RemoteOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    ) -> Result<PreparedRemoteOffer, String> {
        self.start_remote_offer_internal(params, bind_policy, quic_fallback, None, None, false)
    }

    /// Initiates a relayed USP stream offer using a pre-validated `UBR3` `"media"` circuit (when
    /// available) and/or a [`QuicDatagramFallback`] transport over the existing relayed session.
    /// Never attempts raw UDP to the relay server address.
    pub(crate) fn start_remote_offer_for_relayed_peer(
        &mut self,
        params: RemoteOfferParams,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        quic_backup: Arc<dyn MediaDatagramTransport>,
    ) -> Result<PreparedRemoteOffer, String> {
        if prebound_ubr3.is_some() {
            self.start_remote_offer_internal(
                params,
                UdpBindPolicy::QuicFallbackOnly,
                None,
                prebound_ubr3,
                Some(quic_backup),
                true,
            )
        } else {
            self.start_remote_offer_internal(
                params,
                UdpBindPolicy::QuicFallbackOnly,
                Some(quic_backup),
                None,
                None,
                true,
            )
        }
    }

    /// Promotes a pending relayed viewer offer from `UBR3` to its staged `QuicDatagramFallback`
    /// backup when the remote sender indicates it fell back to QUIC datagrams before `StreamAccept`.
    pub(crate) fn switch_pending_viewer_to_quic_backup(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
    ) {
        if let Some(pending) = self.pending_viewers.get_mut(peer_id)
            && pending.session_id == session_id
            && let Some(backup) = pending.quic_backup.take()
            && let Some(unused_ubr3) = pending.quic_fallback.replace(backup)
        {
            shutdown_transport_in_background(unused_ubr3);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn start_remote_offer_internal(
        &mut self,
        params: RemoteOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        mut quic_backup: Option<Arc<dyn MediaDatagramTransport>>,
        peer_relayed: bool,
    ) -> Result<PreparedRemoteOffer, String> {
        let RemoteOfferParams {
            viewer_id,
            target_peer,
            target_display,
            target_monitors,
            target_is_phone,
            remote_addr,
            remote_cert_fp,
            initial_rtt_us,
            request,
            reply,
        } = params;
        // Multi-stream concurrent viewer: replacing/restarting Peer C stops ONLY Peer C's
        // previous pending/active stream, leaving every other peer's stream untouched.
        let prev_remote_stop =
            self.stop_viewer_stream_for_peer(&target_peer, "replaced by new stream", false);
        let session_id = self.alloc_session_id();
        let (eff_display_index, selected_display, logical_origin_x, logical_origin_y) =
            resolve_display_selection(target_display, &target_monitors, request.display_index);
        let stream_id = eff_display_index.min(15) as u8;

        let wan_relay_server = self.wan_relay_server;

        // Promote to fallback automatically only when a fallback transport is actually attached
        // or configured and direct UDP recently failed for this peer.
        let effective_policy = if bind_policy == UdpBindPolicy::PreferRawUdp
            && self.should_prefer_quic_fallback(&target_peer, Instant::now())
        {
            if quic_fallback.is_some() {
                UdpBindPolicy::QuicFallbackOnly
            } else if wan_relay_server.is_some() {
                UdpBindPolicy::EncryptedRelayOnly
            } else {
                bind_policy
            }
        } else {
            bind_policy
        };

        let is_relayed_offer = prebound_ubr3.is_some()
            || matches!(
                effective_policy,
                UdpBindPolicy::EncryptedRelayOnly | UdpBindPolicy::QuicFallbackOnly
            );
        let effective_max_width = if is_relayed_offer
            && !target_is_phone
            && request.max_width >= MAX_STREAM_WIDTH
        {
            WAN_RELAY_DEFAULT_MAX_WIDTH
        } else {
            request.max_width
        };
        let (width, height, _, _) =
            compute_stream_dimensions(selected_display, effective_max_width);
        let mut fps = request.target_fps.clamp(1, 240);
        if is_relayed_offer && initial_rtt_us >= WAN_RELAY_HIGH_RTT_THRESHOLD_US {
            fps = fps.min(WAN_RELAY_HIGH_RTT_MAX_FPS);
        }

        let mut quic_fallback = quic_fallback;
        let build = (|| -> Result<_, String> {
            let usp_session_id = random_bytes_16()?;
            let session_nonce = random_bytes_32()?;
            let sender_cert_fp = remote_cert_fp.0;
            let exporter_secret = derive_usp_exporter_secret(
                viewer_id.as_str(),
                target_peer.as_str(),
                &sender_cert_fp,
                session_id,
                &usp_session_id,
                &session_nonce,
            );
            let creds = SessionCredentials::new(exporter_secret, usp_session_id, stream_id)
                .map_err(|e| format!("failed to build USP credentials: {e}"))?;

            let remote_ip = remote_addr.ip();
            let bind_addr = bind_addr_for_peer_ip(remote_ip);
            let mut quic_fallback_only = false;
            let fallback_for_offer = if let Some(prebound) = prebound_ubr3 {
                match attach_ubr3_relay_transport(prebound, &creds, SessionRole::Responder, None) {
                    Ok(ubr3) => {
                        if let Some(unused_quic) = quic_fallback.take() {
                            shutdown_transport_in_background(unused_quic);
                        }
                        Some(ubr3)
                    }
                    Err(err) => {
                        if let Some(backup) = quic_backup.take().or_else(|| quic_fallback.take()) {
                            quic_fallback_only = true;
                            Some(backup)
                        } else {
                            return Err(err);
                        }
                    }
                }
            } else if effective_policy == UdpBindPolicy::EncryptedRelayOnly {
                let relay_addr = wan_relay_server.ok_or_else(|| {
                    "wan_relay_unavailable: EncryptedRelayOnly requested without wan_relay_server"
                        .to_owned()
                })?;
                if let Some(unused_quic) = quic_fallback.take() {
                    shutdown_transport_in_background(unused_quic);
                }
                Some(connect_usp_relay_transport(
                    &creds,
                    SessionRole::Responder,
                    relay_addr,
                    None,
                )?)
            } else {
                let fb = quic_fallback.take();
                if effective_policy == UdpBindPolicy::QuicFallbackOnly
                    && fb
                        .as_ref()
                        .is_some_and(|t| t.kind() == TransportKind::QuicDatagram)
                {
                    quic_fallback_only = true;
                }
                fb
            };
            let resolved = match resolve_offer_transport(
                effective_policy,
                || {
                    bind_usp_udp_transport(
                        &creds,
                        SessionRole::Responder,
                        bind_addr,
                        SocketAddr::new(remote_ip, 0),
                        true,
                    )
                },
                fallback_for_offer,
            ) {
                Ok(r) => r,
                Err(udp_err)
                    if effective_policy == UdpBindPolicy::PreferRawUdp
                        && wan_relay_server.is_some() =>
                {
                    let relay_addr = wan_relay_server.expect("checked wan_relay_server");
                    let relay = connect_usp_relay_transport(
                        &creds,
                        SessionRole::Responder,
                        relay_addr,
                        None,
                    )
                    .map_err(|re| format!("{udp_err}; {re}"))?;
                    let mtu = relay
                        .active_mtu()
                        .clamp(512, QUIC_FALLBACK_DEFAULT_MTU.min(SAFE_ETHERNET_MTU));
                    ResolvedOfferTransport {
                        udp: None,
                        quic_fallback: Some(relay),
                        viewer_udp_port: 0,
                        initial_mtu: mtu,
                        fell_back_from_udp: true,
                    }
                }
                Err(err) => return Err(err),
            };

            let mut caps = local_viewer_usp_capabilities();
            let relayed_or_fallback = is_relayed_offer || resolved.fell_back_from_udp;
            if relayed_or_fallback {
                // On WAN / QUIC / Relay links, keep moving video at 4:2:0 (~2x smaller frames,
                // Metal CAS sharpening enabled) while `HybridAdaptive` refines static text to
                // lossless 4:4:4; reserve native HEVC 4:4:4 for direct LAN UDP.
                caps.supported_chroma_formats = vec![ChromaFormat::Yuv420];
            }
            caps.supports_audio_opus = request.enable_audio;
            // Pin offered ciphers strictly to the exact suite already bound into `udp` for 0-RTT RX.
            caps.supported_ciphers = vec![creds.cipher_suite];
            caps.max_mtu = caps.max_mtu.min(resolved.initial_mtu as u16).max(512);
            let effective_mode = resolve_viewer_offer_mode(request.mode, &caps);

            let mut offer_cfg = SenderConfig::new(width, height, fps, effective_mode);
            offer_cfg.stream_id = stream_id;
            offer_cfg.initial_mtu = resolved.initial_mtu;
            if relayed_or_fallback {
                configure_wan_relay_sender(&mut offer_cfg, initial_rtt_us, None);
            }
            let audio_proposal = request
                .enable_audio
                .then(AudioConfig::stereo_low_latency);
            let mut offer =
                build_stream_offer(&offer_cfg, &creds, resolved.viewer_udp_port, audio_proposal)
                    .map_err(|e| {
                        shutdown_optional_transports(
                            resolved.udp.clone(),
                            resolved.quic_fallback.clone(),
                        );
                        format!("failed to build USP StreamOffer: {e}")
                    })?;
            // Single-slice framing maximizes HEVC/H.264 coding efficiency until sub-frame slice
            // decoding is enabled on the receiver pipeline.
            offer.preferred_slices_per_frame = 1;
            offer.capabilities = caps;

            let wire_payload = WireStreamOfferPayload {
                offer,
                session_nonce,
                sender_cert_fp,
            };
            let offer_bytes = encode_frame(&wire_payload).map_err(|e| {
                shutdown_optional_transports(resolved.udp.clone(), resolved.quic_fallback.clone());
                format!("failed to encode USP StreamOffer: {e}")
            })?;

            Ok((
                remote_ip,
                creds,
                resolved.udp,
                resolved.quic_fallback,
                resolved.viewer_udp_port,
                resolved.fell_back_from_udp,
                quic_fallback_only,
                offer_bytes,
            ))
        })();

        let (
            remote_ip,
            creds,
            udp,
            quic_fallback,
            viewer_udp_port,
            fell_back_from_udp,
            quic_fallback_only,
            offer_bytes,
        ) = match build {
            Ok(parts) => parts,
            Err(err) => {
                shutdown_optional_transports(None, quic_fallback.take());
                if let Some(backup) = quic_backup.take() {
                    shutdown_transport_in_background(backup);
                }
                let _ = reply.send(Err(err.clone()));
                return Err(err);
            }
        };

        if fell_back_from_udp {
            self.mark_peer_udp_unreachable(target_peer.clone(), Instant::now());
        }

        let prebuild_decoder = if self.use_null_audio_sink {
            None
        } else {
            predict_receiver_decoder_key(
                request.mode,
                selected_display,
                width,
                height,
                target_is_phone,
            )
            .filter(|key| !has_cached_decoder(&self.decoder_cache, *key))
            .and_then(spawn_decoder_prebuild)
        };

        self.pending_viewers.insert(
            target_peer.clone(),
            PendingViewerStream {
                request_id: request.request_id,
                session_id,
                peer_id: target_peer,
                remote_ip,
                display_index: eff_display_index,
                logical_origin_x,
                logical_origin_y,
                creds,
                udp,
                quic_fallback,
                quic_backup,
                prebuild_decoder,
                rtt_us: Arc::new(AtomicU64::new(initial_rtt_us)),
                peer_relayed,
                offer_started_at: Instant::now(),
                deadline: Instant::now() + OFFER_NEGOTIATION_TTL,
                reply: Some(reply),
            },
        );

        Ok(PreparedRemoteOffer {
            session_id,
            udp_port: viewer_udp_port,
            offer_bytes,
            prev_remote_stop,
            quic_fallback_only,
        })
    }

    /// Cancels a pending offer if sending `ControlMessage::StreamOffer` itself failed.
    pub(crate) fn abort_pending_offer(&mut self, session_id: u64, err: String) {
        let target_peer = self
            .pending_viewers
            .iter()
            .find_map(|(peer_id, p)| (p.session_id == session_id).then(|| peer_id.clone()));
        if let Some(peer_id) = target_peer
            && let Some(mut pending) = self.pending_viewers.remove(&peer_id)
        {
            self.keep_warm_deadlines.remove(&session_id);
            remove_usp_viewer_presentation_slot(session_id);
            pending.shutdown_transports_in_background();
            if let Some(prebuilt) = pending.prebuild_decoder.take() {
                recycle_prebuilt_in_background(prebuilt, Arc::clone(&self.decoder_cache));
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(err));
            }
        }
    }

    /// Handles an authorized `ControlMessage::StreamOffer` on the screen-source (sender) peer.
    ///
    /// Callers MUST verify `allow_agent && effective_policy.screenshot` BEFORE invoking this.
    pub(crate) fn handle_incoming_offer(&mut self, params: IncomingOfferParams) {
        self.handle_incoming_offer_with_transport(params, UdpBindPolicy::PreferRawUdp, None);
    }

    /// Handles an authorized `ControlMessage::StreamOffer` with an explicit UDP bind policy and
    /// optional RFC 9221 QUIC datagram fallback transport.
    pub(crate) fn handle_incoming_offer_with_transport(
        &mut self,
        params: IncomingOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    ) {
        self.handle_incoming_offer_internal(params, bind_policy, quic_fallback, None, false);
    }

    /// Handles an authorized `ControlMessage::StreamOffer` arriving over a relayed `PeerSession`,
    /// preferring an authenticated `UBR3` `"media"` circuit when `prebound_ubr3` is present and
    /// falling back gracefully to `quic_fallback` (never attempting raw UDP to the relay IP).
    pub(crate) fn handle_incoming_offer_for_relayed_peer(
        &mut self,
        params: IncomingOfferParams,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        quic_fallback: Arc<dyn MediaDatagramTransport>,
    ) {
        self.handle_incoming_offer_internal(
            params,
            UdpBindPolicy::QuicFallbackOnly,
            Some(quic_fallback),
            prebound_ubr3,
            true,
        );
    }

    #[allow(clippy::too_many_lines)]
    fn handle_incoming_offer_internal(
        &mut self,
        params: IncomingOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        peer_relayed: bool,
    ) {
        let session_id = params.session_id;
        let reject_early = |reason: String, fallback: Option<Arc<dyn MediaDatagramTransport>>| {
            shutdown_optional_transports(None, fallback);
            let _ = params
                .control
                .try_send(ControlMessage::StreamRejected { session_id, reason });
        };
        if params.offer_bytes.len() > MAX_NEGOTIATION_PAYLOAD_BYTES {
            reject_early(
                "invalid_offer: offer payload exceeds limit".to_owned(),
                quic_fallback,
            );
            return;
        }
        let payload: WireStreamOfferPayload = match decode_frame(&params.offer_bytes) {
            Ok(p) => p,
            Err(e) => {
                reject_early(
                    format!("invalid_offer: failed to decode offer: {e}"),
                    quic_fallback,
                );
                return;
            }
        };
        if let Err(e) = payload.offer.validate() {
            reject_early(format!("invalid_offer: {e}"), quic_fallback);
            return;
        }
        if !params.local_fingerprint.trim().is_empty() {
            let offered_fp = PeerFingerprint(payload.sender_cert_fp);
            let local_fp = params.local_fingerprint.trim();
            if !local_fp.eq_ignore_ascii_case(&offered_fp.short_code())
                && !local_fp.eq_ignore_ascii_case(&offered_fp.full_hex())
            {
                reject_early(
                    "identity_mismatch: peer certificate fingerprint mismatch".to_owned(),
                    quic_fallback,
                );
                return;
            }
        }
        // Raw UDP offers require a non-zero viewer UDP port; QUIC datagram fallback offers carry 0.
        if payload.offer.preferred_transport == TransportMode::RawUdp && params.viewer_udp_port == 0
        {
            reject_early(
                "invalid_offer: viewer UDP port must be non-zero for RawUdp".to_owned(),
                quic_fallback,
            );
            return;
        }

        // Replace any prior sender stream targeting the same viewing peer so resources stay bounded.
        if let Some(prev) = self.active_senders.remove(&params.viewer_peer) {
            prev.worker.stop_in_background();
        }

        let stop = Arc::new(WorkerStop::default());
        let stop_for_thread = Arc::clone(&stop);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_for_thread = Arc::clone(&finished);
        let pending_resize: PendingSenderResize = Arc::new(OrderedMutex::new(
            None,
            LockRank::LEAF,
            "UspStreamManager::pending_resize",
        ));
        let pending_resize_for_thread = Arc::clone(&pending_resize);
        let display_index = u32::from(payload.offer.stream_id).min(15);
        let audio_enabled = payload.offer.audio.is_some();
        let active_workers = Arc::clone(&self.active_workers);
        let viewer_peer = params.viewer_peer.clone();
        let control_tx = params.control.clone();
        let control_on_err = params.control;
        let quic_on_err = quic_fallback.clone();
        let lifecycle_params = SenderLifecycleParams {
            viewer_peer: params.viewer_peer.clone(),
            viewer_ip: params.viewer_ip,
            viewer_udp_port: params.viewer_udp_port,
            session_id: params.session_id,
            local_device_id: params.local_device_id,
            local_display: params.local_display,
            local_monitors: params.local_monitors,
            capture_mode: params.capture_mode,
            screen_capture: params.screen_capture,
            wan_relay_server: self.wan_relay_server,
            prebound_ubr3,
            peer_relayed,
            pending_resize: pending_resize_for_thread,
            diag: Arc::clone(&self.diag),
            log_store: self.log_store.clone(),
        };

        active_workers.fetch_add(1, Ordering::AcqRel);
        let spawn_res = std::thread::Builder::new()
            .name(format!("unbezel-usp-tx-{session_id}"))
            .spawn(move || {
                let _guard = WorkerCountGuard(active_workers);
                let _done = FinishFlagGuard(finished_for_thread);
                run_remote_sender_lifecycle(
                    lifecycle_params,
                    &payload,
                    &stop_for_thread,
                    bind_policy,
                    quic_fallback,
                    move |msg| control_tx.try_send(msg),
                );
            });

        match spawn_res {
            Ok(thread) => {
                self.active_senders.insert(
                    viewer_peer,
                    ActiveSenderStream {
                        session_id,
                        display_index,
                        audio_enabled,
                        finished,
                        pending_resize,
                        worker: WorkerHandle {
                            stop,
                            threads: vec![thread],
                        },
                    },
                );
            }
            Err(e) => {
                self.active_workers.fetch_sub(1, Ordering::AcqRel);
                shutdown_optional_transports(None, quic_on_err);
                let _ = control_on_err.try_send(ControlMessage::StreamRejected {
                    session_id,
                    reason: format!("sender_spawn_failed: {e}"),
                });
                let _ = self.notify_tx.send(HubNotification::Warning(format!(
                    "spawn USP sender thread failed: {e}"
                )));
            }
        }
    }

    /// Handles an incoming `ControlMessage::StreamAccept` on the viewer peer.
    ///
    /// Returns `Ok(true)` when accepted or already streaming, `Ok(false)` if stale (caller should
    /// send `StreamStop`), or `Err(reason)` if local receiver startup failed (caller should send
    /// `StreamStop`).
    #[allow(clippy::too_many_lines)]
    pub(crate) fn handle_incoming_accept(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        sender_udp_port: u16,
        accept_bytes: &[u8],
    ) -> Result<bool, String> {
        let matches_pending = self
            .pending_viewers
            .get(peer_id)
            .is_some_and(|p| p.session_id == session_id);
        if !matches_pending {
            // The hub sends StreamStop for Ok(false). A repeated accept for the
            // live viewer must neither stop it nor start a second worker.
            return Ok(self
                .active_viewers
                .get(&session_id)
                .is_some_and(|v| v.target.as_ref() == Some(peer_id)));
        }
        let mut pending = self.pending_viewers.remove(peer_id).expect("checked pending");

        if accept_bytes.len() > MAX_NEGOTIATION_PAYLOAD_BYTES {
            let err = "invalid_accept: accept payload exceeds limit".to_owned();
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        let wire: WireStreamAcceptPayload = match decode_frame(accept_bytes) {
            Ok(w) => w,
            Err(e) => {
                let err = format!("invalid_accept: decode failed: {e}");
                self.fail_pending_viewer(pending, err.clone());
                return Err(err);
            }
        };
        if let Err(e) = wire.accept.validate() {
            let err = format!("invalid_accept: {e}");
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        if !wire.accept.accepted {
            let err = format!("peer rejected USP stream: {:?}", wire.accept.reject_reason);
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        let selected_transport = wire.accept.selected_transport;
        if selected_transport == TransportMode::RawUdp && sender_udp_port == 0 {
            let err =
                "invalid_accept: RawUdp accept must carry non-zero sender UDP port".to_owned();
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        if wire.accept.session_id != pending.creds.session_id {
            let err = "invalid_accept: session_id mismatch".to_owned();
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        if wire.accept.stream_id != pending.creds.stream_id {
            let err = "invalid_accept: stream_id mismatch".to_owned();
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        if wire.accept.selected_cipher != pending.creds.cipher_suite {
            let err = format!(
                "invalid_accept: selected_cipher {:?} does not match offered {:?}",
                wire.accept.selected_cipher, pending.creds.cipher_suite
            );
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }

        let width = u32::from(wire.accept.negotiated_width);
        let height = u32::from(wire.accept.negotiated_height);
        if !(MIN_STREAM_DIM..=MAX_STREAM_WIDTH).contains(&width)
            || !(MIN_STREAM_DIM..=MAX_STREAM_HEIGHT).contains(&height)
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
        {
            let err = format!(
                "invalid_accept: negotiated dimensions {width}x{height} out of bounds (must be even within {MIN_STREAM_DIM}..={MAX_STREAM_WIDTH} x {MIN_STREAM_DIM}..={MAX_STREAM_HEIGHT})"
            );
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        let fps = u32::from(wire.accept.negotiated_fps).clamp(1, 240);
        let mode = wire.accept.selected_mode;
        let logical_width = wire.logical_width.max(1);
        let logical_height = wire.logical_height.max(1);

        let rx_transport: Arc<dyn MediaDatagramTransport> = match selected_transport {
            TransportMode::RawUdp => {
                let Some(udp) = pending.udp.take() else {
                    let err =
                        "invalid_accept: peer selected RawUdp without a bound viewer UDP socket"
                            .to_owned();
                    self.fail_pending_viewer(pending, err.clone());
                    return Err(err);
                };
                // Shut down unused QUIC fallback/backup readers if staged.
                if let Some(unused_quic) = pending.quic_fallback.take() {
                    shutdown_transport_in_background(unused_quic);
                }
                if let Some(unused_backup) = pending.quic_backup.take() {
                    shutdown_transport_in_background(unused_backup);
                }
                // Lock UDP peer address to the authenticated peer IP + negotiated sender UDP port.
                udp.set_peer_addr(SocketAddr::new(pending.remote_ip, sender_udp_port));
                udp as Arc<dyn MediaDatagramTransport>
            }
            TransportMode::QuicDatagramFallback => {
                // Close any unused pre-bound UDP socket or unused QUIC backup cleanly.
                if let Some(unused_udp) = pending.udp.take() {
                    shutdown_udp_in_background(unused_udp);
                }
                if let Some(unused_backup) = pending.quic_backup.take() {
                    shutdown_transport_in_background(unused_backup);
                }
                let Some(quic) = pending.quic_fallback.take() else {
                    let err = "quic_fallback_unavailable: peer selected QuicDatagramFallback but no QUIC datagram transport is attached to this session".to_owned();
                    self.fail_pending_viewer(pending, err.clone());
                    return Err(err);
                };
                quic
            }
        };

        // Measure pure network + remote-sender negotiation time BEFORE local hardware decoder setup.
        let accept_received_at = Instant::now();
        let offer_to_accept_ms =
            u64::try_from(pending.offer_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

        let decoder_setup_started_at = Instant::now();
        let decoder_key = DecoderCacheKey {
            mode,
            codec: wire.accept.selected_video_codec,
            width,
            height,
            chroma: wire.accept.selected_chroma,
            bit_depth: wire.accept.selected_bit_depth,
            hdr: wire.accept.hdr_enabled,
        };
        let (video_decoder, decoder_source) = match acquire_receiver_decoder(
            decoder_key,
            pending.prebuild_decoder.take(),
            &self.decoder_cache,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                shutdown_transport_in_background(rx_transport);
                self.fail_pending_viewer(pending, err.clone());
                return Err(err);
            }
        };

        let mut rx_cfg = ReceiverConfig::new(width, height, fps, mode);
        rx_cfg.vsync_pll = VsyncPllConfig::for_refresh_hz(f64::from(
            unbezel_stream_hw::local_display_refresh_hz(),
        ));
        rx_cfg.stream_id = pending.creds.stream_id;
        rx_cfg.poll_mode = PollMode::Blocking {
            poll_timeout: Duration::from_millis(2),
        };
        rx_cfg.pool_capacity = PRODUCTION_UDP_POOL_CAPACITY;
        rx_cfg.reassembler_slots = PRODUCTION_REASSEMBLER_SLOTS;
        if rx_transport.kind() != TransportKind::RawUdp {
            configure_wan_relay_receiver(&mut rx_cfg);
        }
        let receiver =
            match UspReceiver::with_transport(rx_cfg, Arc::clone(&rx_transport), video_decoder) {
                Ok(r) => r,
                Err(e) => {
                    shutdown_transport_in_background(rx_transport);
                    let err = format!("failed to create USP receiver: {e}");
                    self.fail_pending_viewer(pending, err.clone());
                    return Err(err);
                }
            };

        let request_id = pending.request_id;
        // Emit `UspStreamStarted` BEFORE spawning `rx_thread` so frame 0 can never overtake it.
        let _ = self.notify_tx.send(HubNotification::UspStreamStarted {
            request_id,
            session_id,
            target: Some(peer_id.clone()),
            width,
            height,
            mode,
        });

        let stop = Arc::new(WorkerStop::default());
        let audio_enabled = wire.accept.audio.is_some();
        let audio_muted = Arc::new(AtomicBool::new(false));
        let audio_mode = if self.use_null_audio_sink {
            UspCaptureMode::Synthetic
        } else {
            UspCaptureMode::Native
        };
        let audio_sink = build_audio_render_sink(audio_mode, audio_enabled);
        let receiver_decoder_setup_ms =
            u64::try_from(decoder_setup_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let rx_transport_kind = rx_transport.kind();
        let codec_label = codec_mode_label(wire.accept.selected_video_codec).to_owned();
        let transport_label = transport_kind_label(rx_transport_kind).to_owned();
        self.diag.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: peer_id.as_str().to_owned(),
            session_id,
            transport: transport_label.clone(),
            mode: stream_mode_label(mode).to_owned(),
            codec: codec_label.clone(),
            width,
            height,
            relayed: pending.peer_relayed || rx_transport_kind == TransportKind::EncryptedRelay,
            startup: UspStartupTiming {
                offer_to_accept_ms,
                receiver_decoder_setup_ms,
                ..UspStartupTiming::default()
            },
            ..UspStreamDiagnostics::default()
        });
        if let Some(ref store) = self.log_store {
            store.record(
                "info",
                "usp",
                format!(
                    "rx accepted peer={} sid={} {}x{} {} {} offer_to_accept={}ms dec_setup={}ms({})",
                    peer_id.as_str(),
                    session_id,
                    width,
                    height,
                    codec_label,
                    transport_label,
                    offer_to_accept_ms,
                    receiver_decoder_setup_ms,
                    decoder_source
                ),
            );
        }
        let decoder_cache_slot = if !self.use_null_audio_sink
            && mode != StreamMode::SharpDesktop
            && wire_to_video_codec(wire.accept.selected_video_codec).is_some()
        {
            Some((decoder_key, Arc::clone(&self.decoder_cache)))
        } else {
            None
        };
        let finished = Arc::new(AtomicBool::new(false));
        let rx_thread = match spawn_receiver_worker(ReceiverWorkerArgs {
            request_id,
            session_id,
            target: Some(peer_id.clone()),
            mode,
            codec_label,
            chroma: wire.accept.selected_chroma,
            transport_kind: rx_transport_kind,
            logical_width,
            logical_height,
            display_index: pending.display_index,
            logical_origin_x: pending.logical_origin_x,
            logical_origin_y: pending.logical_origin_y,
            target_fps: fps,
            audio_enabled,
            audio_muted: Arc::clone(&audio_muted),
            audio_sink,
            receiver,
            rtt_us: Arc::clone(&pending.rtt_us),
            offer_started_at: pending.offer_started_at,
            accept_received_at,
            offer_to_accept_ms,
            receiver_decoder_setup_ms,
            decoder_cache_slot,
            target_px_override: None,
            finished: Arc::clone(&finished),
            diag: Arc::clone(&self.diag),
            log_store: self.log_store.clone(),
            stop: Arc::clone(&stop),
            active_workers: Arc::clone(&self.active_workers),
            notify_tx: self.notify_tx.clone(),
        }) {
            Ok(t) => t,
            Err(e) => {
                self.keep_warm_deadlines.remove(&session_id);
                self.diag
                    .mark_stream_stopped("receiver", session_id, Some(e.clone()));
                remove_usp_viewer_presentation_slot(session_id);
                shutdown_transport_in_background(rx_transport);
                if let Some(reply) = pending.reply.take() {
                    let _ = reply.send(Err(e.clone()));
                }
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id,
                    session_id,
                    target: Some(peer_id.clone()),
                    reason: e.clone(),
                    is_error: true,
                });
                return Err(e);
            }
        };

        self.active_viewers.insert(
            session_id,
            ActiveViewerStream {
                request_id,
                session_id,
                target: Some(peer_id.clone()),
                rtt_us: pending.rtt_us,
                audio_muted,
                finished,
                worker: WorkerHandle {
                    stop,
                    threads: vec![rx_thread],
                },
            },
        );

        if let Some(reply) = pending.reply.take() {
            let _ = reply.send(Ok(session_id));
        }

        Ok(true)
    }

    fn fail_pending_viewer(&mut self, mut pending: PendingViewerStream, err: String) {
        self.keep_warm_deadlines.remove(&pending.session_id);
        remove_usp_viewer_presentation_slot(pending.session_id);
        pending.shutdown_transports_in_background();
        if let Some(prebuilt) = pending.prebuild_decoder.take() {
            recycle_prebuilt_in_background(prebuilt, Arc::clone(&self.decoder_cache));
        }
        if let Some(reply) = pending.reply.take() {
            let _ = reply.send(Err(err.clone()));
        }
        let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
            request_id: pending.request_id,
            session_id: pending.session_id,
            target: Some(pending.peer_id),
            reason: err,
            is_error: true,
        });
    }

    /// Handles an incoming `ControlMessage::StreamRejected` on the viewer peer.
    pub(crate) fn handle_incoming_rejected(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        reason: String,
    ) -> bool {
        if self
            .pending_viewers
            .get(peer_id)
            .is_some_and(|p| p.session_id == session_id)
            && let Some(pending) = self.pending_viewers.remove(peer_id)
        {
            self.fail_pending_viewer(pending, reason);
            return true;
        }
        false
    }

    /// Handles an incoming `ControlMessage::StreamStop` from a remote peer (either side).
    pub(crate) fn handle_incoming_stop(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        reason: Option<String>,
    ) {
        // 1. Check if we are the sender streaming to `peer_id`.
        if self
            .active_senders
            .get(peer_id)
            .is_some_and(|s| s.session_id == session_id)
            && let Some(sender) = self.active_senders.remove(peer_id)
        {
            sender.worker.stop_in_background();
        }

        // 2. Check if we are the viewer with a pending offer to `peer_id`.
        if self
            .pending_viewers
            .get(peer_id)
            .is_some_and(|p| p.session_id == session_id)
            && let Some(mut pending) = self.pending_viewers.remove(peer_id)
        {
            let msg = reason
                .clone()
                .unwrap_or_else(|| "remote peer stopped stream".to_owned());
            let is_error = is_error_stop_reason(&msg);
            self.keep_warm_deadlines.remove(&session_id);
            remove_usp_viewer_presentation_slot(session_id);
            pending.shutdown_transports_in_background();
            if let Some(prebuilt) = pending.prebuild_decoder.take() {
                recycle_prebuilt_in_background(prebuilt, Arc::clone(&self.decoder_cache));
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(msg.clone()));
            }
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: pending.request_id,
                session_id,
                target: Some(peer_id.clone()),
                reason: msg,
                is_error,
            });
        }

        // 3. Check if we are the viewer actively receiving from `peer_id`.
        if self
            .active_viewers
            .get(&session_id)
            .is_some_and(|v| v.target.as_ref() == Some(peer_id))
            && let Some(active) = self.active_viewers.remove(&session_id)
        {
            let msg = reason.unwrap_or_else(|| "remote peer stopped stream".to_owned());
            let is_error = is_error_stop_reason(&msg);
            self.keep_warm_deadlines.remove(&session_id);
            remove_usp_viewer_presentation_slot(session_id);
            active.worker.stop_in_background();
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: active.request_id,
                session_id,
                target: Some(peer_id.clone()),
                reason: msg,
                is_error,
            });
        }
    }

    /// Stops local viewer stream(s) (pending or active).
    ///
    /// - `Some(sid)` stops ONLY session `sid`, leaving all other concurrent peer streams running.
    /// - `None` stops ALL active and pending viewer streams cleanly.
    ///
    /// Returns every remote `(peer_id, session_id)` pair that should receive `ControlMessage::StreamStop`.
    pub(crate) fn stop_viewer_stream(
        &mut self,
        session_id: Option<u64>,
        reason: &str,
    ) -> Vec<(DeviceId, u64)> {
        self.stop_viewer_stream_internal(session_id, reason, true)
    }

    fn stop_viewer_stream_internal(
        &mut self,
        session_id: Option<u64>,
        reason: &str,
        emit_stopped: bool,
    ) -> Vec<(DeviceId, u64)> {
        let mut remote_to_notify = Vec::new();

        if let Some(sid) = session_id {
            self.keep_warm_deadlines.remove(&sid);
            remove_usp_viewer_presentation_slot(sid);
            let pending_peer = self
                .pending_viewers
                .iter()
                .find_map(|(peer_id, p)| (p.session_id == sid).then(|| peer_id.clone()));
            if let Some(peer_id) = pending_peer
                && let Some(pending) = self.pending_viewers.remove(&peer_id)
            {
                remote_to_notify.push(self.finish_stopped_pending_viewer(
                    pending,
                    reason,
                    emit_stopped,
                ));
            }
            if let Some(active) = self.active_viewers.remove(&sid)
                && let Some(remote) =
                    self.finish_stopped_active_viewer(active, reason, emit_stopped)
            {
                remote_to_notify.push(remote);
            }
        } else {
            self.keep_warm_deadlines.clear();
            let pending_list: Vec<PendingViewerStream> =
                self.pending_viewers.drain().map(|(_, p)| p).collect();
            for pending in pending_list {
                remove_usp_viewer_presentation_slot(pending.session_id);
                remote_to_notify.push(self.finish_stopped_pending_viewer(
                    pending,
                    reason,
                    emit_stopped,
                ));
            }
            let active_list: Vec<ActiveViewerStream> =
                self.active_viewers.drain().map(|(_, a)| a).collect();
            for active in active_list {
                remove_usp_viewer_presentation_slot(active.session_id);
                if let Some(remote) =
                    self.finish_stopped_active_viewer(active, reason, emit_stopped)
                {
                    remote_to_notify.push(remote);
                }
            }
        }

        remote_to_notify
    }

    /// Stops local viewer stream(s) (pending or active) scoped strictly to `target`:
    ///
    /// - `Some(peer_id)` stops ONLY `peer_id`'s pending/active viewer stream(s) and returns all
    ///   `(peer_id, session_id)` pairs that should receive `ControlMessage::StreamStop`.
    /// - `None` stops ONLY local loopback viewer stream(s) (`target == None`), leaving every
    ///   remote peer's stream untouched.
    pub(crate) fn stop_viewer_stream_for_target(
        &mut self,
        target: Option<&DeviceId>,
        reason: &str,
    ) -> Vec<(DeviceId, u64)> {
        if let Some(peer_id) = target {
            self.stop_viewer_streams_for_peer(peer_id, reason, true)
        } else {
            self.stop_local_loopback_viewers(reason, true);
            Vec::new()
        }
    }

    fn stop_viewer_stream_for_peer(
        &mut self,
        peer_id: &DeviceId,
        reason: &str,
        emit_stopped: bool,
    ) -> Option<(DeviceId, u64)> {
        self.stop_viewer_streams_for_peer(peer_id, reason, emit_stopped)
            .pop()
    }

    fn stop_viewer_streams_for_peer(
        &mut self,
        peer_id: &DeviceId,
        reason: &str,
        emit_stopped: bool,
    ) -> Vec<(DeviceId, u64)> {
        let mut remote_to_notify = Vec::new();
        if let Some(pending) = self.pending_viewers.remove(peer_id) {
            self.keep_warm_deadlines.remove(&pending.session_id);
            remove_usp_viewer_presentation_slot(pending.session_id);
            remote_to_notify.push(self.finish_stopped_pending_viewer(
                pending,
                reason,
                emit_stopped,
            ));
        }
        let active_sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter_map(|(&sid, v)| (v.target.as_ref() == Some(peer_id)).then_some(sid))
            .collect();
        for sid in active_sids {
            self.keep_warm_deadlines.remove(&sid);
            remove_usp_viewer_presentation_slot(sid);
            if let Some(active) = self.active_viewers.remove(&sid)
                && let Some(remote) =
                    self.finish_stopped_active_viewer(active, reason, emit_stopped)
            {
                remote_to_notify.push(remote);
            }
        }
        remote_to_notify
    }

    fn stop_local_loopback_viewers(&mut self, reason: &str, emit_stopped: bool) {
        let local_sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter_map(|(&sid, v)| v.target.is_none().then_some(sid))
            .collect();
        for sid in local_sids {
            self.keep_warm_deadlines.remove(&sid);
            remove_usp_viewer_presentation_slot(sid);
            if let Some(active) = self.active_viewers.remove(&sid) {
                let _ = self.finish_stopped_active_viewer(active, reason, emit_stopped);
            }
        }
    }

    fn finish_stopped_pending_viewer(
        &self,
        mut pending: PendingViewerStream,
        reason: &str,
        emit_stopped: bool,
    ) -> (DeviceId, u64) {
        let sid = pending.session_id;
        let peer = pending.peer_id.clone();
        pending.shutdown_transports_in_background();
        if let Some(prebuilt) = pending.prebuild_decoder.take() {
            recycle_prebuilt_in_background(prebuilt, Arc::clone(&self.decoder_cache));
        }
        if let Some(reply) = pending.reply.take() {
            let _ = reply.send(Err(reason.to_owned()));
        }
        if emit_stopped {
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: pending.request_id,
                session_id: sid,
                target: Some(peer.clone()),
                reason: reason.to_owned(),
                is_error: false,
            });
        }
        (peer, sid)
    }

    fn finish_stopped_active_viewer(
        &self,
        active: ActiveViewerStream,
        reason: &str,
        emit_stopped: bool,
    ) -> Option<(DeviceId, u64)> {
        let sid = active.session_id;
        let target = active.target.clone();
        active.worker.stop_in_background();
        if emit_stopped {
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: active.request_id,
                session_id: sid,
                target: target.clone(),
                reason: reason.to_owned(),
                is_error: false,
            });
        }
        target.map(|peer| (peer, sid))
    }

    /// Stops every USP sender & viewer session associated with `peer_id` on disconnect,
    /// leaving all other peers' concurrent viewer & sender streams running uninterrupted.
    pub(crate) fn stop_all_for_peer(&mut self, peer_id: &DeviceId, reason: &str) {
        self.udp_fallback_peers.remove(peer_id);
        if let Some(sender) = self.active_senders.remove(peer_id) {
            sender.worker.stop_in_background();
        }
        if let Some(mut pending) = self.pending_viewers.remove(peer_id) {
            let sid = pending.session_id;
            self.keep_warm_deadlines.remove(&sid);
            remove_usp_viewer_presentation_slot(sid);
            pending.shutdown_transports_in_background();
            if let Some(prebuilt) = pending.prebuild_decoder.take() {
                recycle_prebuilt_in_background(prebuilt, Arc::clone(&self.decoder_cache));
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(format!("peer disconnected: {reason}")));
            }
            let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                request_id: pending.request_id,
                session_id: sid,
                target: Some(peer_id.clone()),
                reason: format!("peer disconnected: {reason}"),
                is_error: true,
            });
        }
        let active_sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter_map(|(&sid, v)| (v.target.as_ref() == Some(peer_id)).then_some(sid))
            .collect();
        for sid in active_sids {
            self.keep_warm_deadlines.remove(&sid);
            remove_usp_viewer_presentation_slot(sid);
            if let Some(active) = self.active_viewers.remove(&sid) {
                active.worker.stop_in_background();
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id: active.request_id,
                    session_id: sid,
                    target: Some(peer_id.clone()),
                    reason: format!("peer disconnected: {reason}"),
                    is_error: true,
                });
            }
        }
    }

    /// Re-evaluates screen-capture permissions for all active outbound senders and immediately
    /// tears down any stream whose permission was revoked.
    ///
    /// Returns `(peer_id, session_id)` pairs that were revoked so the hub sends `StreamStop`.
    pub(crate) fn enforce_sender_permissions<F>(
        &mut self,
        mut is_allowed: F,
    ) -> Vec<(DeviceId, u64)>
    where
        F: FnMut(&DeviceId) -> bool,
    {
        let revoked_peers: Vec<DeviceId> = self
            .active_senders
            .keys()
            .filter(|peer_id| !is_allowed(peer_id))
            .cloned()
            .collect();
        let mut stopped = Vec::with_capacity(revoked_peers.len());
        for peer_id in revoked_peers {
            if let Some(sender) = self.active_senders.remove(&peer_id) {
                stopped.push((peer_id, sender.session_id));
                sender.worker.stop_in_background();
            }
        }
        stopped
    }

    /// Expires unanswered outbound `StreamOffer`s past their negotiation deadline.
    pub(crate) fn sweep_expired_offers(&mut self, now: Instant) -> Vec<(DeviceId, u64)> {
        let expired_peers: Vec<DeviceId> = self
            .pending_viewers
            .iter()
            .filter(|&(_, p)| now >= p.deadline)
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        let mut expired = Vec::with_capacity(expired_peers.len());
        for peer_id in expired_peers {
            if let Some(pending) = self.pending_viewers.remove(&peer_id) {
                expired.push((pending.peer_id.clone(), pending.session_id));
                self.fail_pending_viewer(
                    pending,
                    "stream negotiation timed out waiting for peer".to_owned(),
                );
            }
        }
        expired
    }

    /// Synchronously tears down and joins every USP worker thread and UDP socket on hub shutdown.
    pub(crate) fn shutdown_all(&mut self) {
        self.keep_warm_deadlines.clear();
        for (_, mut pending) in self.pending_viewers.drain() {
            remove_usp_viewer_presentation_slot(pending.session_id);
            pending.shutdown_transports_sync();
            if let Some(prebuilt) = pending.prebuild_decoder.take() {
                let _ = prebuilt.handle.join();
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err("hub shut down".to_owned()));
            }
        }

        // Signal all stop flags first so threads shut down in parallel before joining.
        for active in self.active_viewers.values() {
            active.worker.signal_stop();
        }
        for sender in self.active_senders.values() {
            sender.worker.signal_stop();
        }

        for (sid, active) in self.active_viewers.drain() {
            remove_usp_viewer_presentation_slot(sid);
            active.worker.stop_and_join();
        }
        for (_, sender) in self.active_senders.drain() {
            sender.worker.stop_and_join();
        }
        // Drain cached decoders under lock, then drop OS/HW decoder handles OUTSIDE the lock.
        let cached = if let Ok(mut guard) = self.decoder_cache.lock() {
            std::mem::take(&mut *guard)
        } else {
            Vec::new()
        };
        drop(cached);
    }
}

struct WorkerCountGuard(Arc<AtomicUsize>);

impl Drop for WorkerCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct FinishFlagGuard(Arc<AtomicBool>);

impl Drop for FinishFlagGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn is_error_stop_reason(reason: &str) -> bool {
    reason.starts_with("user_denied")
        || reason.starts_with("permission_revoked")
        || reason.starts_with("missing_os_permission")
        || reason.starts_with("stopped_by_host")
        || reason.contains("error")
        || reason.contains("failed")
        || reason.contains("denied")
}

fn random_bytes_16() -> Result<[u8; 16], String> {
    let mut out = [0u8; 16];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| "OS CSPRNG failed generating USP session_id".to_owned())?;
    Ok(out)
}

fn random_bytes_32() -> Result<[u8; 32], String> {
    let mut out = [0u8; 32];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| "OS CSPRNG failed generating USP session_nonce".to_owned())?;
    Ok(out)
}

fn bind_addr_for_peer_ip(ip: IpAddr) -> SocketAddr {
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        IpAddr::V6(v6) if v6.is_loopback() => SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    }
}

fn bind_usp_udp_transport(
    creds: &SessionCredentials,
    role: SessionRole,
    bind_addr: SocketAddr,
    peer_addr: SocketAddr,
    allow_peer_roaming: bool,
) -> Result<Arc<UdpMediaTransport>, String> {
    let cipher = creds
        .derive_cipher(role)
        .map_err(|e| format!("failed to derive 0-RTT USP media cipher: {e}"))?;
    let mut cfg = UdpTransportConfig::new(bind_addr, peer_addr);
    cfg.poll_mode = PollMode::Blocking {
        poll_timeout: Duration::from_millis(2),
    };
    cfg.pool_capacity = PRODUCTION_UDP_POOL_CAPACITY;
    cfg.tx_queue_capacity = cfg.tx_queue_capacity.max(cfg.pool_capacity);
    cfg.rx_queue_capacity = cfg.rx_queue_capacity.max(cfg.pool_capacity);
    cfg.pool_buf_size = LAN_JUMBO_MTU_BYTES;
    cfg.mtu = MtuConfig {
        initial_mtu: SAFE_ETHERNET_MTU,
        ..MtuConfig::default()
    };
    cfg.allow_peer_roaming = allow_peer_roaming;
    UdpMediaTransport::bind(cfg, cipher)
        .map(Arc::new)
        .map_err(|e| format!("failed to bind USP UDP media socket: {e}"))
}

fn connect_usp_relay_transport(
    creds: &SessionCredentials,
    role: SessionRole,
    relay_addr: SocketAddr,
    pacer: Option<Arc<dyn PacerHook>>,
) -> Result<Arc<dyn MediaDatagramTransport>, String> {
    let cipher = creds
        .derive_cipher(role)
        .map_err(|e| format!("failed to derive 0-RTT USP relay cipher: {e}"))?;
    let relay_id = derive_relay_session_id(&creds.exporter_secret, &creds.session_id);
    let mut cfg = RelayTransportConfig::new(relay_addr, relay_id, role);
    cfg.local_bind = bind_addr_for_peer_ip(relay_addr.ip());
    if let Some(pacer) = pacer {
        cfg = cfg.with_pacer(pacer);
    }
    RelayMediaTransport::connect(cfg, cipher)
        .map(|t| Arc::new(t) as Arc<dyn MediaDatagramTransport>)
        .map_err(|e| format!("failed to connect USP encrypted relay {relay_addr}: {e}"))
}

fn attach_ubr3_relay_transport(
    prebound: PreboundUbr3Relay,
    creds: &SessionCredentials,
    role: SessionRole,
    pacer: Option<Arc<dyn PacerHook>>,
) -> Result<Arc<dyn MediaDatagramTransport>, String> {
    let cipher = creds
        .derive_cipher(role)
        .map_err(|e| format!("failed to derive 0-RTT USP UBR3 relay cipher: {e}"))?;
    let ticket = unbezel_relay_proto::Ticket::new(prebound.lease.circuit, &prebound.lease.secret);
    let mut cfg = Ubr3TransportConfig::new(prebound.lease.udp_addr, prebound.lease.side);
    if let Some(pacer) = pacer {
        cfg = cfg.with_pacer(pacer);
    }
    Ubr3MediaTransport::from_validated_socket(prebound.socket, cfg, ticket, cipher)
        .map(|t| Arc::new(t) as Arc<dyn MediaDatagramTransport>)
        .map_err(|e| format!("failed to construct UBR3 media transport: {e}"))
}

fn shutdown_udp_in_background(udp: Arc<UdpMediaTransport>) {
    let _ = std::thread::Builder::new()
        .name("unbezel-usp-udp-close".to_owned())
        .spawn(move || {
            udp.shutdown();
        });
}

fn shutdown_transport_in_background(transport: Arc<dyn MediaDatagramTransport>) {
    let _ = std::thread::Builder::new()
        .name("unbezel-usp-transport-close".to_owned())
        .spawn(move || {
            transport.shutdown();
        });
}

fn shutdown_optional_transports(
    udp: Option<Arc<UdpMediaTransport>>,
    quic: Option<Arc<dyn MediaDatagramTransport>>,
) {
    if let Some(u) = udp {
        shutdown_udp_in_background(u);
    }
    if let Some(q) = quic {
        shutdown_transport_in_background(q);
    }
}

struct ResolvedOfferTransport {
    udp: Option<Arc<UdpMediaTransport>>,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    viewer_udp_port: u16,
    initial_mtu: usize,
    fell_back_from_udp: bool,
}

fn resolve_offer_transport<F>(
    policy: UdpBindPolicy,
    try_bind_udp: F,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
) -> Result<ResolvedOfferTransport, String>
where
    F: FnOnce() -> Result<Arc<UdpMediaTransport>, String>,
{
    match policy {
        UdpBindPolicy::QuicFallbackOnly | UdpBindPolicy::EncryptedRelayOnly => {
            let Some(fallback) = quic_fallback else {
                return Err(
                    "fallback_transport_unavailable: non-UDP fallback requested without attached transport"
                        .to_owned(),
                );
            };
            let mtu = fallback
                .active_mtu()
                .clamp(512, QUIC_FALLBACK_DEFAULT_MTU.min(SAFE_ETHERNET_MTU));
            Ok(ResolvedOfferTransport {
                udp: None,
                quic_fallback: Some(fallback),
                viewer_udp_port: 0,
                initial_mtu: mtu,
                fell_back_from_udp: false,
            })
        }
        UdpBindPolicy::PreferRawUdp => match try_bind_udp() {
            Ok(udp) => {
                let port = udp.local_addr().port();
                Ok(ResolvedOfferTransport {
                    udp: Some(udp),
                    quic_fallback,
                    viewer_udp_port: port,
                    initial_mtu: SAFE_ETHERNET_MTU,
                    fell_back_from_udp: false,
                })
            }
            Err(udp_err) => {
                if let Some(fallback) = quic_fallback {
                    let mtu = fallback
                        .active_mtu()
                        .clamp(512, QUIC_FALLBACK_DEFAULT_MTU.min(SAFE_ETHERNET_MTU));
                    Ok(ResolvedOfferTransport {
                        udp: None,
                        quic_fallback: Some(fallback),
                        viewer_udp_port: 0,
                        initial_mtu: mtu,
                        fell_back_from_udp: true,
                    })
                } else {
                    Err(udp_err)
                }
            }
        },
    }
}

struct ResolvedSenderTransport {
    transport: Arc<dyn MediaDatagramTransport>,
    pacer: Option<Arc<MicrosecondPacer>>,
    sender_udp_port: u16,
    selected_transport: TransportMode,
    effective_mtu: usize,
}

fn resolve_sender_transport<F>(
    accept: &StreamAccept,
    policy: UdpBindPolicy,
    try_bind_udp: F,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    fallback_pacer: Option<Arc<MicrosecondPacer>>,
) -> Result<ResolvedSenderTransport, String>
where
    F: FnOnce() -> Result<(Arc<UdpMediaTransport>, Option<Arc<MicrosecondPacer>>), String>,
{
    let use_raw_udp =
        accept.selected_transport == TransportMode::RawUdp && policy == UdpBindPolicy::PreferRawUdp;

    if use_raw_udp {
        match try_bind_udp() {
            Ok((udp, pacer)) => {
                let port = udp.local_addr().port();
                if port == 0 {
                    udp.shutdown();
                    return Err("udp_bind_failed: missing bound sender UDP port".to_owned());
                }
                if let Some(unused_quic) = quic_fallback {
                    shutdown_transport_in_background(unused_quic);
                }
                let mtu = usize::from(accept.negotiated_mtu).clamp(512, SAFE_ETHERNET_MTU);
                return Ok(ResolvedSenderTransport {
                    transport: udp as Arc<dyn MediaDatagramTransport>,
                    pacer,
                    sender_udp_port: port,
                    selected_transport: TransportMode::RawUdp,
                    effective_mtu: mtu,
                });
            }
            Err(udp_err) => {
                let Some(fallback) = quic_fallback else {
                    return Err(format!("udp_bind_failed: {udp_err}"));
                };
                let mtu = usize::from(accept.negotiated_mtu)
                    .min(fallback.active_mtu())
                    .clamp(512, SAFE_ETHERNET_MTU);
                return Ok(ResolvedSenderTransport {
                    transport: fallback,
                    pacer: fallback_pacer,
                    sender_udp_port: 0,
                    selected_transport: TransportMode::QuicDatagramFallback,
                    effective_mtu: mtu,
                });
            }
        }
    }

    let Some(fallback) = quic_fallback else {
        return Err(
            "quic_fallback_unavailable: QuicDatagramFallback requested but no QUIC datagram transport is attached"
                .to_owned(),
        );
    };
    let mtu = usize::from(accept.negotiated_mtu)
        .min(fallback.active_mtu())
        .clamp(512, SAFE_ETHERNET_MTU);
    Ok(ResolvedSenderTransport {
        transport: fallback,
        pacer: fallback_pacer,
        sender_udp_port: 0,
        selected_transport: TransportMode::QuicDatagramFallback,
        effective_mtu: mtu,
    })
}

/// Computes even, codec-safe `(stream_w, stream_h, logical_w, logical_h)` from a display spec.
///
/// Honors `HiDPI` `scale_factor` (e.g. macOS Retina `1512×982 @ 2×` -> native `3024×1964` pixels)
/// while keeping `logical_w`/`logical_h` aligned with the OS pointer coordinate space, and scales
/// both axes uniformly under `max_width` and `MAX_STREAM_HEIGHT` (`2160`) so aspect ratio is
/// preserved for 1080p, 2K, 3440×1440 ultrawide, 16:10 Retina, and 4K displays.
fn compute_stream_dimensions(display: DisplaySpec, max_width: u32) -> (u32, u32, u32, u32) {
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
fn compute_external_encoded_dimensions(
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

fn external_encoded_usp_capabilities(offer: &StreamOffer) -> StreamCapabilities {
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
    caps.supported_codecs = if offer.capabilities.supported_codecs.contains(&CodecMode::H264) {
        vec![CodecMode::H264]
    } else {
        vec![CodecMode::Hevc, CodecMode::H264]
    };
    caps
}

const fn encoded_codec_to_wire(codec: EncodedVideoCodec) -> CodecMode {
    match codec {
        EncodedVideoCodec::H264 => CodecMode::H264,
        EncodedVideoCodec::Hevc => CodecMode::Hevc,
    }
}

const fn encoded_codec_to_hw(codec: EncodedVideoCodec) -> VideoCodec {
    match codec {
        EncodedVideoCodec::H264 => VideoCodec::H264,
        EncodedVideoCodec::Hevc => VideoCodec::Hevc,
    }
}

fn filter_supported_video_codecs(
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

fn has_hw_video_codec(codecs: &[CodecMode]) -> bool {
    codecs.iter().any(|c| wire_to_video_codec(*c).is_some())
}

/// Coerces viewer-requested video modes to `SharpDesktop` (tile/hybrid lossless-sharp path) when
/// the local viewer advertises zero hardware video decoders (e.g. mobile builds or hosts without
/// HW decode) while supporting `SharpDesktop`, preventing `NoCommonCodec` rejections.
fn resolve_viewer_offer_mode(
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
fn negotiate_sender_stream_accept(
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

fn recommended_lan_initial_bitrate_bps(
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

fn local_usp_capabilities() -> StreamCapabilities {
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
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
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
fn local_viewer_usp_capabilities() -> StreamCapabilities {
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

fn build_cursor_source(
    mode: UspCaptureMode,
    cfg: CursorCaptureConfig,
) -> Option<Box<dyn CursorCaptureSource>> {
    match mode {
        UspCaptureMode::Synthetic => Some(Box::new(SyntheticCursorSource::new(cfg))),
        UspCaptureMode::Native => create_hardware_cursor_capture(cfg).ok(),
        UspCaptureMode::PlatformScreenCapture => None,
    }
}

fn build_and_start_audio_capture(
    stop: &WorkerStop,
    mode: UspCaptureMode,
    enable_audio: bool,
) -> Option<Box<dyn AudioCaptureSource>> {
    if !enable_audio || stop.stopped() {
        return None;
    }
    let mut src: Box<dyn AudioCaptureSource> = match mode {
        UspCaptureMode::Synthetic => Box::new(SyntheticAudioCaptureSource::new()),
        UspCaptureMode::Native => create_hardware_audio_capture().ok()?,
        UspCaptureMode::PlatformScreenCapture => return None,
    };
    if !stop.stopped() && src.start().is_ok() {
        Some(src)
    } else {
        None
    }
}

fn build_audio_render_sink(
    mode: UspCaptureMode,
    enable_audio: bool,
) -> Option<Box<dyn AudioRenderSink>> {
    if !enable_audio {
        return None;
    }
    let mut sink: Box<dyn AudioRenderSink> = match mode {
        UspCaptureMode::Synthetic => Box::new(NullAudioRenderSink::new()),
        UspCaptureMode::Native | UspCaptureMode::PlatformScreenCapture => {
            create_hardware_audio_renderer()
                .unwrap_or_else(|_| Box::new(NullAudioRenderSink::new()))
        }
    };
    if sink.start().is_ok() {
        Some(sink)
    } else {
        let mut fallback = NullAudioRenderSink::new();
        let _ = fallback.start();
        Some(Box::new(fallback))
    }
}

fn bgra_to_rgba_alpha_arc(bgra: &[u8]) -> Arc<[u8]> {
    let usable_bytes = bgra.len() & !3;
    let mut arc: Arc<[u8]> = std::iter::repeat_n(0u8, usable_bytes).collect();
    if let Some(dst) = Arc::get_mut(&mut arc) {
        let (src_px, _) = bgra[..usable_bytes].as_chunks::<4>();
        let (dst_px, _) = dst.as_chunks_mut::<4>();
        for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
    arc
}

fn select_encoder_candidates(preferred: CodecMode, offered: &[CodecMode]) -> Vec<VideoCodec> {
    let raw: &[VideoCodec] = match preferred {
        CodecMode::H264 => &[VideoCodec::H264, VideoCodec::Hevc],
        CodecMode::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        _ => &[VideoCodec::Hevc, VideoCodec::H264],
    };
    if offered.is_empty() {
        return raw.to_vec();
    }
    raw.iter()
        .copied()
        .filter(|vc| offered.contains(&video_codec_to_wire(*vc)))
        .collect()
}

fn hw_chroma_to_wire(chroma: unbezel_stream_hw::ChromaFormat) -> ChromaFormat {
    match chroma {
        unbezel_stream_hw::ChromaFormat::Yuv420 => ChromaFormat::Yuv420,
        unbezel_stream_hw::ChromaFormat::Yuv444 => ChromaFormat::Yuv444,
    }
}

fn hw_bit_depth_to_wire(bit_depth: unbezel_stream_hw::BitDepth) -> BitDepth {
    match bit_depth {
        unbezel_stream_hw::BitDepth::Bit8 => BitDepth::Bit8,
        unbezel_stream_hw::BitDepth::Bit10 => BitDepth::Bit10,
    }
}

#[allow(clippy::too_many_arguments)]
fn try_create_hw_encoder(
    preferred: CodecMode,
    offered_codecs: &[CodecMode],
    width: u32,
    height: u32,
    fps: u32,
    slice_count: u8,
    chroma: ChromaFormat,
    bit_depth: BitDepth,
    hdr: bool,
    initial_bitrate_bps: Option<u32>,
    enable_ltr: bool,
) -> Option<(
    CodecMode,
    ChromaFormat,
    BitDepth,
    Box<dyn HardwareVideoEncoder>,
)> {
    for codec in select_encoder_candidates(preferred, offered_codecs) {
        let want_chroma = if codec == VideoCodec::Hevc {
            chroma
        } else {
            ChromaFormat::Yuv420
        };
        let chroma_attempts: &[ChromaFormat] = if want_chroma == ChromaFormat::Yuv444 {
            &[ChromaFormat::Yuv444, ChromaFormat::Yuv420]
        } else {
            &[ChromaFormat::Yuv420]
        };
        for &attempt_chroma in chroma_attempts {
            let mut cfg = EncodeConfig::low_latency(width, height, fps, codec);
            cfg.slice_count = slice_count.clamp(1, 16);
            cfg.chroma_format = wire_to_chroma(attempt_chroma);
            cfg.bit_depth = wire_to_bit_depth(bit_depth);
            cfg.hdr = hdr;
            cfg.intra_refresh = true;
            if let Some(bps) = initial_bitrate_bps {
                cfg.bitrate_bps = bps.max(300_000);
            }
            if let Ok(enc) = create_hardware_encoder_with_ltr(cfg, enable_ltr) {
                let effective_chroma = hw_chroma_to_wire(enc.effective_chroma_format());
                let effective_bit_depth = hw_bit_depth_to_wire(enc.effective_bit_depth());
                return Some((
                    video_codec_to_wire(codec),
                    effective_chroma,
                    effective_bit_depth,
                    enc,
                ));
            }
        }
    }
    None
}

fn build_receiver_decoder(
    mode: StreamMode,
    selected_codec: CodecMode,
    width: u32,
    height: u32,
    chroma: ChromaFormat,
    bit_depth: BitDepth,
    hdr: bool,
) -> Result<Option<Box<dyn HardwareVideoDecoder>>, String> {
    if mode == StreamMode::SharpDesktop || selected_codec == CodecMode::YCoCgRLossless {
        return Ok(None);
    }
    let Some(codec) = wire_to_video_codec(selected_codec) else {
        return Ok(None);
    };
    let mut cfg = DecodeConfig::low_latency(width, height, codec);
    #[cfg(target_os = "macos")]
    {
        // Output native planar NV12/P010 `IOSurface` directly into `MacMetalSurfacePresenter`
        // (half memory bandwidth vs BGRA8; VideoToolbox also auto-selects 444 bi-planar when
        // `chroma == Yuv444`).
        cfg.output_format = if bit_depth == BitDepth::Bit10 || hdr {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        };
    }
    #[cfg(not(target_os = "macos"))]
    {
        cfg.output_format = PixelFormat::Bgra8;
    }
    cfg.chroma_format = wire_to_chroma(chroma);
    cfg.bit_depth = wire_to_bit_depth(bit_depth);
    cfg.hdr = hdr;
    // Always fail negotiation if the sender negotiated a video codec (`Hevc`/`H264`/`Av1`)
    // that cannot be decoded locally; returning `Ok(None)` would abort mid-stream in
    // `UspReceiver::decode_completed_video_frame` on the first motion frame.
    create_hardware_decoder(cfg)
        .map(Some)
        .map_err(|e| format!("hardware video decoder unavailable for {codec:?}: {e}"))
}

fn predict_receiver_decoder_key(
    mode: StreamMode,
    selected_display: DisplaySpec,
    offered_w: u32,
    offered_h: u32,
    target_is_phone: bool,
) -> Option<DecoderCacheKey> {
    if mode == StreamMode::SharpDesktop {
        return None;
    }
    if target_is_phone {
        let offer_max_dim = offered_w.max(offered_h);
        let (pred_w, pred_h, _, _) =
            compute_external_encoded_dimensions(selected_display, offer_max_dim);
        return Some(DecoderCacheKey {
            mode: StreamMode::UltraLowLatencyVideo,
            codec: CodecMode::H264,
            width: pred_w,
            height: pred_h,
            chroma: ChromaFormat::Yuv420,
            bit_depth: BitDepth::Bit8,
            hdr: false,
        });
    }
    let viewer_caps = local_viewer_usp_capabilities();
    let preferred_codec = viewer_caps
        .supported_codecs
        .into_iter()
        .find(|c| wire_to_video_codec(*c).is_some())?;
    let predicted_chroma = if preferred_codec == CodecMode::Hevc {
        viewer_caps
            .supported_chroma_formats
            .first()
            .copied()
            .unwrap_or(ChromaFormat::Yuv420)
    } else {
        ChromaFormat::Yuv420
    };
    Some(DecoderCacheKey {
        mode,
        codec: preferred_codec,
        width: offered_w,
        height: offered_h,
        chroma: predicted_chroma,
        bit_depth: BitDepth::Bit8,
        hdr: false,
    })
}

fn has_cached_decoder(cache: &ReceiverDecoderCache, key: DecoderCacheKey) -> bool {
    let Ok(guard) = cache.lock() else {
        return false;
    };
    guard.iter().any(|entry| {
        entry.key == key && entry.cached_at.elapsed() < RECEIVER_DECODER_CACHE_TTL
    })
}

fn take_cached_decoder(
    cache: &ReceiverDecoderCache,
    key: DecoderCacheKey,
) -> Option<Box<dyn HardwareVideoDecoder>> {
    let mut expired = Vec::new();
    let found = {
        let mut guard = cache.lock().ok()?;
        let mut idx = 0;
        while idx < guard.len() {
            if guard[idx].cached_at.elapsed() >= RECEIVER_DECODER_CACHE_TTL {
                expired.push(guard.swap_remove(idx));
            } else {
                idx += 1;
            }
        }
        guard
            .iter()
            .position(|entry| entry.key == key)
            .map(|pos| guard.remove(pos).decoder)
    };
    // Drop expired OS/HW decoders outside the mutex guard.
    drop(expired);
    found
}

fn store_cached_decoder(
    cache: &ReceiverDecoderCache,
    key: DecoderCacheKey,
    decoder: Box<dyn HardwareVideoDecoder>,
) {
    let mut evicted = Vec::new();
    if let Ok(mut guard) = cache.lock() {
        let mut idx = 0;
        while idx < guard.len() {
            if guard[idx].cached_at.elapsed() >= RECEIVER_DECODER_CACHE_TTL
                || guard[idx].key == key
            {
                evicted.push(guard.swap_remove(idx));
            } else {
                idx += 1;
            }
        }
        while guard.len() >= MAX_CACHED_RECEIVER_DECODERS {
            evicted.push(guard.remove(0));
        }
        guard.push(CachedReceiverDecoder {
            key,
            decoder,
            cached_at: Instant::now(),
        });
    }
    // Drop evicted/expired OS/HW decoders outside the mutex guard.
    drop(evicted);
}

fn spawn_decoder_prebuild(key: DecoderCacheKey) -> Option<PrebuiltReceiverDecoder> {
    let handle = std::thread::Builder::new()
        .name("unbezel-usp-dec-prebuild".to_owned())
        .spawn(move || {
            build_receiver_decoder(
                key.mode,
                key.codec,
                key.width,
                key.height,
                key.chroma,
                key.bit_depth,
                key.hdr,
            )
        })
        .ok()?;
    Some(PrebuiltReceiverDecoder { key, handle })
}

fn recycle_prebuilt_in_background(
    prebuilt: PrebuiltReceiverDecoder,
    cache: ReceiverDecoderCache,
) {
    let _ = std::thread::Builder::new()
        .name("unbezel-usp-dec-recycle".to_owned())
        .spawn(move || {
            if let Ok(Ok(Some(dec))) = prebuilt.handle.join() {
                store_cached_decoder(&cache, prebuilt.key, dec);
            }
        });
}

type AcquiredReceiverDecoder = (Option<Box<dyn HardwareVideoDecoder>>, &'static str);

fn acquire_receiver_decoder(
    key: DecoderCacheKey,
    prebuilt: Option<PrebuiltReceiverDecoder>,
    cache: &ReceiverDecoderCache,
) -> Result<AcquiredReceiverDecoder, String> {
    if key.mode == StreamMode::SharpDesktop || wire_to_video_codec(key.codec).is_none() {
        if let Some(pb) = prebuilt {
            recycle_prebuilt_in_background(pb, Arc::clone(cache));
        }
        return Ok((None, "none"));
    }
    if let Some(pb) = prebuilt {
        if pb.key == key {
            match pb.handle.join() {
                Ok(Ok(dec)) => return Ok((dec, "prebuilt")),
                Ok(Err(err)) => return Err(err),
                Err(_) => {}
            }
        } else {
            recycle_prebuilt_in_background(pb, Arc::clone(cache));
        }
    }
    if let Some(cached) = take_cached_decoder(cache, key) {
        return Ok((Some(cached), "cache_hit"));
    }
    let dec = build_receiver_decoder(
        key.mode,
        key.codec,
        key.width,
        key.height,
        key.chroma,
        key.bit_depth,
        key.hdr,
    )?;
    Ok((dec, "cold_build"))
}

fn build_loopback_codecs(
    requested_mode: StreamMode,
    width: u32,
    height: u32,
    fps: u32,
) -> LoopbackCodecs {
    if requested_mode == StreamMode::SharpDesktop {
        return LoopbackCodecs {
            mode: StreamMode::SharpDesktop,
            codec: CodecMode::YCoCgRLossless,
            chroma: ChromaFormat::Yuv420,
            initial_bitrate_bps: recommended_lan_initial_bitrate_bps(
                width,
                height,
                fps,
                ChromaFormat::Yuv420,
            ),
            encoder: None,
            decoder: None,
        };
    }
    let viewer_caps = local_viewer_usp_capabilities();
    let viewer_codecs = viewer_caps.supported_codecs;
    let preferred_loopback = viewer_codecs
        .iter()
        .copied()
        .find(|c| wire_to_video_codec(*c).is_some())
        .unwrap_or(CodecMode::Hevc);
    let loopback_chroma = if preferred_loopback == CodecMode::Hevc
        && has_hardware_hevc_444_encoder()
        && has_hardware_hevc_444_decoder()
    {
        ChromaFormat::Yuv444
    } else {
        ChromaFormat::Yuv420
    };
    let loopback_bps = u32::try_from(recommended_lan_initial_bitrate_bps(
        width,
        height,
        fps,
        loopback_chroma,
    ))
    .unwrap_or(u32::MAX);
    if let Some((wire_codec, eff_chroma, eff_bit_depth, enc)) = try_create_hw_encoder(
        preferred_loopback,
        &viewer_codecs,
        width,
        height,
        fps,
        1,
        loopback_chroma,
        BitDepth::Bit8,
        false,
        Some(loopback_bps),
        true,
    ) && let Ok(Some(dec)) = build_receiver_decoder(
        requested_mode,
        wire_codec,
        width,
        height,
        eff_chroma,
        eff_bit_depth,
        false,
    ) {
        let effective_initial_bps = u64::from(enc.config().bitrate_bps);
        return LoopbackCodecs {
            mode: requested_mode,
            codec: wire_codec,
            chroma: eff_chroma,
            initial_bitrate_bps: effective_initial_bps,
            encoder: Some(enc),
            decoder: Some(dec),
        };
    }
    // Graceful lossless hybrid fallback when no hardware codec is available (e.g. headless VM).
    let fallback_mode = if requested_mode == StreamMode::UltraLowLatencyVideo {
        StreamMode::HybridAdaptive
    } else {
        requested_mode
    };
    LoopbackCodecs {
        mode: fallback_mode,
        codec: CodecMode::YCoCgRLossless,
        chroma: ChromaFormat::Yuv420,
        initial_bitrate_bps: recommended_lan_initial_bitrate_bps(
            width,
            height,
            fps,
            ChromaFormat::Yuv420,
        ),
        encoder: None,
        decoder: None,
    }
}

/// Bridges Unbezel's existing [`ScreenCapture`] trait (PNG) into a [`VideoCaptureSource`] for
/// fallback on platforms without a native continuous GPU capture backend or mock tests.
struct PlatformScreenCaptureBridge {
    capture: Arc<dyn ScreenCapture>,
    width: u32,
    height: u32,
    running: bool,
    frame_id: u64,
}

impl std::fmt::Debug for PlatformScreenCaptureBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformScreenCaptureBridge")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("running", &self.running)
            .field("frame_id", &self.frame_id)
            .finish_non_exhaustive()
    }
}

impl VideoCaptureSource for PlatformScreenCaptureBridge {
    fn start(&mut self) -> HwResult<()> {
        // Probe once on startup so missing OS Screen Recording permission fails immediately.
        let req = ScreenCaptureRequest {
            request_id: 0,
            region: None,
            max_width: Some(self.width),
            format: ImageFormat::Png,
        };
        self.capture.capture_screen(&req).map_err(|e| {
            let msg = e.to_string();
            if msg.to_ascii_lowercase().contains("permission") || msg.contains("屏幕录制") {
                HwError::PermissionDenied(msg)
            } else {
                HwError::Capture(msg)
            }
        })?;
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.running = false;
        Ok(())
    }

    fn next_frame(&mut self, _timeout: Duration) -> HwResult<CapturedFrame> {
        if !self.running {
            return Err(HwError::Capture(
                "PlatformScreenCaptureBridge is not running".to_owned(),
            ));
        }
        let req = ScreenCaptureRequest {
            request_id: self.frame_id,
            region: None,
            max_width: Some(self.width),
            format: ImageFormat::Png,
        };
        let captured = self.capture.capture_screen(&req).map_err(|e| {
            let msg = e.to_string();
            if msg.to_ascii_lowercase().contains("permission") || msg.contains("屏幕录制") {
                HwError::PermissionDenied(msg)
            } else {
                HwError::Capture(msg)
            }
        })?;
        let (src_w, src_h, bgra) = decode_png_to_bgra(&captured.bytes)?;
        let fitted = if src_w == self.width && src_h == self.height {
            bgra
        } else {
            scale_bgra_nearest(&bgra, src_w, src_h, self.width, self.height)
        };
        let surface = Arc::new(CpuFrameSurface::from_bgra(self.width, self.height, fitted)?);
        let fid = self.frame_id;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(CapturedFrame {
            frame_id: fid,
            capture_ts_us: monotonic_now_us(),
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        })
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

fn decode_png_to_bgra(png_bytes: &[u8]) -> HwResult<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| HwError::Capture(format!("decode PNG header failed: {e}")))?;
    let mut raw = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|e| HwError::Capture(format!("decode PNG frame failed: {e}")))?;
    let bytes = &raw[..info.buffer_size()];
    let pixel_count = (info.width as usize) * (info.height as usize);
    let mut bgra = vec![0u8; pixel_count * 4];
    let (bgra_chunks, _) = bgra.as_chunks_mut::<4>();
    match info.color_type {
        png::ColorType::Rgba => {
            let (src_chunks, _) = bytes.as_chunks::<4>();
            for (src, dst) in src_chunks.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
        }
        png::ColorType::Rgb => {
            let (src_chunks, _) = bytes.as_chunks::<3>();
            for (src, dst) in src_chunks.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 0xFF;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            let (src_chunks, _) = bytes.as_chunks::<2>();
            for (src, dst) in src_chunks.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = src[1];
            }
        }
        png::ColorType::Grayscale => {
            for (&g, dst) in bytes.iter().zip(bgra_chunks.iter_mut()) {
                dst[0] = g;
                dst[1] = g;
                dst[2] = g;
                dst[3] = 0xFF;
            }
        }
        other @ png::ColorType::Indexed => {
            return Err(HwError::Capture(format!(
                "unsupported PNG color type: {other:?}"
            )));
        }
    }
    Ok((info.width, info.height, bgra))
}

fn scale_bgra_nearest(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let sw = src_w.max(1) as usize;
    let sh = src_h.max(1) as usize;
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let sy = (dy * sh) / dh;
        let src_row = sy * sw * 4;
        let dst_row = dy * dw * 4;
        for dx in 0..dw {
            let sx = (dx * sw) / dw;
            let si = src_row + sx * 4;
            let di = dst_row + dx * 4;
            if si + 4 <= src.len() && di + 4 <= out.len() {
                out[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
    }
    out
}

fn normalize_captured_frame(
    frame: CapturedFrame,
    target_w: u32,
    target_h: u32,
) -> HwResult<CapturedFrame> {
    if frame.width == target_w && frame.height == target_h {
        return Ok(frame);
    }
    let src_bgra = frame.surface.read_bgra()?;
    let scaled = scale_bgra_nearest(&src_bgra, frame.width, frame.height, target_w, target_h);
    let surface = Arc::new(CpuFrameSurface::from_bgra(target_w, target_h, scaled)?);
    Ok(CapturedFrame {
        frame_id: frame.frame_id,
        capture_ts_us: frame.capture_ts_us,
        width: target_w,
        height: target_h,
        pixel_format: PixelFormat::Bgra8,
        dirty_rects: Vec::new(),
        move_rects: Vec::new(),
        surface,
        is_idle: frame.is_idle,
    })
}

fn start_platform_capture_bridge(
    stop: &WorkerStop,
    screen_capture: Arc<dyn ScreenCapture>,
    width: u32,
    height: u32,
    context: &str,
) -> Result<(Box<dyn VideoCaptureSource>, UspCaptureMode), String> {
    let mut bridge = PlatformScreenCaptureBridge {
        capture: screen_capture,
        width,
        height,
        running: false,
        frame_id: 0,
    };
    stop.admit_capture()?;
    bridge.start().map_err(|e| match e {
        HwError::PermissionDenied(msg) => {
            format!("missing_os_permission: 缺少屏幕录制权限（{msg}）")
        }
        other => format!("{context}: {other}"),
    })?;
    Ok((Box::new(bridge), UspCaptureMode::PlatformScreenCapture))
}

fn resolve_display_selection(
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

#[allow(clippy::too_many_arguments)]
fn build_and_start_capture(
    stop: &WorkerStop,
    mode: UspCaptureMode,
    screen_capture: Arc<dyn ScreenCapture>,
    display_index: u32,
    width: u32,
    height: u32,
    fps: u32,
    show_cursor: bool,
    capture_audio: bool,
) -> Result<(Box<dyn VideoCaptureSource>, UspCaptureMode), String> {
    stop.admit_capture()?;
    let cap_cfg = CaptureConfig {
        display_index,
        width: Some(width),
        height: Some(height),
        fps,
        pixel_format: PixelFormat::Bgra8,
        show_cursor,
        capture_audio,
        queue_depth: 2,
    };

    match mode {
        UspCaptureMode::Synthetic => {
            let mut src = SyntheticCaptureSource::new(&cap_cfg)
                .map_err(|e| format!("synthetic capture init failed: {e}"))?;
            #[cfg(feature = "verify-stream")]
            if std::env::var("UNBEZEL_SYNTHETIC_CAPTURE").as_deref() == Ok("mixed") {
                src.exercise_transitions();
                if crate::verify_stream::enabled() {
                    src.set_input_marker(crate::verify_stream::marker);
                }
            }
            stop.admit_capture()?;
            src.start()
                .map_err(|e| format!("synthetic capture start failed: {e}"))?;
            Ok((Box::new(src), mode))
        }
        UspCaptureMode::PlatformScreenCapture => start_platform_capture_bridge(
            stop,
            screen_capture,
            width,
            height,
            "capture start failed",
        ),
        UspCaptureMode::Native => match create_hardware_capture(cap_cfg) {
            Ok(hw) => {
                #[cfg(target_os = "windows")]
                let mut hw: Box<dyn VideoCaptureSource> =
                    win_secure_capture::wrap_windows_capture(hw, display_index, width);
                #[cfg(not(target_os = "windows"))]
                let mut hw = hw;
                stop.admit_capture()?;
                match hw.start() {
                    Ok(()) => Ok((hw, mode)),
                    Err(HwError::PermissionDenied(msg)) => Err(format!(
                        "missing_os_permission: 缺少系统屏幕录制权限（{msg}）"
                    )),
                    Err(HwError::Capture(msg)) if msg.starts_with("secure_desktop_blocked:") => {
                        Err(msg)
                    }
                    Err(HwError::Unsupported(_)) => start_platform_capture_bridge(
                        stop,
                        screen_capture,
                        width,
                        height,
                        "fallback capture start failed",
                    ),
                    Err(other) => Err(format!("hardware capture start failed: {other}")),
                }
            }
            Err(HwError::PermissionDenied(msg)) => Err(format!(
                "missing_os_permission: 缺少系统屏幕录制权限（{msg}）"
            )),
            Err(HwError::Unsupported(_)) => start_platform_capture_bridge(
                stop,
                screen_capture,
                width,
                height,
                "fallback capture start failed",
            ),
            Err(other) => Err(format!("hardware capture init failed: {other}")),
        },
    }
}

struct SenderLifecycleParams {
    viewer_peer: DeviceId,
    viewer_ip: IpAddr,
    viewer_udp_port: u16,
    session_id: u64,
    local_device_id: DeviceId,
    local_display: DisplaySpec,
    local_monitors: Vec<MonitorRect>,
    capture_mode: UspCaptureMode,
    screen_capture: Arc<dyn ScreenCapture>,
    wan_relay_server: Option<SocketAddr>,
    prebound_ubr3: Option<PreboundUbr3Relay>,
    peer_relayed: bool,
    pending_resize: PendingSenderResize,
    diag: Arc<UspDiagnosticsRegistry>,
    log_store: Option<Arc<UnbezelLogStore>>,
}

#[allow(clippy::too_many_lines)]
fn run_remote_sender_lifecycle<F>(
    mut params: SenderLifecycleParams,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    send_control: F,
) where
    F: Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static,
{
    let offer_rx_at = Instant::now();
    let session_id = params.session_id;
    let send_control = stop.guard_control(send_control);
    let reject = |reason: String| {
        let _ = send_control(ControlMessage::StreamRejected { session_id, reason });
    };

    if stop.stopped() {
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        return;
    }

    let (eff_display_index, selected_display, logical_origin_x, logical_origin_y) =
        resolve_display_selection(
            params.local_display,
            &params.local_monitors,
            u32::from(payload.offer.stream_id),
        );

    if params.capture_mode == UspCaptureMode::Native
        && params.screen_capture.supports_encoded_video_stream()
    {
        let prebound_ubr3 = params.prebound_ubr3.take();
        run_external_encoded_sender_lifecycle(
            &params,
            selected_display,
            payload,
            stop,
            bind_policy,
            quic_fallback,
            prebound_ubr3,
            send_control,
        );
        return;
    }

    let (local_w, local_h, logical_width, logical_height) =
        compute_stream_dimensions(selected_display, u32::from(payload.offer.width));
    let mut local_caps = local_usp_capabilities();
    local_caps.max_width = local_w.min(u32::from(u16::MAX)) as u16;
    local_caps.max_height = local_h.min(u32::from(u16::MAX)) as u16;

    // Provisional negotiation before binding socket port: preserve QUIC fallback when offered.
    let provisional_port = u16::from(
        payload.offer.preferred_transport == TransportMode::RawUdp
            && params.viewer_udp_port != 0
            && bind_policy == UdpBindPolicy::PreferRawUdp,
    );
    let mut accept = negotiate_sender_stream_accept(&payload.offer, &local_caps, provisional_port);
    if !accept.accepted {
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        reject(format!("negotiation_rejected: {:?}", accept.reject_reason));
        return;
    }

    // Enforce even dimensions matching local display aspect ratio.
    let width = (u32::from(accept.negotiated_width) & !1).max(MIN_STREAM_DIM);
    let height = (u32::from(accept.negotiated_height) & !1).max(MIN_STREAM_DIM);
    let fps = u32::from(accept.negotiated_fps).clamp(1, 240);
    accept.negotiated_width = width as u16;
    accept.negotiated_height = height as u16;
    accept.negotiated_fps = fps as u16;

    let audio_enabled = accept.audio.is_some();
    let cursor_source = if accept.cursor_channel_enabled && !stop.stopped() {
        build_cursor_source(
            params.capture_mode,
            CursorCaptureConfig {
                display_origin_x: logical_origin_x,
                display_origin_y: logical_origin_y,
                logical_width,
                logical_height,
                stream_width: width,
                stream_height: height,
            },
        )
    } else {
        None
    };
    let show_cursor_in_video = cursor_source.is_none();

    // Hold a display+system keep-awake assertion for the active remote stream and wake a sleeping
    // display before starting native capture (prevents macOS ScreenCaptureKit timeouts on dark screens).
    let _stream_awake_guard = if params.capture_mode == UspCaptureMode::Native && !stop.stopped() {
        let guard = unbezel_platform::DisplaySleepAssertionGuard::acquire(
            "Unbezel Active Remote Screen Stream",
        )
        .ok();
        if unbezel_platform::local_screen_state().display_asleep {
            let _ = unbezel_platform::wake_display_and_wait(Duration::from_millis(1500));
        }
        guard
    } else {
        None
    };

    let (mut capture, actual_capture) = match build_and_start_capture(
        stop,
        params.capture_mode,
        params.screen_capture,
        eff_display_index,
        width,
        height,
        fps,
        show_cursor_in_video,
        audio_enabled,
    ) {
        Ok(c) => c,
        Err(reason) => {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            reject(reason);
            return;
        }
    };
    if stop.stopped() {
        let _ = capture.stop();
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        return;
    }
    let audio_capture = build_and_start_audio_capture(stop, params.capture_mode, audio_enabled);

    let is_relayed_tx = bind_policy != UdpBindPolicy::PreferRawUdp
        || params.prebound_ubr3.is_some()
        || accept.selected_transport == TransportMode::QuicDatagramFallback;

    let exporter_secret = derive_usp_exporter_secret(
        params.viewer_peer.as_str(),
        params.local_device_id.as_str(),
        &payload.sender_cert_fp,
        session_id,
        &payload.offer.session_id,
        &payload.session_nonce,
    );
    let creds = match SessionCredentials::new(
        exporter_secret,
        payload.offer.session_id,
        payload.offer.stream_id,
    ) {
        Ok(c) => c.with_cipher_suite(accept.selected_cipher),
        Err(e) => {
            let _ = capture.stop();
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            reject(format!("invalid_credentials: {e}"));
            return;
        }
    };

    let mut sender_cfg = SenderConfig::new(width, height, fps, accept.selected_mode);
    sender_cfg.stream_id = payload.offer.stream_id;
    sender_cfg.initial_mtu = usize::from(accept.negotiated_mtu).clamp(512, SAFE_ETHERNET_MTU);
    sender_cfg.poll_mode = PollMode::Blocking {
        poll_timeout: Duration::from_millis(2),
    };
    configure_production_sender(&mut sender_cfg);
    if is_relayed_tx {
        configure_wan_relay_sender(&mut sender_cfg, 0, Some(payload.offer.initial_bitrate_kbps));
    }

    let bind_addr = bind_addr_for_peer_ip(params.viewer_ip);
    let viewer_udp_addr = SocketAddr::new(params.viewer_ip, params.viewer_udp_port);
    let need_relay_now = bind_policy == UdpBindPolicy::EncryptedRelayOnly
        || (accept.selected_transport == TransportMode::QuicDatagramFallback
            && quic_fallback.is_none()
            && params.wan_relay_server.is_some());
    let (effective_fallback, fallback_pacer): (
        Option<Arc<dyn MediaDatagramTransport>>,
        Option<Arc<MicrosecondPacer>>,
    ) = if let Some(prebound) = params.prebound_ubr3.take() {
        let ubr3_pacer = sender_cfg.enable_pacer.then(|| {
            let initial_pace = (sender_cfg.cc.initial_bitrate_bps * 125) / 100;
            Arc::new(MicrosecondPacer::new(initial_pace, WAN_RELAY_PACER_BURST_US))
        });
        let pacer_hook = ubr3_pacer
            .as_ref()
            .map(|p| Arc::clone(p) as Arc<dyn PacerHook>);
        if let Ok(ubr3) =
            attach_ubr3_relay_transport(prebound, &creds, SessionRole::Initiator, pacer_hook)
        {
            if let Some(unused_quic) = quic_fallback {
                shutdown_transport_in_background(unused_quic);
            }
            (Some(ubr3), ubr3_pacer)
        } else {
            if let Some(backup) = &quic_fallback
                && let Err(err) = announce_quic_fallback(session_id, &*send_control)
            {
                let _ = capture.stop();
                backup.shutdown();
                reject(format!("quic_fallback_announcement_failed: {err}"));
                return;
            }
            let quic_pacer = quic_fallback
                .as_ref()
                .and_then(|t| t.pacing_controller());
            if let Some(ref p) = quic_pacer {
                p.set_target_bps((sender_cfg.cc.initial_bitrate_bps * 125) / 100);
            }
            (quic_fallback, quic_pacer)
        }
    } else if need_relay_now {
        if let Some(unused_quic) = quic_fallback {
            shutdown_transport_in_background(unused_quic);
        }
        let Some(relay_addr) = params.wan_relay_server else {
            let _ = capture.stop();
            reject("wan_relay_unavailable: EncryptedRelayOnly requested without wan_relay_server".to_owned());
            return;
        };
        let relay_pacer = {
            let initial_pace = (sender_cfg.cc.initial_bitrate_bps * 125) / 100;
            Arc::new(MicrosecondPacer::new(
                initial_pace,
                WAN_RELAY_PACER_BURST_US,
            ))
        };
        let pacer_hook = Arc::clone(&relay_pacer) as Arc<dyn PacerHook>;
        match connect_usp_relay_transport(
            &creds,
            SessionRole::Initiator,
            relay_addr,
            Some(pacer_hook),
        ) {
            Ok(relay) => (Some(relay), Some(relay_pacer)),
            Err(reason) => {
                let _ = capture.stop();
                reject(reason);
                return;
            }
        }
    } else {
        let quic_pacer = quic_fallback
            .as_ref()
            .and_then(|t| t.pacing_controller());
        if let Some(ref p) = quic_pacer {
            p.set_target_bps((sender_cfg.cc.initial_bitrate_bps * 125) / 100);
        }
        (quic_fallback, quic_pacer)
    };
    let resolved_tx = match resolve_sender_transport(
        &accept,
        bind_policy,
        || {
            let cipher = creds
                .derive_cipher(SessionRole::Initiator)
                .map_err(|e| format!("failed to derive 0-RTT USP media cipher: {e}"))?;
            let (pacer_opt, pacer_hook): (Option<Arc<MicrosecondPacer>>, Arc<dyn PacerHook>) =
                if sender_cfg.enable_pacer {
                    let initial_pace = (sender_cfg.cc.initial_bitrate_bps * 135) / 100;
                    let p = Arc::new(MicrosecondPacer::new(
                        initial_pace,
                        PRODUCTION_LAN_PACER_BURST_US,
                    ));
                    let hook: Arc<dyn PacerHook> = Arc::clone(&p) as Arc<dyn PacerHook>;
                    (Some(p), hook)
                } else {
                    (None, Arc::new(NoopPacer))
                };
            let mut udp_cfg = UdpTransportConfig::new(bind_addr, viewer_udp_addr);
            udp_cfg.poll_mode = sender_cfg.poll_mode;
            udp_cfg.pool_capacity = sender_cfg.pool_capacity;
            udp_cfg.tx_queue_capacity = udp_cfg.tx_queue_capacity.max(sender_cfg.pool_capacity);
            udp_cfg.rx_queue_capacity = udp_cfg.rx_queue_capacity.max(sender_cfg.pool_capacity);
            udp_cfg.pool_buf_size = sender_cfg.initial_mtu.max(LAN_JUMBO_MTU_BYTES);
            udp_cfg.pacer = pacer_hook;
            udp_cfg.mtu = MtuConfig {
                initial_mtu: sender_cfg.initial_mtu,
                ..MtuConfig::default()
            };
            let udp = UdpMediaTransport::bind(udp_cfg, cipher)
                .map(Arc::new)
                .map_err(|e| format!("failed to bind USP UDP media socket: {e}"))?;
            Ok((udp, pacer_opt))
        },
        effective_fallback,
        fallback_pacer,
    ) {
        Ok(tx) => tx,
        Err(reason)
            if bind_policy == UdpBindPolicy::PreferRawUdp && params.wan_relay_server.is_some() =>
        {
            configure_wan_relay_sender(
                &mut sender_cfg,
                0,
                Some(payload.offer.initial_bitrate_kbps),
            );
            let relay_pacer = Arc::new(MicrosecondPacer::new(
                (sender_cfg.cc.initial_bitrate_bps * 125) / 100,
                WAN_RELAY_PACER_BURST_US,
            ));
            let pacer_hook = Arc::clone(&relay_pacer) as Arc<dyn PacerHook>;
            let relay_addr = params.wan_relay_server.expect("checked wan_relay_server");
            match connect_usp_relay_transport(
                &creds,
                SessionRole::Initiator,
                relay_addr,
                Some(pacer_hook),
            ) {
                Ok(relay) => {
                    let mtu = usize::from(accept.negotiated_mtu)
                        .min(relay.active_mtu())
                        .clamp(512, SAFE_ETHERNET_MTU);
                    ResolvedSenderTransport {
                        transport: relay,
                        pacer: Some(relay_pacer),
                        sender_udp_port: 0,
                        selected_transport: TransportMode::QuicDatagramFallback,
                        effective_mtu: mtu,
                    }
                }
                Err(relay_err) => {
                    let _ = capture.stop();
                    reject(format!("{reason}; {relay_err}"));
                    return;
                }
            }
        }
        Err(reason) => {
            let _ = capture.stop();
            reject(reason);
            return;
        }
    };

    accept.selected_transport = resolved_tx.selected_transport;
    accept.receiver_udp_port = resolved_tx.sender_udp_port;
    accept.negotiated_mtu = resolved_tx.effective_mtu as u16;
    let sender_udp_port = resolved_tx.sender_udp_port;
    sender_cfg.initial_mtu = resolved_tx.effective_mtu;

    let resolved_pacer = resolved_tx
        .pacer
        .or_else(|| resolved_tx.transport.pacing_controller());
    let effective_is_relayed = is_relayed_tx
        || resolved_tx.selected_transport == TransportMode::QuicDatagramFallback
        || resolved_tx.transport.kind() != TransportKind::RawUdp;
    let initial_target_bitrate_bps = apply_resolved_sender_transport_policy(
        &mut accept,
        &mut sender_cfg,
        effective_is_relayed,
        width,
        height,
        fps,
        payload.offer.initial_bitrate_kbps,
        resolved_pacer.as_deref(),
    );
    #[cfg(feature = "verify-stream")]
    let initial_target_bitrate_bps = if std::env::var_os("UNBEZEL_HOME").is_some()
        && std::env::var("UNBEZEL_TEST_NET").as_deref() == Ok("low")
    {
        sender_cfg.cc.min_bitrate_bps = 2_000_000;
        sender_cfg.cc.max_bitrate_bps = 2_000_000;
        sender_cfg.cc.initial_bitrate_bps = 2_000_000;
        if let Some(p) = resolved_pacer.as_deref() {
            p.set_target_bps(2_500_000);
        }
        2_000_000
    } else {
        initial_target_bitrate_bps
    };
    let initial_encoder_bitrate_bps =
        Some(u32::try_from(initial_target_bitrate_bps).unwrap_or(u32::MAX));

    // Create the hardware video encoder AFTER transport resolution so a late UDP->QUIC or
    // UDP->Relay fallback never locks in LAN HEVC 4:4:4 or LAN initial bitrate.
    let (video_encoder, hardware_accelerated) = if accept.selected_mode == StreamMode::SharpDesktop
    {
        accept.selected_video_codec = CodecMode::YCoCgRLossless;
        (None, false)
    } else if let Some((wire_codec, effective_chroma, effective_bit_depth, enc)) =
        try_create_hw_encoder(
            accept.selected_video_codec,
            &payload.offer.capabilities.supported_codecs,
            width,
            height,
            fps,
            accept.negotiated_slices_per_frame,
            accept.selected_chroma,
            accept.selected_bit_depth,
            accept.hdr_enabled,
            initial_encoder_bitrate_bps,
            accept.ltr_enabled,
        )
    {
        let hw = enc.is_hardware_accelerated();
        accept.selected_video_codec = wire_codec;
        accept.selected_chroma = effective_chroma;
        accept.selected_bit_depth = effective_bit_depth;
        if effective_bit_depth != BitDepth::Bit10 {
            accept.hdr_enabled = false;
        }
        (Some(enc), hw)
    } else {
        // Headless/VM fallback: stay on lossless 4:4:4 hybrid tiles so both sides match cleanly.
        if accept.selected_mode == StreamMode::UltraLowLatencyVideo {
            accept.selected_mode = StreamMode::HybridAdaptive;
            sender_cfg.mode = StreamMode::HybridAdaptive;
            if effective_is_relayed {
                configure_wan_relay_sender(
                    &mut sender_cfg,
                    0,
                    Some(payload.offer.initial_bitrate_kbps),
                );
            }
        }
        accept.selected_video_codec = CodecMode::YCoCgRLossless;
        (None, false)
    };
    if let Some(codec) = wire_to_video_codec(accept.selected_video_codec) {
        sender_cfg.video_codec = codec;
    }

    let sender_encoder_setup_ms =
        u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let selected_mode_label = stream_mode_label(accept.selected_mode).to_owned();
    let selected_codec_label = codec_mode_label(accept.selected_video_codec).to_owned();

    let tx_transport_kind = resolved_tx.transport.kind();
    let tx_for_err = Arc::clone(&resolved_tx.transport);
    let mut sender = match UspSender::with_transport(
        sender_cfg,
        stop.guard_transport(resolved_tx.transport),
        resolved_pacer,
        video_encoder,
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = capture.stop();
            tx_for_err.shutdown();
            reject(format!("sender_init_failed: {e}"));
            return;
        }
    };
    // `UspSender::with_transport` already detects whether the live hardware encoder supports
    // native LTR recovery; only disable it if negotiation turned LTR off.
    if !accept.ltr_enabled {
        sender.set_ltr_native_recovery(false);
    }

    let accept_bytes = match encode_frame(&WireStreamAcceptPayload {
        accept,
        logical_width,
        logical_height,
        hardware_accelerated,
    }) {
        Ok(b) => b,
        Err(e) => {
            let _ = capture.stop();
            sender.shutdown();
            reject(format!("encode_accept_failed: {e}"));
            return;
        }
    };

    if send_control(ControlMessage::StreamAccept {
        session_id,
        udp_port: sender_udp_port,
        accept_bytes,
    })
    .is_err()
    {
        let _ = capture.stop();
        sender.shutdown();
        return;
    }

    let sender_offer_to_accept_ms =
        u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let tx_transport_label = transport_kind_label(tx_transport_kind).to_owned();
    params.diag.register_stream(UspStreamDiagnostics {
        role: "sender".to_owned(),
        peer_id: params.viewer_peer.as_str().to_owned(),
        session_id,
        transport: tx_transport_label.clone(),
        mode: selected_mode_label.clone(),
        codec: selected_codec_label.clone(),
        width,
        height,
        relayed: params.peer_relayed || tx_transport_kind == TransportKind::EncryptedRelay,
        startup: UspStartupTiming {
            sender_encoder_setup_ms,
            sender_offer_to_accept_ms,
            ..UspStartupTiming::default()
        },
        ..UspStreamDiagnostics::default()
    });
    if let Some(ref store) = params.log_store {
        store.record(
            "info",
            "usp",
            format!(
                "tx accepted peer={} sid={} {}x{} {} {} setup={}ms offer_to_accept={}ms capture={actual_capture:?} hw={hardware_accelerated} mode={selected_mode_label}",
                params.viewer_peer.as_str(),
                session_id,
                width,
                height,
                selected_codec_label,
                tx_transport_label,
                sender_encoder_setup_ms,
                sender_offer_to_accept_ms
            ),
        );
    }

    let send_err = Arc::clone(&send_control);
    // Adaptive DisplayProfileRequest can switch a host display either smaller or larger than
    // the initial offer width; clamp dynamic resizes to the protocol's MAX_STREAM_WIDTH envelope.
    let stop_reason = run_sender_loop(
        width,
        height,
        MAX_STREAM_WIDTH,
        fps,
        capture,
        cursor_source,
        audio_capture,
        sender,
        &stop.flag,
        Some(&params.pending_resize),
        Some((
            &params.diag,
            session_id,
            params.viewer_peer.as_str(),
            params.log_store.as_deref(),
        )),
        Some(&move |err_reason: String| {
            let _ = send_err(ControlMessage::StreamStop {
                session_id,
                reason: Some(err_reason),
            });
        }),
    );
    params
        .diag
        .mark_stream_stopped("sender", session_id, stop_reason);
}

struct SenderWorkerArgs {
    session_id: u64,
    target_width: u32,
    target_height: u32,
    fps: u32,
    capture: Box<dyn VideoCaptureSource>,
    cursor_source: Option<Box<dyn CursorCaptureSource>>,
    audio_capture: Option<Box<dyn AudioCaptureSource>>,
    sender: UspSender,
    stop: Arc<WorkerStop>,
    active_workers: Arc<AtomicUsize>,
    on_fatal_error: Option<Box<dyn Fn(String) + Send>>,
}

fn spawn_sender_worker(args: SenderWorkerArgs) -> Result<JoinHandle<()>, String> {
    args.active_workers.fetch_add(1, Ordering::AcqRel);
    let active_workers = Arc::clone(&args.active_workers);
    std::thread::Builder::new()
        .name(format!("unbezel-usp-tx-{}", args.session_id))
        .spawn(move || {
            let _guard = WorkerCountGuard(active_workers);
            let _ = run_sender_loop(
                args.target_width,
                args.target_height,
                args.target_width,
                args.fps,
                args.capture,
                args.cursor_source,
                args.audio_capture,
                args.sender,
                &args.stop.flag,
                None,
                None,
                args.on_fatal_error.as_deref(),
            );
        })
        .map_err(|e| {
            args.active_workers.fetch_sub(1, Ordering::AcqRel);
            format!("failed to spawn USP sender thread: {e}")
        })
}

fn poll_and_send_cursor(
    cursor_source: &mut Option<Box<dyn CursorCaptureSource>>,
    sender: &mut UspSender,
    last_cursor: &mut Option<(i32, i32, bool, u64)>,
    last_source_shape_id: &mut u64,
    last_wire_shape_id: &mut u64,
) {
    let Some(src) = cursor_source.as_mut() else {
        return;
    };
    let Some(snap) = src.capture(*last_source_shape_id) else {
        return;
    };
    let ts_us = monotonic_now_us() as u32;
    let effective_shape_id = if let Some(pixels) = snap.bgra_pixels
        && snap.width > 0
        && snap.height > 0
        && let Ok(shape) = CursorShape::new(
            snap.width,
            snap.height,
            snap.hotspot_x,
            snap.hotspot_y,
            pixels,
        ) {
        let _ = sender.send_cursor_shape(&shape, ts_us);
        *last_source_shape_id = snap.shape_id;
        *last_wire_shape_id = shape.shape_id;
        shape.shape_id
    } else if snap.shape_id == 0 {
        0
    } else if snap.shape_id == *last_source_shape_id && *last_wire_shape_id != 0 {
        *last_wire_shape_id
    } else {
        snap.shape_id
    };
    let state = (snap.x, snap.y, snap.visible, effective_shape_id);
    if *last_cursor != Some(state) {
        *last_cursor = Some(state);
        let cx = snap.x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let cy = snap.y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let _ = sender.send_cursor_move(cx, cy, snap.visible, effective_shape_id, ts_us);
    }
}

fn drain_and_send_audio(
    capture: &mut dyn VideoCaptureSource,
    audio_capture: &mut Option<Box<dyn AudioCaptureSource>>,
    audio_pending: &mut Vec<i16>,
    sender: &mut UspSender,
) {
    const FRAME_SAMPLES_STEREO: usize = 240 * 2; // 5 ms @ 48 kHz stereo
    const MAX_PENDING_SAMPLES: usize = 4_800; // 50 ms cap

    let _ = capture.drain_audio_pcm(audio_pending);
    if let Some(src) = audio_capture.as_mut() {
        let _ = src.drain_pcm(audio_pending);
    }
    if audio_pending.len() > MAX_PENDING_SAMPLES {
        let drop = (audio_pending.len() - MAX_PENDING_SAMPLES) & !1;
        audio_pending.drain(..drop);
    }
    let mut offset = 0usize;
    while offset + FRAME_SAMPLES_STEREO <= audio_pending.len() {
        let ts_us = monotonic_now_us() as u32;
        let chunk = &audio_pending[offset..offset + FRAME_SAMPLES_STEREO];
        if sender.send_audio_frame(chunk, 2, 48_000, ts_us).is_err() {
            break;
        }
        offset += FRAME_SAMPLES_STEREO;
    }
    if offset > 0 {
        audio_pending.drain(..offset);
    }
}

fn configure_production_sender(cfg: &mut SenderConfig) {
    cfg.pool_capacity = PRODUCTION_UDP_POOL_CAPACITY;
    cfg.enable_audio_red = true;
    cfg.preferred_slices_per_frame = 1;
    if cfg.mode == StreamMode::HybridAdaptive {
        cfg.hybrid.classifier.settle_delay_frames = PRODUCTION_SETTLE_DELAY_FRAMES;
        cfg.hybrid.classifier.max_settle_tiles_per_frame = PRODUCTION_MAX_SETTLE_TILES_PER_FRAME;
        cfg.hybrid.classifier.max_settle_bytes_per_frame = PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME;
        cfg.hybrid.classifier.defer_settle_during_motion = true;
        cfg.hybrid.classifier.max_concurrent_settle_dirty_tiles =
            PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES;
    }
}

/// Finalizes sender chroma, CC profile, pacer rate, and initial bitrate from the resolved
/// transport so late UDP->QUIC or UDP->Relay fallback never retains LAN HEVC 4:4:4 or LAN CC.
#[allow(clippy::too_many_arguments)]
fn apply_resolved_sender_transport_policy(
    accept: &mut StreamAccept,
    sender_cfg: &mut SenderConfig,
    effective_is_relayed: bool,
    width: u32,
    height: u32,
    fps: u32,
    offered_initial_kbps: u32,
    pacer: Option<&MicrosecondPacer>,
) -> u64 {
    if effective_is_relayed {
        accept.selected_chroma = ChromaFormat::Yuv420;
        configure_wan_relay_sender(sender_cfg, 0, Some(offered_initial_kbps));
        if let Some(p) = pacer {
            p.set_target_bps((sender_cfg.cc.initial_bitrate_bps * 125) / 100);
        }
        sender_cfg.cc.initial_bitrate_bps
    } else {
        if accept.selected_video_codec != CodecMode::Hevc {
            accept.selected_chroma = ChromaFormat::Yuv420;
        }
        let lan_bps =
            recommended_lan_initial_bitrate_bps(width, height, fps, accept.selected_chroma);
        sender_cfg.cc.initial_bitrate_bps = lan_bps;
        lan_bps
    }
}

/// Tunes congestion control, FEC overhead ceiling, and trickle `SettleRefine` for high-RTT WAN
/// relay circuits so normal WAN/proxy jitter never collapses bitrate and static text stays sharp.
fn configure_wan_relay_sender(
    cfg: &mut SenderConfig,
    initial_rtt_us: u64,
    offered_initial_kbps: Option<u32>,
) {
    cfg.enable_pacer = true;
    cfg.cc.profile = LinkProfile::WanRelay;
    cfg.cc.min_bitrate_bps = WAN_RELAY_MIN_BITRATE_BPS;
    cfg.cc.max_bitrate_bps = WAN_RELAY_MAX_BITRATE_BPS;
    let default_initial_bps =
        if initial_rtt_us > 0 && initial_rtt_us < WAN_RELAY_LOW_RTT_THRESHOLD_US {
            WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS
        } else {
            WAN_RELAY_INITIAL_BITRATE_BPS
        };
    let initial_bps =
        offered_initial_kbps
            .filter(|&kbps| kbps > 0)
            .map_or(default_initial_bps, |kbps| {
                u64::from(kbps)
                    .saturating_mul(1_000)
                    .clamp(WAN_RELAY_MIN_BITRATE_BPS, WAN_RELAY_MAX_BITRATE_BPS)
            });
    cfg.cc.initial_bitrate_bps = initial_bps;
    cfg.cc.control_interval_us = if initial_rtt_us > 0 {
        (initial_rtt_us / 2).clamp(150_000, 400_000)
    } else {
        250_000
    };
    cfg.cc.overuse_beta = 0.88;
    cfg.cc.probe_gain_per_sec = 0.35;
    cfg.cc.loss_tracker.reorder_window = WAN_RELAY_REORDER_WINDOW;
    cfg.cc.loss_tracker.max_overhead_ratio = WAN_RELAY_FEC_MAX_OVERHEAD_RATIO;
    cfg.cc.loss_tracker.max_parity_m = WAN_RELAY_FEC_MAX_PARITY_M;
    cfg.max_fec_parity_m = usize::from(WAN_RELAY_FEC_MAX_PARITY_M);
    if cfg.mode == StreamMode::HybridAdaptive {
        cfg.hybrid.classifier.settle_delay_frames = WAN_RELAY_SETTLE_DELAY_FRAMES;
        cfg.hybrid.classifier.max_settle_tiles_per_frame = WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME;
        cfg.hybrid.classifier.max_settle_bytes_per_frame = WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME;
    }
}

/// Tunes receiver congestion detector and reordering tolerance for relayed/WAN circuits so
/// normal 10–40 ms public-internet jitter and multi-frame proxy reordering do not trigger
/// false `CONGESTION_WARNING` feedback or inflated loss rates.
fn configure_wan_relay_receiver(cfg: &mut ReceiverConfig) {
    cfg.cc.profile = LinkProfile::WanRelay;
    cfg.cc.initial_bitrate_bps = WAN_RELAY_INITIAL_BITRATE_BPS;
    cfg.cc.min_bitrate_bps = WAN_RELAY_MIN_BITRATE_BPS;
    cfg.cc.max_bitrate_bps = WAN_RELAY_MAX_BITRATE_BPS;
    cfg.cc.control_interval_us = 100_000;
    cfg.cc.loss_tracker.reorder_window = WAN_RELAY_REORDER_WINDOW;
    cfg.cc.loss_tracker.max_overhead_ratio = WAN_RELAY_FEC_MAX_OVERHEAD_RATIO;
    cfg.cc.loss_tracker.max_parity_m = WAN_RELAY_FEC_MAX_PARITY_M;
}

fn is_fatal_stream_error(err: &StreamError) -> bool {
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

fn compute_resized_stream_dims(raw_w: u32, raw_h: u32, max_width: u32) -> (u32, u32) {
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

/// Merges an earlier skipped/coalesced capture's damage rects (and DXGI move destinations) into
/// a fresher capture so rate-capping a high-refresh display (e.g. 120 Hz -> 60 fps) never drops
/// dirty regions, moved pixel destinations, or turns a real frame update into an idle frame.
fn merge_coalesced_frame(prev: CapturedFrame, mut newer: CapturedFrame) -> CapturedFrame {
    let merged_idle = prev.is_idle && newer.is_idle;
    if prev.width != newer.width || prev.height != newer.height {
        // Dimensions changed -> treat newer frame as non-idle full-frame damage.
        newer.dirty_rects.clear();
        newer.move_rects.clear();
        newer.is_idle = false;
        return newer;
    }
    // A non-idle capture with neither dirty_rects nor move_rects denotes full-frame damage;
    // preserve that conservative full-frame scan whenever either coalesced frame requests it.
    let prev_full_damage =
        !prev.is_idle && prev.dirty_rects.is_empty() && prev.move_rects.is_empty();
    let newer_full_damage =
        !newer.is_idle && newer.dirty_rects.is_empty() && newer.move_rects.is_empty();
    if prev_full_damage || newer_full_damage {
        newer.dirty_rects.clear();
        newer.move_rects.clear();
        newer.is_idle = false;
        return newer;
    }
    let mut push_rect = |rect: unbezel_stream_hw::DirtyRect| {
        if let Some(clamped) = rect.clamp_to(newer.width, newer.height)
            && !newer.dirty_rects.contains(&clamped)
        {
            newer.dirty_rects.push(clamped);
        }
    };
    // Move rects are relative to the immediate predecessor frame only; fold every moved
    // destination rect into `dirty_rects` before clearing `move_rects` so partial readback &
    // partial tile hashing never skip moved pixels outside the explicit dirty list.
    for mv in std::mem::take(&mut newer.move_rects) {
        if !mv.is_empty() {
            push_rect(unbezel_stream_hw::DirtyRect::new(
                mv.dst_x, mv.dst_y, mv.width, mv.height,
            ));
        }
    }
    for mv in prev.move_rects {
        if !mv.is_empty() {
            push_rect(unbezel_stream_hw::DirtyRect::new(
                mv.dst_x, mv.dst_y, mv.width, mv.height,
            ));
        }
    }
    for rect in prev.dirty_rects {
        push_rect(rect);
    }
    newer.is_idle = merged_idle;
    newer
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_sender_loop(
    mut target_width: u32,
    mut target_height: u32,
    max_width: u32,
    fps: u32,
    mut capture: Box<dyn VideoCaptureSource>,
    mut cursor_source: Option<Box<dyn CursorCaptureSource>>,
    mut audio_capture: Option<Box<dyn AudioCaptureSource>>,
    mut sender: UspSender,
    stop: &AtomicBool,
    pending_resize: Option<&PendingSenderResize>,
    tx_diag: Option<(&UspDiagnosticsRegistry, u64, &str, Option<&UnbezelLogStore>)>,
    on_fatal_error: Option<&(dyn Fn(String) + Send)>,
) -> Option<String> {
    let mut fatal_reason: Option<String> = None;
    let nominal_interval_us = 1_000_000.0 / f64::from(fps.max(1));
    let capture_timeout = Duration::from_millis(4);
    let mut consecutive_errors = 0u32;
    let mut consecutive_send_errors = 0u32;
    let mut last_captured_frame: Option<(CapturedFrame, Instant)> = None;
    let mut pending_coalesced: Option<CapturedFrame> = None;
    let mut next_submit_deadline: Option<Instant> = None;
    // Synthetic rendering and a surface copy can take several milliseconds.
    // Polling such a source again while waiting skips parts of its workload.
    let demand_driven = capture.is_demand_driven();
    let mut pace_capture = demand_driven;
    let mut last_settle_tick_at = Instant::now();
    let mut last_idle_retry: Option<Instant> = None;
    let mut last_cursor: Option<(i32, i32, bool, u64)> = None;
    let mut last_cursor_source_shape_id = 0u64;
    let mut last_cursor_wire_shape_id = 0u64;
    let mut audio_pending: Vec<i16> = Vec::with_capacity(4_800);
    let mut unacked_since: Option<Instant> = None;
    let mut frames_since_feedback = 0u32;
    let mut diag_window_start = Instant::now();
    let mut diag_prev_wire_bytes = 0u64;
    let mut diag_prev_frames = 0u64;
    let mut diag_prev_acks = 0u64;
    let mut diag_prev_video_keys = 0u64;
    let mut diag_peak_cc_bps = 0u64;
    let mut diag_seconds = 0u64;
    let mut diag_rtt_samples_us: VecDeque<u64> = VecDeque::with_capacity(64);
    let mut last_tx_frame_at: Option<Instant> = None;

    while !stop.load(Ordering::Acquire) {
        let pll_us = sender.vsync_capture_interval_us();
        let target_interval_us = if pll_us.is_finite() && pll_us > 0.0 {
            pll_us.clamp(nominal_interval_us * 0.85, nominal_interval_us * 1.15)
        } else {
            nominal_interval_us
        };
        let frame_interval = Duration::from_micros(target_interval_us.round().max(1_000.0) as u64);
        if let Some((req_w, req_h, req_scale)) = pending_resize
            .and_then(|slot| slot.lock().ok().and_then(|mut guard| guard.take()))
        {
            let (new_w, new_h) = compute_resized_stream_dims(req_w, req_h, max_width);
            if sender
                .reconfigure_resolution(new_w, new_h, req_scale)
                .is_ok()
            {
                target_width = new_w;
                target_height = new_h;
                last_captured_frame = None;
                pending_coalesced = None;
            }
        }
        if let Ok(fb) = sender.poll_feedback()
            && fb > 0
        {
            unacked_since = None;
            frames_since_feedback = 0;
        }
        if frames_since_feedback >= SENDER_FEEDBACK_SILENCE_MIN_FRAMES
            && unacked_since.is_some_and(|since| since.elapsed() >= SENDER_FEEDBACK_SILENCE_TIMEOUT)
        {
            let reason = "receiver_feedback_timeout: viewer stopped responding".to_owned();
            fatal_reason = Some(reason.clone());
            if let Some(cb) = on_fatal_error {
                cb(reason);
            }
            break;
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        poll_and_send_cursor(
            &mut cursor_source,
            &mut sender,
            &mut last_cursor,
            &mut last_cursor_source_shape_id,
            &mut last_cursor_wire_shape_id,
        );
        drain_and_send_audio(
            capture.as_mut(),
            &mut audio_capture,
            &mut audio_pending,
            &mut sender,
        );

        if stop.load(Ordering::Acquire) {
            break;
        }
        // For demand-driven or immediate capture sources, wait to the absolute
        // next-submission deadline before requesting the next frame, recomputing remaining time
        // after servicing cursor/audio/feedback so auxiliary work never stretches frame cadence.
        if pace_capture
            && pending_coalesced.is_none()
            && let Some(deadline) = next_submit_deadline
        {
            while !stop.load(Ordering::Acquire) {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                std::thread::sleep(remaining.min(Duration::from_millis(2)));
                if !stop.load(Ordering::Acquire) {
                    if let Ok(fb) = sender.poll_feedback()
                        && fb > 0
                    {
                        unacked_since = None;
                        frames_since_feedback = 0;
                    }
                    poll_and_send_cursor(
                        &mut cursor_source,
                        &mut sender,
                        &mut last_cursor,
                        &mut last_cursor_source_shape_id,
                        &mut last_cursor_wire_shape_id,
                    );
                    drain_and_send_audio(
                        capture.as_mut(),
                        &mut audio_capture,
                        &mut audio_pending,
                        &mut sender,
                    );
                }
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
        }

        // If an earlier high-Hz capture was coalesced and its submission deadline has arrived,
        // submit it immediately without waiting for another capture timeout.
        let mut frame_to_submit: Option<CapturedFrame> = None;
        if pending_coalesced.is_some() && next_submit_deadline.is_none_or(|d| Instant::now() >= d) {
            frame_to_submit = pending_coalesced.take();
        } else {
            let poll_wait = if pending_coalesced.is_some()
                && let Some(deadline) = next_submit_deadline
            {
                deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or(Duration::ZERO)
                    .min(capture_timeout)
            } else {
                capture_timeout
            };
            let cap_start = Instant::now();
            match capture.next_frame(poll_wait) {
                Ok(raw_frame) => {
                    let cap_wait = cap_start.elapsed();
                    let captured_at = Instant::now();
                    pace_capture = demand_driven || cap_wait < Duration::from_millis(1);
                    consecutive_errors = 0;
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    // Allow minor compositor VSync jitter (`<= 12%` of interval, min 1.5 ms) on
                    // blocking hardware captures so a native 60 Hz display never adds wait latency,
                    // while genuinely faster displays (e.g. 120 Hz capped to 60 fps) coalesce early
                    // captures with damage preservation until the absolute submission deadline.
                    let early_tolerance = frame_interval
                        .mul_f64(0.12)
                        .max(Duration::from_micros(1_500));
                    let is_early_for_deadline = next_submit_deadline.is_some_and(|deadline| {
                        deadline
                            .checked_duration_since(captured_at)
                            .is_some_and(|early_by| {
                                pending_coalesced.is_some()
                                    || pace_capture
                                    || early_by > early_tolerance
                            })
                    });
                    if is_early_for_deadline {
                        pending_coalesced = Some(match pending_coalesced.take() {
                            Some(prev) => merge_coalesced_frame(prev, raw_frame),
                            None => raw_frame,
                        });
                        if next_submit_deadline.is_none_or(|d| Instant::now() >= d) {
                            frame_to_submit = pending_coalesced.take();
                        }
                    } else {
                        frame_to_submit = Some(match pending_coalesced.take() {
                            Some(prev) => merge_coalesced_frame(prev, raw_frame),
                            None => raw_frame,
                        });
                    }
                }
                Err(HwError::Timeout(_)) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if pending_coalesced.is_some() {
                        if next_submit_deadline.is_none_or(|d| Instant::now() >= d) {
                            frame_to_submit = pending_coalesced.take();
                        }
                    } else {
                        // Static screen / no new OS compositor frame:
                        // 1. Retry the latest deferred capture or service a pending keyframe.
                        //    Keep that capture through cooldown, ahead of any refinement.
                        // 2. Otherwise drive progressive budgeted `SettleRefine` chunks at the
                        //    negotiated frame-interval cadence (decoupled from 4 ms poll wakeups).
                        // 3. After `STATIC_IDLE_KEYFRAME_HOLD` of pure idle, drop the cached frame
                        //    so zero GPU textures stay pinned long-term.
                        consecutive_errors = 0;
                        let retry = sender.has_pending_keyframe() || sender.has_deferred_capture();
                        if retry
                            && last_idle_retry
                                .is_none_or(|t| t.elapsed() >= STATIC_IDLE_KEYFRAME_RESEND_COOLDOWN)
                            && let Some((ref cached_frame, _)) = last_captured_frame
                        {
                            let send_start = Instant::now();
                            match sender.send_captured_frame(cached_frame) {
                                Ok(report) => {
                                    let send_us = u64::try_from(send_start.elapsed().as_micros())
                                        .unwrap_or(u64::MAX);
                                    consecutive_send_errors = 0;
                                    last_idle_retry = Some(Instant::now());
                                    if report.packets_sent > 0 {
                                        let tx_now = Instant::now();
                                        let tx_interval_us = last_tx_frame_at.map_or(0, |prev| {
                                            u64::try_from(
                                                tx_now.saturating_duration_since(prev).as_micros(),
                                            )
                                            .unwrap_or(u64::MAX)
                                        });
                                        last_tx_frame_at = Some(tx_now);
                                        if let Some((diag, sid, peer_id, _)) = tx_diag {
                                            diag.trace().record_fast(
                                                TraceEventKind::VideoTx,
                                                sid,
                                                Some(peer_id),
                                                report.frame_id.unwrap_or(0),
                                                u32::try_from(report.wire_bytes)
                                                    .unwrap_or(u32::MAX),
                                                report.is_keyframe,
                                                report.encode_us,
                                                send_us.saturating_sub(report.encode_us),
                                                tx_interval_us,
                                                sender.last_twcc_rtt_us().unwrap_or(0),
                                                None,
                                            );
                                        }
                                        frames_since_feedback =
                                            frames_since_feedback.saturating_add(1);
                                        unacked_since.get_or_insert_with(Instant::now);
                                    }
                                }
                                Err(e) => {
                                    if stop.load(Ordering::Acquire) {
                                        break;
                                    }
                                    if is_fatal_stream_error(&e) {
                                        let reason = format!("stream_send_error: {e}");
                                        fatal_reason = Some(reason.clone());
                                        if let Some(cb) = on_fatal_error {
                                            cb(reason);
                                        }
                                        break;
                                    }
                                    consecutive_send_errors =
                                        consecutive_send_errors.saturating_add(1);
                                    if consecutive_send_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                                        let reason = format!("stream_send_error: {e}");
                                        fatal_reason = Some(reason.clone());
                                        if let Some(cb) = on_fatal_error {
                                            cb(reason);
                                        }
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                            }
                        } else if !retry
                            && sender.has_pending_settle()
                            && last_settle_tick_at.elapsed() >= frame_interval
                            && let Some((ref settled_frame, _)) = last_captured_frame
                        {
                            last_settle_tick_at = Instant::now();
                            match sender.tick_pending_settle(settled_frame) {
                                Ok(_) => {
                                    consecutive_send_errors = 0;
                                }
                                Err(e) => {
                                    if stop.load(Ordering::Acquire) {
                                        break;
                                    }
                                    if is_fatal_stream_error(&e) {
                                        let reason = format!("stream_send_error: {e}");
                                        fatal_reason = Some(reason.clone());
                                        if let Some(cb) = on_fatal_error {
                                            cb(reason);
                                        }
                                        break;
                                    }
                                    consecutive_send_errors =
                                        consecutive_send_errors.saturating_add(1);
                                    if consecutive_send_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                                        let reason = format!("stream_send_error: {e}");
                                        fatal_reason = Some(reason.clone());
                                        if let Some(cb) = on_fatal_error {
                                            cb(reason);
                                        }
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                            }
                        } else if !retry
                            && !sender.has_pending_settle()
                            && last_captured_frame
                                .as_ref()
                                .is_some_and(|(_, ts)| ts.elapsed() >= STATIC_IDLE_KEYFRAME_HOLD)
                        {
                            last_captured_frame = None;
                        }
                    }
                }
                Err(HwError::PermissionDenied(msg)) => {
                    let reason = format!("missing_os_permission: 屏幕录制权限已失效（{msg}）");
                    fatal_reason = Some(reason.clone());
                    if let Some(cb) = on_fatal_error {
                        cb(reason);
                    }
                    break;
                }
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                        let reason = format!("stream_capture_error: {e}");
                        fatal_reason = Some(reason.clone());
                        if let Some(cb) = on_fatal_error {
                            cb(reason);
                        }
                        break;
                    }
                }
            }
        }

        if let Some(raw_frame) = frame_to_submit {
            let submit_start = Instant::now();
            last_settle_tick_at = submit_start;
            // Advance absolute submission deadline from the scheduled slot (or `submit_start` if
            // waking from idle) so encode/audio/cursor overhead never slows cadence below target FPS.
            next_submit_deadline = Some(match next_submit_deadline {
                Some(prev) if prev + frame_interval > submit_start => prev + frame_interval,
                _ => submit_start + frame_interval,
            });
            match normalize_captured_frame(raw_frame, target_width, target_height) {
                Ok(frame) => {
                    if sender.should_skip_frame_for_decode_backpressure() {
                        if !frame.is_idle {
                            sender.on_capture_skipped();
                        }
                        last_captured_frame = Some((frame, Instant::now()));
                    } else {
                        let send_start = Instant::now();
                        match sender.send_captured_frame(&frame) {
                            Ok(report) => {
                                let send_us = u64::try_from(send_start.elapsed().as_micros())
                                    .unwrap_or(u64::MAX);
                                consecutive_send_errors = 0;
                                if report.packets_sent > 0 && !report.is_idle {
                                    let tx_now = Instant::now();
                                    let tx_interval_us = last_tx_frame_at.map_or(0, |prev| {
                                        u64::try_from(
                                            tx_now.saturating_duration_since(prev).as_micros(),
                                        )
                                        .unwrap_or(u64::MAX)
                                    });
                                    last_tx_frame_at = Some(tx_now);
                                    if let Some((diag, sid, peer_id, _)) = tx_diag {
                                        diag.trace().record_fast(
                                            TraceEventKind::VideoTx,
                                            sid,
                                            Some(peer_id),
                                            report.frame_id.unwrap_or(0),
                                            u32::try_from(report.wire_bytes).unwrap_or(u32::MAX),
                                            report.is_keyframe,
                                            report.encode_us,
                                            send_us.saturating_sub(report.encode_us),
                                            tx_interval_us,
                                            sender.last_twcc_rtt_us().unwrap_or(0),
                                            None,
                                        );
                                    }
                                }
                                if !report.is_idle {
                                    frames_since_feedback = frames_since_feedback.saturating_add(1);
                                    if unacked_since.is_none() {
                                        unacked_since = Some(Instant::now());
                                    }
                                }
                                last_captured_frame = Some((frame, Instant::now()));
                            }
                            Err(e) => {
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                if is_fatal_stream_error(&e) {
                                    let reason = format!("stream_send_error: {e}");
                                    fatal_reason = Some(reason.clone());
                                    if let Some(cb) = on_fatal_error {
                                        cb(reason);
                                    }
                                    break;
                                }
                                consecutive_send_errors = consecutive_send_errors.saturating_add(1);
                                if consecutive_send_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                                    let reason = format!("stream_send_error: {e}");
                                    fatal_reason = Some(reason.clone());
                                    if let Some(cb) = on_fatal_error {
                                        cb(reason);
                                    }
                                    break;
                                }
                                // A static compositor may never produce another frame.
                                // Keep the failed capture so a timeout can retry it in full.
                                sender.request_keyframe();
                                last_captured_frame = Some((frame, Instant::now()));
                                std::thread::sleep(Duration::from_millis(5));
                            }
                        }
                    }
                }
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                        let reason = format!("stream_capture_error: {e}");
                        fatal_reason = Some(reason.clone());
                        if let Some(cb) = on_fatal_error {
                            cb(reason);
                        }
                        break;
                    }
                }
            }
        }

        // Flush fresh audio & cursor updates again at loop tail so audio stays <= 5 ms.
        if stop.load(Ordering::Acquire) {
            break;
        }
        poll_and_send_cursor(
            &mut cursor_source,
            &mut sender,
            &mut last_cursor,
            &mut last_cursor_source_shape_id,
            &mut last_cursor_wire_shape_id,
        );
        drain_and_send_audio(
            capture.as_mut(),
            &mut audio_capture,
            &mut audio_pending,
            &mut sender,
        );
        if let Some((diag, sid, peer_id, log_store)) = tx_diag
            && diag_window_start.elapsed() >= Duration::from_secs(1)
        {
            let secs = diag_window_start.elapsed().as_secs_f32().max(0.001);
            let s_stats = sender.stats();
            let total_frames = s_stats
                .video_frames_sent
                .saturating_add(s_stats.hybrid_frames_sent);
            let delta_frames = total_frames.saturating_sub(diag_prev_frames);
            let delta_bytes = s_stats.wire_bytes_sent.saturating_sub(diag_prev_wire_bytes);
            let delta_acks = s_stats
                .feedback_acks_received
                .saturating_sub(diag_prev_acks);
            let delta_idr = s_stats
                .video_keyframes_sent
                .saturating_sub(diag_prev_video_keys);
            let fps_1s = (delta_frames as f32) / secs;
            let kbps_1s =
                (((delta_bytes as f64) * 8.0) / (f64::from(secs) * 1000.0)).round() as u32;
            let rtt_us = sender
                .last_twcc_rtt_us()
                .unwrap_or(u64::from(s_stats.transport.rtt.p50_us));
            let loss_pct = ((s_stats.cc.loss_rate * 100.0) as f32).clamp(0.0, 100.0);
            let cur_cc_bps = s_stats.target_bitrate_bps;
            diag_peak_cc_bps = diag_peak_cc_bps.max(cur_cc_bps);
            let (raw_owd_us, cal_owd_us, jit_us, rx_rate_kbps, warn) = sender.last_feedback_diag();
            if delta_frames > 0 {
                if delta_idr >= 3 {
                    let _ = diag.trace().trigger_anomaly(
                        "tx_idr_storm",
                        format!(
                            "peer={peer_id} sid={sid} video_keyframes=+{delta_idr}/s loss={loss_pct:.1}% rtt={}ms",
                            rtt_us / 1_000,
                        ),
                        false,
                    );
                } else if loss_pct >= 2.0 {
                    let _ = diag.trace().trigger_anomaly(
                        "tx_packet_loss",
                        format!(
                            "peer={peer_id} sid={sid} loss={loss_pct:.1}% rtt={}ms tx_q={} cc={}kbps",
                            rtt_us / 1_000,
                            sender.transport().tx_queue_len(),
                            cur_cc_bps / 1_000,
                        ),
                        false,
                    );
                } else if warn
                    && diag_peak_cc_bps >= 6_000_000
                    && cur_cc_bps.saturating_mul(10) <= diag_peak_cc_bps.saturating_mul(5)
                    && diag.trace().trigger_anomaly(
                        "tx_congestion_drop",
                        format!(
                            "peer={peer_id} sid={sid} cc={}kbps (peak={}kbps) cal_owd={}ms jit={}ms rx_rate={rx_rate_kbps}kbps",
                            cur_cc_bps / 1_000,
                            diag_peak_cc_bps / 1_000,
                            cal_owd_us / 1_000,
                            jit_us / 1_000,
                        ),
                        false,
                    )
                {
                    diag_peak_cc_bps = cur_cc_bps;
                }
            }
            let rtt_p99_us = resolve_sender_rtt_p99_us(
                u64::from(s_stats.transport.rtt.p99_us),
                rtt_us,
                &mut diag_rtt_samples_us,
            );
            diag.update_stream_sample(
                "sender",
                sid,
                UspSecondSample {
                    ts_ms: 0,
                    fps: fps_1s,
                    bitrate_kbps: kbps_1s,
                    rtt_us,
                    rtt_p99_us,
                    loss_pct,
                    fec_recovered: 0,
                    frames_dropped: s_stats.transport.tx_queue_drops,
                    decode_us: 0,
                    frame_prep_us: 0,
                    frame_interval_us: 0,
                    encode_wait_us: 0,
                    send_us: 0,
                    keyframes: s_stats.video_keyframes_sent + s_stats.desktop_keyframes_sent,
                },
                total_frames,
                s_stats.transport.tx_queue_drops,
                s_stats.video_keyframes_sent + s_stats.desktop_keyframes_sent,
                s_stats.transport.rx_bytes,
                s_stats.transport.tx_bytes,
                true,
            );
            diag_seconds = diag_seconds.saturating_add(1);
            if let Some(store) = log_store
                && diag_seconds.is_multiple_of(2)
                && (delta_bytes > 0 || delta_acks > 0)
            {
                let pacer_kbps = sender.pacer_target_bps().unwrap_or(0) / 1_000;
                store.record(
                    "info",
                    "usp",
                    format!(
                        "tx_diag sid={sid} fps={fps_1s:.1} wire={kbps_1s}kbps cc={}kbps pacer={pacer_kbps}kbps tx_q={} raw_owd={}ms cal_owd={}ms jit={}ms rx_rate={rx_rate_kbps}kbps warn={warn} vid={} hyb={} idle={} submitted={} video_keys={} desktop_keys={} encode_kbps={} wan_defer={} vbv_skip={} decode_skip={}",
                        cur_cc_bps / 1_000,
                        sender.transport().tx_queue_len(),
                        raw_owd_us / 1_000,
                        cal_owd_us / 1_000,
                        jit_us / 1_000,
                        s_stats.video_frames_sent,
                        s_stats.hybrid_frames_sent,
                        s_stats.idle_frames,
                        s_stats.frames_submitted,
                        s_stats.video_keyframes_sent,
                        s_stats.desktop_keyframes_sent,
                        s_stats.encoder_bitrate_bps / 1_000,
                        s_stats.wan_queue_skips,
                        s_stats.clean_encoder_skips,
                        s_stats.decode_backpressure_skips,
                    ),
                );
            }
            diag_prev_wire_bytes = s_stats.wire_bytes_sent;
            diag_prev_frames = total_frames;
            diag_prev_acks = s_stats.feedback_acks_received;
            diag_prev_video_keys = s_stats.video_keyframes_sent;
            diag_window_start = Instant::now();
        }
    }

    if let Some(mut src) = audio_capture {
        let _ = src.stop();
    }
    let _ = capture.stop();
    sender.shutdown();
    if let Some((diag, sid, _, _)) = tx_diag {
        let final_stats = sender.stats();
        diag.update_stream_bytes(
            "sender",
            sid,
            final_stats.transport.rx_bytes,
            final_stats.transport.tx_bytes,
        );
    }
    fatal_reason
}

/// Lifecycle for external hardware-encoded Annex-B video streams (such as Android Enhanced Mode
/// `MediaCodec` daemon), bypassing CPU pixel readbacks and in-process software/hybrid tiling.
#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments)]
fn run_external_encoded_sender_lifecycle(
    params: &SenderLifecycleParams,
    selected_display: DisplaySpec,
    payload: &WireStreamOfferPayload,
    stop: &Arc<WorkerStop>,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    prebound_ubr3: Option<PreboundUbr3Relay>,
    send_control: Arc<dyn Fn(ControlMessage) -> Result<(), String> + Send + Sync>,
) {
    let offer_rx_at = Instant::now();
    let session_id = params.session_id;
    let reject = |reason: String| {
        let _ = send_control(ControlMessage::StreamRejected { session_id, reason });
    };

    let offer_max_dim = u32::from(payload.offer.width).max(u32::from(payload.offer.height));
    let (req_w, req_h, logical_width, logical_height) =
        compute_external_encoded_dimensions(selected_display, offer_max_dim);
    let mut local_caps = external_encoded_usp_capabilities(&payload.offer);
    local_caps.max_width = req_w.min(u32::from(u16::MAX)) as u16;
    local_caps.max_height = req_h.min(u32::from(u16::MAX)) as u16;

    let provisional_port = u16::from(
        payload.offer.preferred_transport == TransportMode::RawUdp
            && params.viewer_udp_port != 0
            && bind_policy == UdpBindPolicy::PreferRawUdp,
    );
    let mut accept = negotiate_stream_accept(&payload.offer, &local_caps, provisional_port);
    if !accept.accepted {
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        reject(format!("negotiation_rejected: {:?}", accept.reject_reason));
        return;
    }

    let fps = u32::from(accept.negotiated_fps).clamp(15, 60);
    let requested_codec = match accept.selected_video_codec {
        CodecMode::Hevc => EncodedVideoCodec::Hevc,
        _ => EncodedVideoCodec::H264,
    };
    let initial_bitrate_bps = payload
        .offer
        .initial_bitrate_kbps
        .clamp(2_000, 12_000)
        .saturating_mul(1_000);

    if stop.admit_capture().is_err() {
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        return;
    }
    let mut stream_handle = match params.screen_capture.start_encoded_video_stream(
        EncodedVideoStreamConfig {
            codec: requested_codec,
            width: req_w,
            height: req_h,
            fps,
            bitrate_bps: initial_bitrate_bps,
        },
    ) {
        Ok(h) => h,
        Err(err) => {
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            reject(format!("external_video_start_failed: {err}"));
            return;
        }
    };

    let sender_encoder_setup_ms =
        u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    if stop.stopped() {
        stream_handle.stop();
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        return;
    }
    let stream_info = stream_handle.stream_info();
    let (actual_w, actual_h) = stream_handle.negotiated_dimensions();
    let width = (actual_w & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_WIDTH);
    let height = (actual_h & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_HEIGHT);
    let negotiated_codec = stream_handle.negotiated_codec();

    accept.selected_mode = StreamMode::UltraLowLatencyVideo;
    accept.selected_video_codec = encoded_codec_to_wire(negotiated_codec);
    accept.negotiated_width = width as u16;
    accept.negotiated_height = height as u16;
    accept.negotiated_fps = fps as u16;
    accept.negotiated_slices_per_frame = 1;
    accept.audio = None;
    accept.cursor_channel_enabled = false;
    accept.ltr_enabled = false;
    accept.hdr_enabled = false;
    accept.selected_chroma = ChromaFormat::Yuv420;
    accept.selected_bit_depth = BitDepth::Bit8;

    let exporter_secret = derive_usp_exporter_secret(
        params.viewer_peer.as_str(),
        params.local_device_id.as_str(),
        &payload.sender_cert_fp,
        session_id,
        &payload.offer.session_id,
        &payload.session_nonce,
    );
    let creds = match SessionCredentials::new(
        exporter_secret,
        payload.offer.session_id,
        payload.offer.stream_id,
    ) {
        Ok(c) => c.with_cipher_suite(accept.selected_cipher),
        Err(e) => {
            stream_handle.stop();
            if let Some(q) = quic_fallback {
                q.shutdown();
            }
            reject(format!("invalid_credentials: {e}"));
            return;
        }
    };

    let mut sender_cfg = SenderConfig::new(width, height, fps, StreamMode::UltraLowLatencyVideo);
    sender_cfg.stream_id = payload.offer.stream_id;
    sender_cfg.initial_mtu = usize::from(accept.negotiated_mtu).clamp(512, SAFE_ETHERNET_MTU);
    sender_cfg.poll_mode = PollMode::Blocking {
        poll_timeout: Duration::from_millis(2),
    };
    sender_cfg.video_codec = encoded_codec_to_hw(negotiated_codec);
    sender_cfg.external_video_encoder = true;
    sender_cfg.cc.initial_bitrate_bps = u64::from(initial_bitrate_bps);
    sender_cfg.cc.min_bitrate_bps = 800_000;
    sender_cfg.cc.max_bitrate_bps = 16_000_000;
    let is_relayed_ext = bind_policy != UdpBindPolicy::PreferRawUdp
        || prebound_ubr3.is_some()
        || accept.selected_transport == TransportMode::QuicDatagramFallback;
    configure_production_sender(&mut sender_cfg);
    if is_relayed_ext {
        configure_wan_relay_sender(
            &mut sender_cfg,
            0,
            Some(payload.offer.initial_bitrate_kbps),
        );
    }

    let bind_addr = bind_addr_for_peer_ip(params.viewer_ip);
    let viewer_udp_addr = SocketAddr::new(params.viewer_ip, params.viewer_udp_port);
    let need_relay_now = bind_policy == UdpBindPolicy::EncryptedRelayOnly
        || (accept.selected_transport == TransportMode::QuicDatagramFallback
            && quic_fallback.is_none()
            && params.wan_relay_server.is_some());
    let (effective_fallback, fallback_pacer): (
        Option<Arc<dyn MediaDatagramTransport>>,
        Option<Arc<MicrosecondPacer>>,
    ) = if let Some(prebound) = prebound_ubr3 {
        let ubr3_pacer = sender_cfg.enable_pacer.then(|| {
            let initial_pace = (sender_cfg.cc.initial_bitrate_bps * 125) / 100;
            Arc::new(MicrosecondPacer::new(initial_pace, WAN_RELAY_PACER_BURST_US))
        });
        let pacer_hook = ubr3_pacer
            .as_ref()
            .map(|p| Arc::clone(p) as Arc<dyn PacerHook>);
        if let Ok(ubr3) =
            attach_ubr3_relay_transport(prebound, &creds, SessionRole::Initiator, pacer_hook)
        {
            if let Some(unused_quic) = quic_fallback {
                shutdown_transport_in_background(unused_quic);
            }
            (Some(ubr3), ubr3_pacer)
        } else {
            if let Some(backup) = &quic_fallback
                && let Err(err) = announce_quic_fallback(session_id, &*send_control)
            {
                stream_handle.stop();
                backup.shutdown();
                reject(format!("quic_fallback_announcement_failed: {err}"));
                return;
            }
            let quic_pacer = quic_fallback
                .as_ref()
                .and_then(|t| t.pacing_controller());
            if let Some(ref p) = quic_pacer {
                p.set_target_bps((sender_cfg.cc.initial_bitrate_bps * 125) / 100);
            }
            (quic_fallback, quic_pacer)
        }
    } else if need_relay_now {
        if let Some(unused_quic) = quic_fallback {
            shutdown_transport_in_background(unused_quic);
        }
        let Some(relay_addr) = params.wan_relay_server else {
            stream_handle.stop();
            reject("wan_relay_unavailable: EncryptedRelayOnly requested without wan_relay_server".to_owned());
            return;
        };
        let relay_pacer = Arc::new(MicrosecondPacer::new(
            (sender_cfg.cc.initial_bitrate_bps * 125) / 100,
            WAN_RELAY_PACER_BURST_US,
        ));
        let pacer_hook = Arc::clone(&relay_pacer) as Arc<dyn PacerHook>;
        match connect_usp_relay_transport(
            &creds,
            SessionRole::Initiator,
            relay_addr,
            Some(pacer_hook),
        ) {
            Ok(relay) => (Some(relay), Some(relay_pacer)),
            Err(reason) => {
                stream_handle.stop();
                reject(reason);
                return;
            }
        }
    } else {
        let quic_pacer = quic_fallback
            .as_ref()
            .and_then(|t| t.pacing_controller());
        if let Some(ref p) = quic_pacer {
            p.set_target_bps((sender_cfg.cc.initial_bitrate_bps * 125) / 100);
        }
        (quic_fallback, quic_pacer)
    };

    let resolved_tx = match resolve_sender_transport(
        &accept,
        bind_policy,
        || {
            let cipher = creds
                .derive_cipher(SessionRole::Initiator)
                .map_err(|e| format!("failed to derive 0-RTT USP media cipher: {e}"))?;
            let (pacer_opt, pacer_hook): (Option<Arc<MicrosecondPacer>>, Arc<dyn PacerHook>) =
                if sender_cfg.enable_pacer {
                    let initial_pace = (sender_cfg.cc.initial_bitrate_bps * 135) / 100;
                    let p = Arc::new(MicrosecondPacer::new(
                        initial_pace,
                        PRODUCTION_LAN_PACER_BURST_US,
                    ));
                    let hook: Arc<dyn PacerHook> = Arc::clone(&p) as Arc<dyn PacerHook>;
                    (Some(p), hook)
                } else {
                    (None, Arc::new(NoopPacer))
                };
            let mut udp_cfg = UdpTransportConfig::new(bind_addr, viewer_udp_addr);
            udp_cfg.poll_mode = sender_cfg.poll_mode;
            udp_cfg.pool_capacity = sender_cfg.pool_capacity;
            udp_cfg.tx_queue_capacity = udp_cfg.tx_queue_capacity.max(sender_cfg.pool_capacity);
            udp_cfg.rx_queue_capacity = udp_cfg.rx_queue_capacity.max(sender_cfg.pool_capacity);
            udp_cfg.pool_buf_size = sender_cfg.initial_mtu.max(LAN_JUMBO_MTU_BYTES);
            udp_cfg.pacer = pacer_hook;
            udp_cfg.mtu = MtuConfig {
                initial_mtu: sender_cfg.initial_mtu,
                ..MtuConfig::default()
            };
            let udp = UdpMediaTransport::bind(udp_cfg, cipher)
                .map(Arc::new)
                .map_err(|e| format!("failed to bind USP UDP media socket: {e}"))?;
            Ok((udp, pacer_opt))
        },
        effective_fallback,
        fallback_pacer,
    ) {
        Ok(tx) => tx,
        Err(reason) => {
            stream_handle.stop();
            reject(reason);
            return;
        }
    };

    accept.selected_transport = resolved_tx.selected_transport;
    accept.receiver_udp_port = resolved_tx.sender_udp_port;
    accept.negotiated_mtu = resolved_tx.effective_mtu as u16;
    let sender_udp_port = resolved_tx.sender_udp_port;
    sender_cfg.initial_mtu = resolved_tx.effective_mtu;

    // If UDP binding fell back to QUIC/Relay late on the external-encoder path, synchronize
    // WAN congestion control, pacer target bitrate, and the live external encoder bitrate.
    let resolved_pacer = resolved_tx
        .pacer
        .or_else(|| resolved_tx.transport.pacing_controller());
    let effective_is_relayed_ext = is_relayed_ext
        || resolved_tx.selected_transport == TransportMode::QuicDatagramFallback
        || resolved_tx.transport.kind() != TransportKind::RawUdp;
    if effective_is_relayed_ext && !is_relayed_ext {
        let wan_bps = apply_resolved_sender_transport_policy(
            &mut accept,
            &mut sender_cfg,
            true,
            width,
            height,
            fps,
            payload.offer.initial_bitrate_kbps,
            resolved_pacer.as_deref(),
        );
        stream_handle.set_bitrate(u32::try_from(wan_bps).unwrap_or(u32::MAX));
    }

    let tx_transport_kind = resolved_tx.transport.kind();
    let tx_for_err = Arc::clone(&resolved_tx.transport);
    let mut sender = match UspSender::with_transport(
        sender_cfg,
        stop.guard_transport(resolved_tx.transport),
        resolved_pacer,
        None,
    ) {
        Ok(s) => s,
        Err(e) => {
            stream_handle.stop();
            tx_for_err.shutdown();
            reject(format!("sender_init_failed: {e}"));
            return;
        }
    };

    let accept_bytes = match encode_frame(&WireStreamAcceptPayload {
        accept,
        logical_width,
        logical_height,
        hardware_accelerated: true,
    }) {
        Ok(b) => b,
        Err(e) => {
            stream_handle.stop();
            sender.shutdown();
            reject(format!("encode_accept_failed: {e}"));
            return;
        }
    };

    if send_control(ControlMessage::StreamAccept {
        session_id,
        udp_port: sender_udp_port,
        accept_bytes,
    })
    .is_err()
    {
        stream_handle.stop();
        sender.shutdown();
        return;
    }

    let sender_offer_to_accept_ms =
        u64::try_from(offer_rx_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let codec_str = codec_mode_label(encoded_codec_to_wire(negotiated_codec)).to_owned();
    let transport_str = transport_kind_label(tx_transport_kind).to_owned();
    let daemon_codec_setup_ms = stream_info.as_ref().map_or(0, |i| i.codec_setup_ms);
    let daemon_mirror_setup_ms = stream_info.as_ref().map_or(0, |i| i.mirror_setup_ms);
    let encoder_name = stream_info
        .as_ref()
        .filter(|i| !i.encoder_name.is_empty())
        .map(|i| i.encoder_name.clone());
    let mirror_backend = stream_info
        .as_ref()
        .filter(|i| !i.mirror_backend.is_empty())
        .map(|i| i.mirror_backend.clone());
    let low_latency_active = stream_info.as_ref().map(|i| i.low_latency_active);
    params.diag.register_stream(UspStreamDiagnostics {
        role: "sender".to_owned(),
        peer_id: params.viewer_peer.as_str().to_owned(),
        session_id,
        transport: transport_str.clone(),
        mode: stream_mode_label(StreamMode::UltraLowLatencyVideo).to_owned(),
        codec: codec_str.clone(),
        encoder_name: encoder_name.clone(),
        mirror_backend: mirror_backend.clone(),
        low_latency_active,
        width,
        height,
        relayed: params.peer_relayed || tx_transport_kind == TransportKind::EncryptedRelay,
        startup: UspStartupTiming {
            sender_encoder_setup_ms,
            sender_offer_to_accept_ms,
            daemon_codec_setup_ms,
            daemon_mirror_setup_ms,
            ..UspStartupTiming::default()
        },
        ..UspStreamDiagnostics::default()
    });
    if let Some(ref store) = params.log_store {
        store.record(
            "info",
            "usp",
            format!(
                "external tx started peer={} sid={} {}x{} {} {} enc={} mirror={} ll={:?} setup={}ms(codec={}ms,mirror={}ms) accept={}ms",
                params.viewer_peer.as_str(),
                session_id,
                width,
                height,
                codec_str,
                transport_str,
                encoder_name.as_deref().unwrap_or("unknown"),
                mirror_backend.as_deref().unwrap_or("unknown"),
                low_latency_active,
                sender_encoder_setup_ms,
                daemon_codec_setup_ms,
                daemon_mirror_setup_ms,
                sender_offer_to_accept_ms
            ),
        );
    }

    let stop_reason = run_external_encoded_sender_loop(
        session_id,
        params.viewer_peer.as_str(),
        width,
        height,
        stream_handle,
        sender,
        &stop.flag,
        offer_rx_at,
        &params.diag,
        params.log_store.as_deref(),
        &move |reason: String| {
            let _ = send_control(ControlMessage::StreamStop {
                session_id,
                reason: Some(reason),
            });
        },
    );
    params
        .diag
        .mark_stream_stopped("sender", session_id, stop_reason);
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn run_external_encoded_sender_loop(
    session_id: u64,
    peer_id: &str,
    stream_w: u32,
    stream_h: u32,
    mut handle: Box<dyn EncodedVideoStreamHandle>,
    mut sender: UspSender,
    stop: &AtomicBool,
    offer_rx_at: Instant,
    diag: &UspDiagnosticsRegistry,
    log_store: Option<&UnbezelLogStore>,
    on_stop_reason: &(dyn Fn(String) + Send),
) -> Option<String> {
    let mut stop_reason: Option<String> = None;
    let poll_timeout = Duration::from_millis(20);
    let mut consecutive_send_errors = 0u32;
    let mut last_keyframe_req: Option<Instant> = None;
    let mut first_frame_sent = false;
    let mut last_frame_at: Option<Instant> = None;
    let mut window_start = Instant::now();
    let mut window_frames = 0u32;
    let mut window_bytes = 0u64;
    let mut total_frames_sent = 0u64;
    let mut total_keyframes_sent = 0u64;
    let mut last_encode_wait_us = 0u64;
    let mut last_send_us = 0u64;
    let mut last_interval_us = 0u64;
    let mut unacked_since: Option<Instant> = None;
    let mut frames_since_feedback = 0u32;

    while !stop.load(Ordering::Acquire) {
        if let Ok(fb) = sender.poll_feedback()
            && fb > 0
        {
            unacked_since = None;
            frames_since_feedback = 0;
        }
        if frames_since_feedback >= SENDER_FEEDBACK_SILENCE_MIN_FRAMES
            && unacked_since.is_some_and(|since| since.elapsed() >= SENDER_FEEDBACK_SILENCE_TIMEOUT)
        {
            let reason = "receiver_feedback_timeout: viewer stopped responding".to_owned();
            stop_reason = Some(reason.clone());
            on_stop_reason(reason);
            break;
        }
        // Keep asking at a bounded rate until a complete IDR reaches the transport.
        if sender.has_pending_keyframe()
            && last_keyframe_req
                .is_none_or(|t| t.elapsed() >= STATIC_IDLE_KEYFRAME_RESEND_COOLDOWN)
        {
            handle.request_keyframe();
            last_keyframe_req = Some(Instant::now());
        }
        if let Some(bitrate_bps) = sender.take_bitrate_update() {
            handle.set_bitrate(bitrate_bps);
        }

        if stop.load(Ordering::Acquire) {
            break;
        }
        let wait_start = Instant::now();
        match handle.next_frame(poll_timeout) {
            Ok(Some(frame)) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if frame.width != stream_w || frame.height != stream_h {
                    let reason = "orientation_changed".to_owned();
                    stop_reason = Some(reason.clone());
                    on_stop_reason(reason);
                    break;
                }
                let encode_wait_us =
                    u64::try_from(wait_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                let frame_interval_us = last_frame_at.map_or(0, |prev| {
                    u64::try_from(prev.elapsed().as_micros()).unwrap_or(u64::MAX)
                });
                last_frame_at = Some(Instant::now());
                let hw_codec = encoded_codec_to_hw(frame.codec);
                let ts_us = if frame.pts_us > 0 {
                    frame.pts_us as u32
                } else {
                    monotonic_now_us() as u32
                };
                let payload_len = frame.annex_b.len();
                let send_start = Instant::now();
                match sender.send_preencoded_video_frame(
                    hw_codec,
                    &frame.annex_b,
                    frame.is_keyframe,
                    ts_us,
                ) {
                    Ok(report) if report.packets_sent == 0 => {}
                    Ok(report) => {
                        let send_us =
                            u64::try_from(send_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                        consecutive_send_errors = 0;
                        frames_since_feedback = frames_since_feedback.saturating_add(1);
                        if unacked_since.is_none() {
                            unacked_since = Some(Instant::now());
                        }
                        total_frames_sent = total_frames_sent.saturating_add(1);
                        if frame.is_keyframe {
                            total_keyframes_sent = total_keyframes_sent.saturating_add(1);
                        }
                        window_frames = window_frames.saturating_add(1);
                        window_bytes = window_bytes.saturating_add(payload_len as u64);
                        last_encode_wait_us = encode_wait_us;
                        last_send_us = send_us;
                        last_interval_us = frame_interval_us;

                        if !first_frame_sent {
                            first_frame_sent = true;
                            let first_ms = u64::try_from(offer_rx_at.elapsed().as_millis())
                                .unwrap_or(u64::MAX);
                            diag.update_startup_timing("sender", session_id, |s| {
                                s.sender_first_frame_ms = first_ms;
                            });
                            if let Some(store) = log_store {
                                store.record(
                                    "info",
                                    "usp",
                                    format!(
                                        "external tx first frame peer={peer_id} sid={session_id} first_frame={first_ms}ms bytes={payload_len} key={} send_us={send_us}",
                                        frame.is_keyframe
                                    ),
                                );
                            }
                        }

                        let rtt_us = sender
                            .last_twcc_rtt_us()
                            .unwrap_or_else(|| u64::from(sender.stats().transport.rtt.p50_us));
                        diag.trace().record_fast(
                            TraceEventKind::VideoTx,
                            session_id,
                            Some(peer_id),
                            report.frame_id.unwrap_or(total_frames_sent as u32),
                            u32::try_from(payload_len).unwrap_or(u32::MAX),
                            frame.is_keyframe,
                            encode_wait_us,
                            send_us,
                            frame_interval_us,
                            rtt_us,
                            None,
                        );
                    }
                    Err(e) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        if is_fatal_stream_error(&e) {
                            let reason = format!("stream_send_error: {e}");
                            stop_reason = Some(reason.clone());
                            on_stop_reason(reason);
                            break;
                        }
                        consecutive_send_errors = consecutive_send_errors.saturating_add(1);
                        if consecutive_send_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                            let reason = format!("stream_send_error: {e}");
                            stop_reason = Some(reason.clone());
                            on_stop_reason(reason);
                            break;
                        }
                        sender.request_keyframe();
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                if !stop.load(Ordering::Acquire) {
                    let msg = err.to_string();
                    let reason = if msg.contains("orientation_changed") {
                        "orientation_changed".to_owned()
                    } else {
                        format!("external_video_error: {msg}")
                    };
                    stop_reason = Some(reason.clone());
                    on_stop_reason(reason);
                }
                break;
            }
        }

        let win_dt = window_start.elapsed();
        if win_dt >= Duration::from_secs(1) {
            let secs = win_dt.as_secs_f32().max(0.001);
            let fps = (window_frames as f32) / secs;
            let kbps = (((window_bytes as f64) * 8.0) / (f64::from(secs) * 1000.0)).round() as u32;
            let s_stats = sender.stats();
            let loss_pct = ((s_stats.cc.loss_rate * 100.0) as f32).clamp(0.0, 100.0);
            diag.update_stream_sample(
                "sender",
                session_id,
                UspSecondSample {
                    ts_ms: 0,
                    fps,
                    bitrate_kbps: kbps,
                    rtt_us: u64::from(s_stats.transport.rtt.p50_us),
                    rtt_p99_us: u64::from(s_stats.transport.rtt.p99_us),
                    loss_pct,
                    fec_recovered: 0,
                    frames_dropped: s_stats.transport.tx_queue_drops,
                    decode_us: 0,
                    frame_prep_us: 0,
                    frame_interval_us: last_interval_us,
                    encode_wait_us: last_encode_wait_us,
                    send_us: last_send_us,
                    keyframes: total_keyframes_sent,
                },
                total_frames_sent,
                s_stats.transport.tx_queue_drops,
                total_keyframes_sent,
                s_stats.transport.rx_bytes,
                s_stats.transport.tx_bytes,
                true,
            );
            window_frames = 0;
            window_bytes = 0;
            window_start = Instant::now();
        }
    }

    handle.stop();
    sender.shutdown();
    let final_stats = sender.stats();
    diag.update_stream_bytes(
        "sender",
        session_id,
        final_stats.transport.rx_bytes,
        final_stats.transport.tx_bytes,
    );
    stop_reason
}

#[inline]
fn bgra_to_rgba_opaque_chunk(src: &[u8], dst: &mut [u8]) {
    let (src_px, _) = src.as_chunks::<4>();
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
        let px = u32::from_le_bytes(*s);
        let rgba = (px & 0x0000_FF00)
            | ((px & 0x00FF_0000) >> 16)
            | ((px & 0x0000_00FF) << 16)
            | 0xFF00_0000;
        *d = rgba.to_le_bytes();
    }
}

#[inline]
fn bgra_to_rgba_opaque_in_place_chunk(buf: &mut [u8]) {
    let (pxs, _) = buf.as_chunks_mut::<4>();
    for px in pxs {
        let v = u32::from_le_bytes(*px);
        let rgba =
            (v & 0x0000_FF00) | ((v & 0x00FF_0000) >> 16) | ((v & 0x0000_00FF) << 16) | 0xFF00_0000;
        *px = rgba.to_le_bytes();
    }
}

/// Copies bit-exact sharp 4:4:4 RGBA tiles (`mask[ty * cols + tx] == 0`) from `sharp_rgba`
/// onto `video_rgba` in-place so static UI/text outside active hardware video ROI regions stays
/// razor-sharp on CPU / non-Metal render paths.
#[allow(clippy::too_many_arguments)]
fn overlay_sharp_tiles_into_rgba(
    video_rgba: &mut [u8],
    sharp_rgba: &[u8],
    width: u32,
    height: u32,
    mask: &[u8],
    cols: u32,
    rows: u32,
    tile_size: u32,
) {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if video_rgba.len() < expected
        || sharp_rgba.len() < expected
        || tile_size == 0
        || mask.len() < (cols as usize).saturating_mul(rows as usize)
    {
        return;
    }
    let stride = (width as usize) * 4;
    for ty in 0..rows {
        let y0 = ty * tile_size;
        let y1 = y0.saturating_add(tile_size).min(height);
        for tx in 0..cols {
            let idx = (ty as usize) * (cols as usize) + (tx as usize);
            if mask[idx] != 0 {
                continue;
            }
            let x0 = tx * tile_size;
            let x1 = x0.saturating_add(tile_size).min(width);
            let row_bytes = ((x1 - x0) as usize) * 4;
            if row_bytes == 0 {
                continue;
            }
            let x_byte = (x0 as usize) * 4;
            for y in y0..y1 {
                let off = (y as usize) * stride + x_byte;
                video_rgba[off..off + row_bytes].copy_from_slice(&sharp_rgba[off..off + row_bytes]);
            }
        }
    }
}

/// Converts tightly packed BGRA8 pixels into opaque RGBA8 directly into `dst` in a single
/// auto-vectorizable pass without spawning per-frame OS threads.
pub fn bgra_to_rgba_opaque_into(src: &[u8], dst: &mut [u8]) {
    let usable_bytes = src.len().min(dst.len()) & !3;
    if usable_bytes == 0 {
        return;
    }
    bgra_to_rgba_opaque_chunk(&src[..usable_bytes], &mut dst[..usable_bytes]);
}

/// Converts tightly packed BGRA8 pixels to opaque RGBA8 in-place inside `buf` in a single
/// auto-vectorizable pass without spawning per-frame OS threads.
pub fn bgra_to_rgba_opaque_in_place(buf: &mut [u8]) {
    let usable_bytes = buf.len() & !3;
    if usable_bytes == 0 {
        return;
    }
    bgra_to_rgba_opaque_in_place_chunk(&mut buf[..usable_bytes]);
}

#[inline]
fn force_rgba_opaque_in_place(buf: &mut [u8]) {
    let (pxs, _) = buf.as_chunks_mut::<4>();
    for px in pxs {
        px[3] = 0xFF;
    }
}

fn scale_stripe_threads(work_pixels: usize, dst_rows: usize) -> usize {
    if work_pixels < PARALLEL_SCALE_MIN_PIXELS || dst_rows < 64 {
        return 1;
    }
    let avail = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    let cap = if work_pixels >= 2560 * 1440 { 6 } else { 4 };
    avail.clamp(1, cap).min(dst_rows / 32).max(1)
}

#[derive(Debug, Clone, Copy)]
struct BilinearTap {
    i0: usize,
    i1: usize,
    /// Fixed-point weight for `i1` in `0..=256` (`w0 = 256 - w1`).
    w1: u16,
}

fn build_bilinear_taps(src_len: u32, dst_len: u32, out: &mut Vec<BilinearTap>) {
    out.clear();
    out.reserve(dst_len as usize);
    let src_u64 = u64::from(src_len);
    let dst_u64 = u64::from(dst_len);
    let max_fp = u64::from(src_len - 1) << 16;
    let denom = 2 * dst_u64;
    for d in 0..dst_u64 {
        let center = ((2 * d + 1) * src_u64 * 65_536) / denom;
        let sx_fp = center.saturating_sub(32_768).min(max_fp);
        let i0 = (sx_fp >> 16) as usize;
        let i1 = (i0 + 1).min((src_len - 1) as usize);
        let frac16 = (sx_fp & 0xFFFF) as u32;
        let w1 = ((frac16 + 128) >> 8) as u16;
        out.push(BilinearTap { i0, i1, w1 });
    }
}

fn box_downscale_2x2_stripe(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_stripe: &mut [u8],
    y_start: usize,
) {
    let dst_w = src_w / 2;
    let dst_h = src_h / 2;
    let odd_w = (src_w & 1) == 1;
    let odd_h = (src_h & 1) == 1;
    let even_cols = if odd_w { dst_w - 1 } else { dst_w };
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;

    for (local_y, dst_row) in dst_stripe.chunks_exact_mut(dst_stride).enumerate() {
        let dy = y_start + local_y;
        let sy = dy * 2;
        let last_odd_row = odd_h && dy + 1 == dst_h;
        let row0 = &src[sy * src_stride..(sy + 1) * src_stride];
        let row1 = &src[(sy + 1) * src_stride..(sy + 2) * src_stride];

        if last_odd_row {
            let row2 = &src[(sy + 2) * src_stride..(sy + 3) * src_stride];
            let (r0_pairs, _) = row0[..even_cols * 8].as_chunks::<8>();
            let (r1_pairs, _) = row1[..even_cols * 8].as_chunks::<8>();
            let (r2_pairs, _) = row2[..even_cols * 8].as_chunks::<8>();
            let (out_px, _) = dst_row[..even_cols * 4].as_chunks_mut::<4>();
            for (((a, b), c), d) in r0_pairs
                .iter()
                .zip(r1_pairs.iter())
                .zip(r2_pairs.iter())
                .zip(out_px.iter_mut())
            {
                for ch in 0..3 {
                    let sum = u16::from(a[ch])
                        + u16::from(a[4 + ch])
                        + u16::from(b[ch])
                        + u16::from(b[4 + ch])
                        + u16::from(c[ch])
                        + u16::from(c[4 + ch]);
                    d[ch] = ((sum + 3) / 6) as u8;
                }
                d[3] = 0xFF;
            }
            if odd_w {
                let sx = even_cols * 8;
                let d = &mut dst_row[even_cols * 4..even_cols * 4 + 4];
                for ch in 0..3 {
                    let sum = u16::from(row0[sx + ch])
                        + u16::from(row0[sx + 4 + ch])
                        + u16::from(row0[sx + 8 + ch])
                        + u16::from(row1[sx + ch])
                        + u16::from(row1[sx + 4 + ch])
                        + u16::from(row1[sx + 8 + ch])
                        + u16::from(row2[sx + ch])
                        + u16::from(row2[sx + 4 + ch])
                        + u16::from(row2[sx + 8 + ch]);
                    d[ch] = ((sum + 4) / 9) as u8;
                }
                d[3] = 0xFF;
            }
        } else {
            let (r0_pairs, _) = row0[..even_cols * 8].as_chunks::<8>();
            let (r1_pairs, _) = row1[..even_cols * 8].as_chunks::<8>();
            let (out_px, _) = dst_row[..even_cols * 4].as_chunks_mut::<4>();
            for ((a, b), d) in r0_pairs.iter().zip(r1_pairs.iter()).zip(out_px.iter_mut()) {
                d[0] = ((u16::from(a[0]) + u16::from(a[4]) + u16::from(b[0]) + u16::from(b[4]) + 2)
                    >> 2) as u8;
                d[1] = ((u16::from(a[1]) + u16::from(a[5]) + u16::from(b[1]) + u16::from(b[5]) + 2)
                    >> 2) as u8;
                d[2] = ((u16::from(a[2]) + u16::from(a[6]) + u16::from(b[2]) + u16::from(b[6]) + 2)
                    >> 2) as u8;
                d[3] = 0xFF;
            }
            if odd_w {
                let sx = even_cols * 8;
                let d = &mut dst_row[even_cols * 4..even_cols * 4 + 4];
                for ch in 0..3 {
                    let sum = u16::from(row0[sx + ch])
                        + u16::from(row0[sx + 4 + ch])
                        + u16::from(row0[sx + 8 + ch])
                        + u16::from(row1[sx + ch])
                        + u16::from(row1[sx + 4 + ch])
                        + u16::from(row1[sx + 8 + ch]);
                    d[ch] = ((sum + 3) / 6) as u8;
                }
                d[3] = 0xFF;
            }
        }
    }
}

fn box_downscale_2x2_rgba_single(src: &[u8], src_w: u32, src_h: u32, dst: &mut [u8]) {
    let src_w_us = src_w as usize;
    let src_h_us = src_h as usize;
    let dst_w_us = src_w_us / 2;
    let dst_h_us = src_h_us / 2;
    let dst_len = dst_h_us * dst_w_us * 4;
    box_downscale_2x2_stripe(src, src_w_us, src_h_us, &mut dst[..dst_len], 0);
}

fn box_downscale_2x1_rgba(src: &[u8], src_w: u32, src_h: u32, dst: &mut [u8]) {
    let src_w_us = src_w as usize;
    let src_h_us = src_h as usize;
    let dst_w_us = src_w_us / 2;
    let odd_w = (src_w_us & 1) == 1;
    let even_cols = if odd_w { dst_w_us - 1 } else { dst_w_us };
    let src_stride = src_w_us * 4;
    let dst_stride = dst_w_us * 4;
    let dst = &mut dst[..src_h_us * dst_stride];

    for (src_row, dst_row) in src
        .chunks_exact(src_stride)
        .zip(dst.chunks_exact_mut(dst_stride))
    {
        let (pairs, _) = src_row[..even_cols * 8].as_chunks::<8>();
        let (out_px, _) = dst_row[..even_cols * 4].as_chunks_mut::<4>();
        for (pair, d) in pairs.iter().zip(out_px.iter_mut()) {
            d[0] = ((u16::from(pair[0]) + u16::from(pair[4]) + 1) >> 1) as u8;
            d[1] = ((u16::from(pair[1]) + u16::from(pair[5]) + 1) >> 1) as u8;
            d[2] = ((u16::from(pair[2]) + u16::from(pair[6]) + 1) >> 1) as u8;
            d[3] = 0xFF;
        }
        if odd_w {
            let sx = even_cols * 8;
            let d = &mut dst_row[even_cols * 4..even_cols * 4 + 4];
            for ch in 0..3 {
                let sum = u16::from(src_row[sx + ch])
                    + u16::from(src_row[sx + 4 + ch])
                    + u16::from(src_row[sx + 8 + ch]);
                d[ch] = ((sum + 1) / 3) as u8;
            }
            d[3] = 0xFF;
        }
    }
}

fn box_downscale_1x2_rgba(src: &[u8], src_w: u32, src_h: u32, dst: &mut [u8]) {
    let src_w_us = src_w as usize;
    let src_h_us = src_h as usize;
    let dst_h_us = src_h_us / 2;
    let odd_h = (src_h_us & 1) == 1;
    let stride = src_w_us * 4;
    let dst = &mut dst[..dst_h_us * stride];

    for (dy, dst_row) in dst.chunks_exact_mut(stride).enumerate() {
        let sy = dy * 2;
        let row0 = &src[sy * stride..(sy + 1) * stride];
        let row1 = &src[(sy + 1) * stride..(sy + 2) * stride];
        let (r0_px, _) = row0.as_chunks::<4>();
        let (r1_px, _) = row1.as_chunks::<4>();
        let (out_px, _) = dst_row.as_chunks_mut::<4>();
        if odd_h && dy + 1 == dst_h_us {
            let row2 = &src[(sy + 2) * stride..(sy + 3) * stride];
            let (r2_px, _) = row2.as_chunks::<4>();
            for (((a, b), c), d) in r0_px
                .iter()
                .zip(r1_px.iter())
                .zip(r2_px.iter())
                .zip(out_px.iter_mut())
            {
                for ch in 0..3 {
                    let sum = u16::from(a[ch]) + u16::from(b[ch]) + u16::from(c[ch]);
                    d[ch] = ((sum + 1) / 3) as u8;
                }
                d[3] = 0xFF;
            }
        } else {
            for ((a, b), d) in r0_px.iter().zip(r1_px.iter()).zip(out_px.iter_mut()) {
                d[0] = ((u16::from(a[0]) + u16::from(b[0]) + 1) >> 1) as u8;
                d[1] = ((u16::from(a[1]) + u16::from(b[1]) + 1) >> 1) as u8;
                d[2] = ((u16::from(a[2]) + u16::from(b[2]) + 1) >> 1) as u8;
                d[3] = 0xFF;
            }
        }
    }
}

#[inline]
fn horiz_interp_row(src_row: &[u8], x_taps: &[BilinearTap], out: &mut [u16]) {
    let (src_px, _) = src_row.as_chunks::<4>();
    let (out_rgb, _) = out.as_chunks_mut::<3>();
    for (tap, d) in x_taps.iter().zip(out_rgb.iter_mut()) {
        let p0 = src_px[tap.i0];
        let p1 = src_px[tap.i1];
        let w1 = tap.w1;
        let w0 = 256 - w1;
        d[0] = u16::from(p0[0]) * w0 + u16::from(p1[0]) * w1;
        d[1] = u16::from(p0[1]) * w0 + u16::from(p1[1]) * w1;
        d[2] = u16::from(p0[2]) * w0 + u16::from(p1[2]) * w1;
    }
}

fn bilinear_scale_rgba_stripe(
    src: &[u8],
    src_w: usize,
    x_taps: &[BilinearTap],
    y_taps: &[BilinearTap],
    dst_stripe: &mut [u8],
    row_bufs: &mut [u16],
) {
    let dst_w = x_taps.len();
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;
    let (buf0, buf1) = row_bufs.split_at_mut(dst_w * 3);
    let mut cached_y0 = usize::MAX;
    let mut cached_y1 = usize::MAX;
    let mut swapped = false;

    for (ytap, dst_row) in y_taps.iter().zip(dst_stripe.chunks_exact_mut(dst_stride)) {
        if ytap.i0 == cached_y1 && ytap.i0 != cached_y0 {
            std::mem::swap(&mut cached_y0, &mut cached_y1);
            swapped = !swapped;
        }
        let (cur0, cur1): (&mut [u16], &mut [u16]) = if swapped {
            (&mut *buf1, &mut *buf0)
        } else {
            (&mut *buf0, &mut *buf1)
        };
        if cached_y0 != ytap.i0 {
            horiz_interp_row(
                &src[ytap.i0 * src_stride..(ytap.i0 + 1) * src_stride],
                x_taps,
                cur0,
            );
            cached_y0 = ytap.i0;
        }
        if ytap.i1 == ytap.i0 || ytap.w1 == 0 {
            let (r0_rgb, _) = cur0.as_chunks::<3>();
            let (dst_px, _) = dst_row.as_chunks_mut::<4>();
            for (s, d) in r0_rgb.iter().zip(dst_px.iter_mut()) {
                d[0] = ((u32::from(s[0]) + 128) >> 8) as u8;
                d[1] = ((u32::from(s[1]) + 128) >> 8) as u8;
                d[2] = ((u32::from(s[2]) + 128) >> 8) as u8;
                d[3] = 0xFF;
            }
        } else {
            if cached_y1 != ytap.i1 {
                horiz_interp_row(
                    &src[ytap.i1 * src_stride..(ytap.i1 + 1) * src_stride],
                    x_taps,
                    cur1,
                );
                cached_y1 = ytap.i1;
            }
            let wy1 = u32::from(ytap.w1);
            let wy0 = 256 - wy1;
            let (r0_rgb, _) = cur0.as_chunks::<3>();
            let (r1_rgb, _) = cur1.as_chunks::<3>();
            let (dst_px, _) = dst_row.as_chunks_mut::<4>();
            for ((a, b), d) in r0_rgb.iter().zip(r1_rgb.iter()).zip(dst_px.iter_mut()) {
                d[0] = ((u32::from(a[0]) * wy0 + u32::from(b[0]) * wy1 + 32_768) >> 16) as u8;
                d[1] = ((u32::from(a[1]) * wy0 + u32::from(b[1]) * wy1 + 32_768) >> 16) as u8;
                d[2] = ((u32::from(a[2]) * wy0 + u32::from(b[2]) * wy1 + 32_768) >> 16) as u8;
                d[3] = 0xFF;
            }
        }
    }
}

/// Maximum background worker threads spawned by [`RgbaScaleScratch`]'s persistent pool
/// (`cap = 6` total threads minus the calling thread).
const MAX_SCALE_WORKERS: usize = 5;

enum ScaleStripeTask {
    Box2x2 {
        src: Arc<Vec<u8>>,
        src_w: usize,
        src_h: usize,
        y_start: usize,
        y_count: usize,
    },
    Bilinear {
        src: Arc<Vec<u8>>,
        src_w: usize,
        x_taps: Arc<Vec<BilinearTap>>,
        y_taps: Arc<Vec<BilinearTap>>,
        y_start: usize,
        y_count: usize,
    },
}

struct ScaleWorkerSlot {
    generation: u64,
    task: Option<ScaleStripeTask>,
    /// Reusable per-worker output stripe buffer retained across frames (zero steady-state allocs).
    output: Vec<u8>,
}

struct ScalePoolState {
    shutdown: bool,
    slots: Vec<ScaleWorkerSlot>,
    pending: usize,
}

struct ScalePoolShared {
    state: OrderedMutex<ScalePoolState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

struct ScaleWorkerPool {
    shared: Arc<ScalePoolShared>,
    workers: Vec<JoinHandle<()>>,
    spawn_count: usize,
}

impl std::fmt::Debug for ScaleWorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScaleWorkerPool")
            .field("workers", &self.workers.len())
            .field("spawn_count", &self.spawn_count)
            .finish_non_exhaustive()
    }
}

impl ScaleWorkerPool {
    fn new(worker_count: usize) -> Self {
        let slots = (0..worker_count)
            .map(|_| ScaleWorkerSlot {
                generation: 0,
                task: None,
                output: Vec::new(),
            })
            .collect();
        let shared = Arc::new(ScalePoolShared {
            state: OrderedMutex::new(
                ScalePoolState {
                    shutdown: false,
                    slots,
                    pending: 0,
                },
                LockRank::LEAF,
                "RgbaScaleWorkerPool::state",
            ),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let shared_ref = Arc::clone(&shared);
            let spawned = std::thread::Builder::new()
                .name(format!("unbezel-rgba-scale-{idx}"))
                .spawn(move || Self::worker_loop(idx, &shared_ref));
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(_) => break,
            }
        }
        let spawn_count = workers.len();
        Self {
            shared,
            workers,
            spawn_count,
        }
    }

    fn worker_loop(idx: usize, shared: &ScalePoolShared) {
        let mut row_buf: Vec<u16> = Vec::new();
        let mut last_gen = 0u64;
        loop {
            let (task, mut out_buf) = {
                let Ok(mut state) = shared.state.lock() else {
                    return;
                };
                while !state.shutdown
                    && (state.slots[idx].generation == last_gen || state.slots[idx].task.is_none())
                {
                    match state.wait_condvar(&shared.work_cv) {
                        Ok(next) => state = next,
                        Err(_) => return,
                    }
                }
                if state.shutdown {
                    return;
                }
                last_gen = state.slots[idx].generation;
                let Some(task) = state.slots[idx].task.take() else {
                    continue;
                };
                let out_buf = std::mem::take(&mut state.slots[idx].output);
                (task, out_buf)
            };

            match &task {
                ScaleStripeTask::Box2x2 {
                    src,
                    src_w,
                    src_h,
                    y_start,
                    y_count,
                } => {
                    let needed = (*y_count) * (*src_w / 2) * 4;
                    if out_buf.len() != needed {
                        out_buf.resize(needed, 0);
                    }
                    box_downscale_2x2_stripe(src, *src_w, *src_h, &mut out_buf, *y_start);
                }
                ScaleStripeTask::Bilinear {
                    src,
                    src_w,
                    x_taps,
                    y_taps,
                    y_start,
                    y_count,
                } => {
                    let dst_w = x_taps.len();
                    let needed = (*y_count) * dst_w * 4;
                    if out_buf.len() != needed {
                        out_buf.resize(needed, 0);
                    }
                    let row_needed = dst_w * 6;
                    if row_buf.len() < row_needed {
                        row_buf.resize(row_needed, 0);
                    }
                    bilinear_scale_rgba_stripe(
                        src,
                        *src_w,
                        x_taps,
                        &y_taps[*y_start..(*y_start + *y_count)],
                        &mut out_buf,
                        &mut row_buf[..row_needed],
                    );
                }
            }
            // Drop `Arc` clones BEFORE signaling completion so the caller regains unique
            // ownership (`Arc::get_mut`) immediately upon waking.
            drop(task);

            let Ok(mut state) = shared.state.lock() else {
                return;
            };
            state.slots[idx].output = out_buf;
            state.pending = state.pending.saturating_sub(1);
            let done = state.pending == 0;
            drop(state);
            if done {
                shared.done_cv.notify_one();
            }
        }
    }

    fn run_batch(
        &self,
        worker_tasks: &mut [Option<(usize, usize, ScaleStripeTask)>; MAX_SCALE_WORKERS],
        active: usize,
        dst: &mut [u8],
        run_local: impl FnOnce(&mut [u8]),
    ) {
        if active == 0 {
            run_local(dst);
            return;
        }
        let mut ranges = [(0usize, 0usize); MAX_SCALE_WORKERS];
        let mut queued = 0usize;
        {
            let Ok(mut state) = self.shared.state.lock() else {
                for slot in worker_tasks.iter_mut().take(active) {
                    let _ = slot.take();
                }
                run_local(dst);
                return;
            };
            for slot in worker_tasks.iter_mut().take(active) {
                if let Some((byte_start, byte_len, task)) = slot.take() {
                    ranges[queued] = (byte_start, byte_len);
                    state.slots[queued].task = Some(task);
                    state.slots[queued].generation = state.slots[queued].generation.wrapping_add(1);
                    queued += 1;
                }
            }
            state.pending = queued;
            drop(state);
            if queued > 0 {
                self.shared.work_cv.notify_all();
            }
        }

        // Execute stripe 0 directly on the calling thread while workers execute stripes 1..queued.
        run_local(dst);
        if queued == 0 {
            return;
        }

        let Ok(mut state) = self.shared.state.lock() else {
            return;
        };
        while state.pending > 0 && !state.shutdown {
            match state.wait_condvar(&self.shared.done_cv) {
                Ok(next) => state = next,
                Err(_) => return,
            }
        }
        for (idx, &(byte_start, byte_len)) in ranges.iter().take(queued).enumerate() {
            let out = &state.slots[idx].output;
            if out.len() >= byte_len && byte_start + byte_len <= dst.len() {
                dst[byte_start..byte_start + byte_len].copy_from_slice(&out[..byte_len]);
            }
        }
    }
}

impl Drop for ScaleWorkerPool {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.shutdown = true;
            drop(state);
            self.shared.work_cv.notify_all();
            self.shared.done_cv.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Reusable scratch buffers and persistent worker pool for zero-steady-state-allocation RGBA8
/// scaling on the USP receiver worker thread (or lazy CPU fallback).
#[derive(Debug)]
pub struct RgbaScaleScratch {
    src_scratch: Arc<Vec<u8>>,
    half_a: Arc<Vec<u8>>,
    half_b: Arc<Vec<u8>>,
    x_taps: Arc<Vec<BilinearTap>>,
    y_taps: Arc<Vec<BilinearTap>>,
    cached_dims: (u32, u32, u32, u32),
    row_scratch: Vec<u16>,
    pool: Option<ScaleWorkerPool>,
    use_worker_pool: bool,
}

impl Default for RgbaScaleScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl RgbaScaleScratch {
    /// Creates reusable scaler scratch with a lazily initialized persistent worker pool.
    pub fn new() -> Self {
        Self {
            src_scratch: Arc::new(Vec::new()),
            half_a: Arc::new(Vec::new()),
            half_b: Arc::new(Vec::new()),
            x_taps: Arc::new(Vec::new()),
            y_taps: Arc::new(Vec::new()),
            cached_dims: (0, 0, 0, 0),
            row_scratch: Vec::new(),
            pool: None,
            use_worker_pool: true,
        }
    }

    /// Creates a single-threaded scratch instance (used by one-off convenience scaling so
    /// transient thumbnail/fallback calls never spawn or tear down OS worker threads).
    fn single_threaded() -> Self {
        Self {
            use_worker_pool: false,
            ..Self::new()
        }
    }

    #[cfg(test)]
    fn worker_spawn_count(&self) -> usize {
        self.pool.as_ref().map_or(0, |p| p.spawn_count)
    }

    #[cfg(test)]
    fn scratch_buffer_fingerprint(&self) -> Vec<(usize, usize)> {
        let mut out = vec![
            (self.half_a.as_ptr() as usize, self.half_a.capacity()),
            (self.half_b.as_ptr() as usize, self.half_b.capacity()),
            (self.x_taps.as_ptr() as usize, self.x_taps.capacity()),
            (self.y_taps.as_ptr() as usize, self.y_taps.capacity()),
            (
                self.row_scratch.as_ptr() as usize,
                self.row_scratch.capacity(),
            ),
        ];
        if let Some(ref pool) = self.pool
            && let Ok(state) = pool.shared.state.lock()
        {
            for slot in &state.slots {
                out.push((slot.output.as_ptr() as usize, slot.output.capacity()));
            }
        }
        out
    }

    fn ensure_pool_threads(&mut self, desired_threads: usize) -> usize {
        if !self.use_worker_pool || desired_threads <= 1 {
            return 1;
        }
        let max_workers = std::thread::available_parallelism()
            .map_or(2, std::num::NonZeroUsize::get)
            .clamp(1, MAX_SCALE_WORKERS + 1)
            .saturating_sub(1);
        if max_workers == 0 {
            return 1;
        }
        let pool = self
            .pool
            .get_or_insert_with(|| ScaleWorkerPool::new(max_workers));
        (pool.workers.len() + 1).min(desired_threads)
    }

    fn run_box_2x2_arc(&mut self, src: &Arc<Vec<u8>>, src_w: u32, src_h: u32, dst: &mut [u8]) {
        let src_w_us = src_w as usize;
        let src_h_us = src_h as usize;
        let dst_w_us = src_w_us / 2;
        let dst_h_us = src_h_us / 2;
        let dst_stride = dst_w_us * 4;
        let dst_len = dst_h_us * dst_stride;
        let dst = &mut dst[..dst_len];
        let desired = scale_stripe_threads(src_w_us * src_h_us, dst_h_us);
        let threads = self.ensure_pool_threads(desired);
        if threads <= 1 {
            box_downscale_2x2_rgba_single(src, src_w, src_h, dst);
            return;
        }
        let Some(ref pool) = self.pool else {
            box_downscale_2x2_rgba_single(src, src_w, src_h, dst);
            return;
        };
        let rows_per_stripe = dst_h_us.div_ceil(threads);
        let first_rows = rows_per_stripe.min(dst_h_us);
        let max_tasks = pool.workers.len().min(MAX_SCALE_WORKERS);
        let mut tasks: [Option<(usize, usize, ScaleStripeTask)>; MAX_SCALE_WORKERS] =
            [const { None }; MAX_SCALE_WORKERS];
        let mut task_count = 0usize;
        let mut y_start = first_rows;
        while y_start < dst_h_us && task_count < max_tasks {
            let y_count = (dst_h_us - y_start).min(rows_per_stripe);
            let byte_start = y_start * dst_stride;
            let byte_len = y_count * dst_stride;
            tasks[task_count] = Some((
                byte_start,
                byte_len,
                ScaleStripeTask::Box2x2 {
                    src: Arc::clone(src),
                    src_w: src_w_us,
                    src_h: src_h_us,
                    y_start,
                    y_count,
                },
            ));
            task_count += 1;
            y_start += y_count;
        }
        let first_bytes = first_rows * dst_stride;
        pool.run_batch(&mut tasks, task_count, dst, |dst_all| {
            box_downscale_2x2_stripe(src, src_w_us, src_h_us, &mut dst_all[..first_bytes], 0);
        });
    }

    /// Applies iterated 2x box halving along any axis downscaling by `> 2x` into internal
    /// `Arc<Vec<u8>>` ping-pong scratch buffers and returns `(cur_w, cur_h, active_buf)`
    /// (`0 = src`, `1 = half_a`, `2 = half_b`).
    fn box_prefilter_rgba_arc(
        &mut self,
        src: &Arc<Vec<u8>>,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> (u32, u32, u8) {
        let mut cur_w = src_w;
        let mut cur_h = src_h;
        let mut active_buf: u8 = 0;

        while cur_w > dst_w.saturating_mul(2) || cur_h > dst_h.saturating_mul(2) {
            let halve_w = cur_w > dst_w.saturating_mul(2);
            let halve_h = cur_h > dst_h.saturating_mul(2);
            let next_w = if halve_w { cur_w / 2 } else { cur_w };
            let next_h = if halve_h { cur_h / 2 } else { cur_h };
            let next_len = (next_w as usize) * (next_h as usize) * 4;
            let src_len_cur = (cur_w as usize) * (cur_h as usize) * 4;

            let next_buf = if active_buf == 1 { 2u8 } else { 1u8 };
            if halve_w && halve_h {
                let src_arc = match active_buf {
                    0 => Arc::clone(src),
                    1 => Arc::clone(&self.half_a),
                    _ => Arc::clone(&self.half_b),
                };
                let mut dst_vec = if next_buf == 1 {
                    std::mem::take(Arc::make_mut(&mut self.half_a))
                } else {
                    std::mem::take(Arc::make_mut(&mut self.half_b))
                };
                if dst_vec.len() < next_len {
                    dst_vec.resize(next_len, 0);
                }
                self.run_box_2x2_arc(&src_arc, cur_w, cur_h, &mut dst_vec[..next_len]);
                drop(src_arc);
                if next_buf == 1 {
                    *Arc::make_mut(&mut self.half_a) = dst_vec;
                } else {
                    *Arc::make_mut(&mut self.half_b) = dst_vec;
                }
            } else {
                let (src_slice, dst_slice): (&[u8], &mut [u8]) = match active_buf {
                    0 => {
                        let a = Arc::make_mut(&mut self.half_a);
                        if a.len() < next_len {
                            a.resize(next_len, 0);
                        }
                        (&src[..src_len_cur], &mut a[..next_len])
                    }
                    1 => {
                        let b = Arc::make_mut(&mut self.half_b);
                        if b.len() < next_len {
                            b.resize(next_len, 0);
                        }
                        (&self.half_a[..src_len_cur], &mut b[..next_len])
                    }
                    _ => {
                        let a = Arc::make_mut(&mut self.half_a);
                        if a.len() < next_len {
                            a.resize(next_len, 0);
                        }
                        (&self.half_b[..src_len_cur], &mut a[..next_len])
                    }
                };
                if halve_w {
                    box_downscale_2x1_rgba(src_slice, cur_w, cur_h, dst_slice);
                } else {
                    box_downscale_1x2_rgba(src_slice, cur_w, cur_h, dst_slice);
                }
            }
            cur_w = next_w;
            cur_h = next_h;
            active_buf = next_buf;
        }
        (cur_w, cur_h, active_buf)
    }

    /// Scales tightly packed RGBA8 pixels stored in an `Arc<Vec<u8>>` into `dst` at `(dst_w, dst_h)`
    /// with opaque alpha (`0xFF`), zero source-buffer copies on parallel stripes, and zero
    /// steady-state heap allocations or OS thread creation.
    #[allow(clippy::too_many_lines)]
    pub fn scale_rgba_opaque_arc_into(
        &mut self,
        src: &Arc<Vec<u8>>,
        src_w: u32,
        src_h: u32,
        dst: &mut [u8],
        dst_w: u32,
        dst_h: u32,
    ) {
        let Some(src_len) = (src_w as usize)
            .checked_mul(src_h as usize)
            .and_then(|p| p.checked_mul(4))
        else {
            return;
        };
        let Some(dst_len) = (dst_w as usize)
            .checked_mul(dst_h as usize)
            .and_then(|p| p.checked_mul(4))
        else {
            return;
        };
        if src_len == 0 || dst_len == 0 || src.len() < src_len || dst.len() < dst_len {
            return;
        }
        let dst = &mut dst[..dst_len];

        if src_w == dst_w && src_h == dst_h {
            dst.copy_from_slice(&src[..src_len]);
            force_rgba_opaque_in_place(dst);
            return;
        }
        if src_w == dst_w.saturating_mul(2) && src_h == dst_h.saturating_mul(2) {
            self.run_box_2x2_arc(src, src_w, src_h, dst);
            return;
        }

        let (cur_w, cur_h, active_buf) =
            self.box_prefilter_rgba_arc(src, src_w, src_h, dst_w, dst_h);
        let cur_len = (cur_w as usize) * (cur_h as usize) * 4;
        let cur_arc = match active_buf {
            0 => Arc::clone(src),
            1 => Arc::clone(&self.half_a),
            _ => Arc::clone(&self.half_b),
        };

        if cur_w == dst_w && cur_h == dst_h {
            dst.copy_from_slice(&cur_arc[..cur_len]);
            force_rgba_opaque_in_place(dst);
            return;
        }
        if cur_w == dst_w.saturating_mul(2) && cur_h == dst_h.saturating_mul(2) {
            self.run_box_2x2_arc(&cur_arc, cur_w, cur_h, dst);
            return;
        }

        if self.cached_dims != (cur_w, cur_h, dst_w, dst_h) {
            build_bilinear_taps(cur_w, dst_w, Arc::make_mut(&mut self.x_taps));
            build_bilinear_taps(cur_h, dst_h, Arc::make_mut(&mut self.y_taps));
            self.cached_dims = (cur_w, cur_h, dst_w, dst_h);
        }

        let dst_w_us = dst_w as usize;
        let dst_h_us = dst_h as usize;
        let cur_w_us = cur_w as usize;
        let work_pixels = (cur_w_us * cur_h as usize).max(dst_w_us * dst_h_us);
        let desired = scale_stripe_threads(work_pixels, dst_h_us);
        let threads = self.ensure_pool_threads(desired);
        let row_buf_len = dst_w_us * 6;
        if self.row_scratch.len() < row_buf_len {
            self.row_scratch.resize(row_buf_len, 0);
        }

        if threads <= 1 {
            bilinear_scale_rgba_stripe(
                &cur_arc[..cur_len],
                cur_w_us,
                &self.x_taps,
                &self.y_taps,
                dst,
                &mut self.row_scratch[..row_buf_len],
            );
            return;
        }

        let Some(ref pool) = self.pool else {
            bilinear_scale_rgba_stripe(
                &cur_arc[..cur_len],
                cur_w_us,
                &self.x_taps,
                &self.y_taps,
                dst,
                &mut self.row_scratch[..row_buf_len],
            );
            return;
        };

        let dst_stride = dst_w_us * 4;
        let rows_per_stripe = dst_h_us.div_ceil(threads);
        let first_rows = rows_per_stripe.min(dst_h_us);
        let max_tasks = pool.workers.len().min(MAX_SCALE_WORKERS);
        let mut tasks: [Option<(usize, usize, ScaleStripeTask)>; MAX_SCALE_WORKERS] =
            [const { None }; MAX_SCALE_WORKERS];
        let mut task_count = 0usize;
        let mut y_start = first_rows;
        while y_start < dst_h_us && task_count < max_tasks {
            let y_count = (dst_h_us - y_start).min(rows_per_stripe);
            tasks[task_count] = Some((
                y_start * dst_stride,
                y_count * dst_stride,
                ScaleStripeTask::Bilinear {
                    src: Arc::clone(&cur_arc),
                    src_w: cur_w_us,
                    x_taps: Arc::clone(&self.x_taps),
                    y_taps: Arc::clone(&self.y_taps),
                    y_start,
                    y_count,
                },
            ));
            task_count += 1;
            y_start += y_count;
        }
        let first_bytes = first_rows * dst_stride;
        let x_taps = &self.x_taps;
        let y_taps = &self.y_taps;
        let local_row_buf = &mut self.row_scratch[..row_buf_len];
        pool.run_batch(&mut tasks, task_count, dst, |dst_all| {
            bilinear_scale_rgba_stripe(
                &cur_arc[..cur_len],
                cur_w_us,
                x_taps,
                &y_taps[..first_rows],
                &mut dst_all[..first_bytes],
                local_row_buf,
            );
        });
    }

    /// Scales tightly packed RGBA8 pixels from `(src_w, src_h)` into `dst` at `(dst_w, dst_h)`
    /// with opaque alpha (`0xFF`), using iterated 2x box halving for `>2x` downscales and
    /// row-cached 16-bit fixed-point separable bilinear filtering for mild downscales & upscales.
    pub fn scale_rgba_opaque_into(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        dst: &mut [u8],
        dst_w: u32,
        dst_h: u32,
    ) {
        let Some(src_len) = (src_w as usize)
            .checked_mul(src_h as usize)
            .and_then(|p| p.checked_mul(4))
        else {
            return;
        };
        let Some(dst_len) = (dst_w as usize)
            .checked_mul(dst_h as usize)
            .and_then(|p| p.checked_mul(4))
        else {
            return;
        };
        if src_len == 0 || dst_len == 0 || src.len() < src_len || dst.len() < dst_len {
            return;
        }
        if src_w == dst_w && src_h == dst_h {
            let dst = &mut dst[..dst_len];
            dst.copy_from_slice(&src[..src_len]);
            force_rgba_opaque_in_place(dst);
            return;
        }
        let buf = Arc::make_mut(&mut self.src_scratch);
        if buf.len() != src_len {
            buf.resize(src_len, 0);
        }
        buf.copy_from_slice(&src[..src_len]);
        let src_arc = Arc::clone(&self.src_scratch);
        self.scale_rgba_opaque_arc_into(&src_arc, src_w, src_h, dst, dst_w, dst_h);
    }
}

/// Convenience wrapper scaling RGBA8 pixels from `(src_w, src_h)` into opaque RGBA8 `dst` at
/// `(dst_w, dst_h)` without persisting a scratch struct across calls.
pub fn scale_rgba_opaque_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
) {
    let mut scratch = RgbaScaleScratch::single_threaded();
    scratch.scale_rgba_opaque_into(src, src_w, src_h, dst, dst_w, dst_h);
}

/// Reads `surface` into an `rgba_pool` RGBA8 buffer sized for `scale_target` (or source dims),
/// trying hardware GPU scaling (`FrameSurface::read_rgba_scaled_into`) first whenever no
/// source-resolution hybrid ROI tile overlay is active, and otherwise falling back to full-res
/// readback + fast fixed-point CPU scaling off the UI thread.
/// Lazily refreshes `compositor_rgba_scratch` from `comp_bgra` and rescales `p` during static
/// desktop idle periods — including transitions from macOS GPU desktop `IOSurface` presentation
/// to `CpuScaled` and any subsequent CPU window resizes.
#[allow(clippy::too_many_arguments)]
fn refresh_idle_presented_pixels(
    p: &mut PresentedPixels,
    pres_now: Option<UspViewerPresentation>,
    target_px_now: Option<(u32, u32)>,
    comp_bgra: Option<&[u8]>,
    compositor_rgba_scratch: &mut Arc<Vec<u8>>,
    compositor_rgba_dims: &mut (u32, u32),
    rgba_pool: &mut RgbaFramePool,
    video_src_rgba_scratch: &mut Arc<Vec<u8>>,
    scale_scratch: &mut RgbaScaleScratch,
    last_gpu_zero_copy: &mut bool,
    last_gpu_cas_active: &mut bool,
) -> bool {
    let expected = (p.width as usize)
        .saturating_mul(p.height as usize)
        .saturating_mul(4);
    if p.from_desktop_compositor {
        let transitioning_gpu_to_cpu = p.gpu_surface.is_some()
            && matches!(pres_now, Some(UspViewerPresentation::CpuScaled { .. }));
        if p.gpu_surface.is_none() || transitioning_gpu_to_cpu {
            // Repopulate full-resolution lossless RGBA scratch lazily if invalidated by the fast
            // GPU BGRA upload path, preserving lossless resize quality across any number of
            // subsequent CPU window resizes.
            if (*compositor_rgba_dims != (p.width, p.height)
                || compositor_rgba_scratch.len() != expected)
                && expected > 0
                && let Some(fb) = comp_bgra
                && fb.len() == expected
            {
                let scratch = Arc::make_mut(compositor_rgba_scratch);
                if scratch.len() != expected {
                    scratch.resize(expected, 0);
                }
                bgra_to_rgba_opaque_into(fb, scratch);
                *compositor_rgba_dims = (p.width, p.height);
            }
            if *compositor_rgba_dims == (p.width, p.height)
                && compositor_rgba_scratch.len() == expected
                && expected > 0
            {
                let desired = resolve_viewer_scale_target(p.width, p.height, target_px_now)
                    .unwrap_or((p.width, p.height));
                if transitioning_gpu_to_cpu || desired != (p.rgba_width, p.rgba_height) {
                    let dst_len = (desired.0 as usize)
                        .saturating_mul(desired.1 as usize)
                        .saturating_mul(4);
                    let rescaled = if desired == (p.width, p.height) {
                        rgba_pool
                            .fill_frame(dst_len, |dst| -> Result<(), ()> {
                                dst.copy_from_slice(compositor_rgba_scratch);
                                Ok(())
                            })
                            .ok()
                    } else {
                        rgba_pool
                            .fill_frame(dst_len, |dst| -> Result<(), ()> {
                                scale_scratch.scale_rgba_opaque_arc_into(
                                    compositor_rgba_scratch,
                                    p.width,
                                    p.height,
                                    dst,
                                    desired.0,
                                    desired.1,
                                );
                                Ok(())
                            })
                            .ok()
                    };
                    if let Some(new_rgba) = rescaled {
                        p.rgba = new_rgba;
                        p.rgba_width = desired.0;
                        p.rgba_height = desired.1;
                        p.gpu_surface = None;
                        *last_gpu_zero_copy = false;
                        *last_gpu_cas_active = false;
                        return true;
                    }
                }
                return false;
            }
        }
    }

    if let Some(surf) = p.gpu_surface.as_ref()
        && matches!(pres_now, Some(UspViewerPresentation::CpuScaled { .. }))
    {
        // Viewer transitioned to explicit CPU presentation (e.g. macOS portrait card, slide
        // animation, or native CALayer unavailable/failed) while the remote screen is static:
        // read back & scale off the UI thread once.
        let scale_target = resolve_viewer_scale_target(p.width, p.height, target_px_now);
        let (buf_opt, rw, rh) = read_surface_rgba_for_viewer(
            &**surf,
            p.width,
            p.height,
            scale_target,
            None,
            None,
            rgba_pool,
            video_src_rgba_scratch,
            scale_scratch,
        );
        if let Some(new_rgba) = buf_opt {
            p.rgba = new_rgba;
            p.rgba_width = rw;
            p.rgba_height = rh;
            p.gpu_surface = None;
            *last_gpu_zero_copy = false;
            *last_gpu_cas_active = false;
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn read_surface_rgba_for_viewer(
    surface: &dyn unbezel_stream_hw::FrameSurface,
    src_w: u32,
    src_h: u32,
    scale_target: Option<(u32, u32)>,
    sharp_overlay: Option<&[u8]>,
    roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    rgba_pool: &mut RgbaFramePool,
    src_scratch: &mut Arc<Vec<u8>>,
    scale_scratch: &mut RgbaScaleScratch,
) -> (Option<Arc<[u8]>>, u32, u32) {
    let src_expected = (src_w as usize)
        .saturating_mul(src_h as usize)
        .saturating_mul(4);
    if src_expected == 0 {
        return (None, 0, 0);
    }
    if let Some((dst_w, dst_h)) = scale_target {
        let dst_len = (dst_w as usize)
            .saturating_mul(dst_h as usize)
            .saturating_mul(4);
        if dst_len > 0 {
            let buf = rgba_pool
                .fill_frame(dst_len, |dst| -> HwResult<()> {
                    if roi_mask_info.is_none()
                        && matches!(surface.read_rgba_scaled_into(dst_w, dst_h, dst), Ok(true))
                    {
                        if !surface.read_rgba_scaled_guarantees_opaque() {
                            force_rgba_opaque_in_place(dst);
                        }
                        return Ok(());
                    }
                    {
                        let scratch = Arc::make_mut(src_scratch);
                        if scratch.len() != src_expected {
                            scratch.resize(src_expected, 0);
                        }
                        surface.read_rgba_into(scratch)?;
                        if let (Some(sharp), Some((mask, cols, rows, ts))) =
                            (sharp_overlay, roi_mask_info)
                        {
                            overlay_sharp_tiles_into_rgba(
                                scratch, sharp, src_w, src_h, mask, cols, rows, ts,
                            );
                        }
                    }
                    scale_scratch.scale_rgba_opaque_arc_into(
                        src_scratch,
                        src_w,
                        src_h,
                        dst,
                        dst_w,
                        dst_h,
                    );
                    Ok(())
                })
                .ok();
            return (buf, dst_w, dst_h);
        }
    }
    let buf = rgba_pool
        .fill_frame(src_expected, |dst| -> HwResult<()> {
            surface.read_rgba_into(dst)?;
            if let (Some(sharp), Some((mask, cols, rows, ts))) = (sharp_overlay, roi_mask_info) {
                overlay_sharp_tiles_into_rgba(dst, sharp, src_w, src_h, mask, cols, rows, ts);
            }
            Ok(())
        })
        .ok();
    (buf, src_w, src_h)
}

/// Allocates a single `Arc<[u8]>` (no intermediate `Vec<u8>` copy) and converts BGRA8 into
/// opaque RGBA8 in one parallelized pass.
pub fn convert_bgra_to_rgba_opaque_arc(bgra: &[u8]) -> Arc<[u8]> {
    let usable_bytes = bgra.len() & !3;
    let mut arc: Arc<[u8]> = std::iter::repeat_n(0u8, usable_bytes).collect();
    if let Some(dst) = Arc::get_mut(&mut arc) {
        bgra_to_rgba_opaque_into(&bgra[..usable_bytes], dst);
    }
    arc
}

/// Bounded ring of reusable `Arc<[u8]>` RGBA8 frame buffers on the USP receiver worker thread.
///
/// Once downstream consumers (backend + CPUI `Bitmap`) advance to a newer frame and drop their
/// reference, `Arc::get_mut` reclaims the slot with zero heap allocations and zero OS page faults.
struct RgbaFramePool {
    slots: Vec<Arc<[u8]>>,
    next_evict: usize,
    byte_len: usize,
}

impl RgbaFramePool {
    const MAX_SLOTS: usize = 4;

    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            next_evict: 0,
            byte_len: 0,
        }
    }

    /// Acquires a uniquely owned `&mut [u8]` slice backed by an `Arc<[u8]>` of `byte_len` bytes,
    /// fills it via `fill`, and returns the populated `Arc<[u8]>` ready for zero-copy handoff.
    fn fill_frame<E>(
        &mut self,
        byte_len: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Result<Arc<[u8]>, E> {
        if self.byte_len != byte_len {
            self.slots.clear();
            self.next_evict = 0;
            self.byte_len = byte_len;
        }

        // Fast path: reuse an idle pool slot whose refcount has dropped back to 1.
        for slot in &mut self.slots {
            if let Some(dst) = Arc::get_mut(slot) {
                fill(dst)?;
                return Ok(Arc::clone(slot));
            }
        }

        // Cold path: single direct `Arc<[u8]>` allocation (no Vec->Arc copy).
        let mut fresh: Arc<[u8]> = std::iter::repeat_n(0u8, byte_len).collect();
        let dst = Arc::get_mut(&mut fresh).expect("fresh Arc<[u8]> must be uniquely owned");
        fill(dst)?;
        let out = Arc::clone(&fresh);
        if self.slots.len() < Self::MAX_SLOTS {
            self.slots.push(fresh);
        } else {
            let idx = self.next_evict % Self::MAX_SLOTS;
            self.slots[idx] = fresh;
            self.next_evict = (idx + 1) % Self::MAX_SLOTS;
        }
        Ok(out)
    }
}

/// Output produced by preparing a single video/desktop surface for viewer presentation.
struct SurfacePresentOutput {
    rgba: Option<Arc<[u8]>>,
    gpu_surface: Option<Arc<dyn unbezel_stream_hw::FrameSurface>>,
    rgba_width: u32,
    rgba_height: u32,
    used_cas: bool,
}

struct PreparedVisualFrame {
    frame_id: u32,
    width: u32,
    height: u32,
    rgba_width: u32,
    rgba_height: u32,
    decode_us: u64,
    rgba: Option<Arc<[u8]>>,
    gpu_surface: Option<Arc<dyn unbezel_stream_hw::FrameSurface>>,
}

/// Retain only the shared pixel buffer / GPU surface and its identity for idle DPI/resize changes.
struct PresentedPixels {
    revision: u64,
    frame_id: u32,
    width: u32,
    height: u32,
    rgba_width: u32,
    rgba_height: u32,
    rgba: Arc<[u8]>,
    gpu_surface: Option<Arc<dyn unbezel_stream_hw::FrameSurface>>,
    from_desktop_compositor: bool,
}

struct ReceiverWorkerArgs {
    request_id: u64,
    session_id: u64,
    target: Option<DeviceId>,
    mode: StreamMode,
    codec_label: String,
    chroma: ChromaFormat,
    transport_kind: TransportKind,
    logical_width: u32,
    logical_height: u32,
    display_index: u32,
    logical_origin_x: f32,
    logical_origin_y: f32,
    target_fps: u32,
    audio_enabled: bool,
    audio_muted: Arc<AtomicBool>,
    audio_sink: Option<Box<dyn AudioRenderSink>>,
    receiver: UspReceiver,
    rtt_us: Arc<AtomicU64>,
    offer_started_at: Instant,
    accept_received_at: Instant,
    offer_to_accept_ms: u64,
    receiver_decoder_setup_ms: u64,
    decoder_cache_slot: Option<(DecoderCacheKey, ReceiverDecoderCache)>,
    /// Optional per-worker packed viewer target pixel override (used in isolated unit tests;
    /// `None` reads the per-session slot first and falls back to the process-level
    /// `USP_VIEWER_PRESENTATION` atomic).
    target_px_override: Option<Arc<AtomicU64>>,
    finished: Arc<AtomicBool>,
    diag: Arc<UspDiagnosticsRegistry>,
    log_store: Option<Arc<UnbezelLogStore>>,
    stop: Arc<WorkerStop>,
    active_workers: Arc<AtomicUsize>,
    notify_tx: mpsc::UnboundedSender<HubNotification>,
}

#[allow(clippy::too_many_lines)]
fn spawn_receiver_worker(args: ReceiverWorkerArgs) -> Result<JoinHandle<()>, String> {
    args.active_workers.fetch_add(1, Ordering::AcqRel);
    let active_workers = Arc::clone(&args.active_workers);
    let session_id = args.session_id;
    let session_presentation = get_or_create_session_presentation_slot(session_id);
    std::thread::Builder::new()
        .name(format!("unbezel-usp-rx-{session_id}"))
        .spawn(move || {
            let _guard = WorkerCountGuard(active_workers);
            let _done = FinishFlagGuard(args.finished);
            let mut receiver = args.receiver;
            let mut audio_sink = args.audio_sink;
            let mode_label = stream_mode_label(args.mode).to_owned();
            let codec_label = args.codec_label.clone();
            let relay_active = args.transport_kind == TransportKind::EncryptedRelay;
            let quic_fallback = args.transport_kind == TransportKind::QuicDatagram;
            let target_fps = f32::from(args.target_fps.clamp(1, 240) as u16);
            let peer_label = args
                .target
                .as_ref()
                .map_or_else(|| "local-loopback".to_owned(), |d| d.as_str().to_owned());

            let mut rgba_pool = RgbaFramePool::new();
            #[cfg(target_os = "macos")]
            let mut metal_presenter: Option<unbezel_stream_hw::MacMetalSurfacePresenter> = None;
            #[cfg(target_os = "macos")]
            let mut metal_init_attempted = false;
            #[cfg(target_os = "macos")]
            let display_link_vblank = if relay_active {
                None
            } else {
                unbezel_stream_hw::MacDisplayLinkVblank::new().ok()
            };
            let mut window_start = Instant::now();
            let mut window_frames = 0u32;
            let mut last_rx_bytes = 0u64;
            let mut last_telemetry_at = Instant::now();
            let mut last_history_at = Instant::now();
            let mut last_visual_frame_at: Option<Instant> = None;
            let mut smoothed_fps = 0.0f32;
            let mut smoothed_kbps = 0u32;
            let mut last_frame_prep_us = 0u64;
            let mut visual_keyframes = 0_u64;
            let mut visual_frames = 0_u64;
            let mut last_decode_us = 0u64;
            let mut last_frame_interval_us = 0u64;
            let mut startup_first_frame_ms = 0u64;
            let mut first_frame_logged = false;
            let mut last_gpu_zero_copy = false;
            let mut last_gpu_cas_active = false;
            let mut audio_frames_rx = 0u64;
            let mut audio_plc_frames = 0u64;
            let mut last_muted = false;
            let mut consecutive_recv_errors = 0u32;
            let mut stop_reason: Option<String> = None;
            let mut recent_active_rx_frames = 0u32;
            let mut last_visual_from_desktop = false;
            let mut consec_slow_prep = 0u32;
            let mut consec_slow_decode = 0u32;

            let build_telemetry = |rx: &UspReceiver,
                                   visual_events: u64,
                                   visual_keyframes: u64,
                                   fps: f32,
                                   kbps: u32,
                                   frame_prep_us: u64,
                                   decode_us: u64,
                                   frame_interval_us: u64,
                                   first_frame_ms: u64,
                                   aud_rx: u64,
                                   aud_plc: u64,
                                   gpu_zero_copy: bool,
                                   gpu_cas_active: bool|
             -> StreamTelemetrySnapshot {
                let stats = rx.stats();
                let rtt_us = if stats.transport.rtt.sample_count > 0 {
                    u64::from(stats.transport.rtt.p50_us)
                } else {
                    args.rtt_us.load(Ordering::Relaxed)
                };
                let rtt_p99_us = if stats.transport.rtt.sample_count > 0 {
                    u64::from(stats.transport.rtt.p99_us)
                } else {
                    rtt_us
                };
                let loss_pct = ((stats.cc.loss_rate * 100.0) as f32).clamp(0.0, 100.0);
                let idle_ratio = (1.0 - (fps / target_fps).clamp(0.0, 1.0)).clamp(0.0, 1.0);
                StreamTelemetrySnapshot {
                    session_id,
                    fps,
                    bitrate_kbps: kbps,
                    rtt_us,
                    loss_pct,
                    fec_recovered: stats.reassembler.frames_fec_recovered,
                    idle_ratio,
                    mode_label: mode_label.clone(),
                    frame_prep_us,
                    quic_fallback,
                    audio_active: args.audio_enabled,
                    audio_frames_rx: aud_rx,
                    audio_plc_frames: aud_plc,
                    relay_active,
                    gpu_zero_copy,
                    gpu_cas_active,
                    decode_us,
                    frame_interval_us,
                    rtt_p99_us,
                    visual_events,
                    visual_keyframes,
                    frames_completed: stats.frames_completed,
                    frames_dropped: stats.reassembler.frames_evicted_incomplete,
                    codec_label: codec_label.clone(),
                    startup_offer_to_accept_ms: args.offer_to_accept_ms,
                    startup_first_frame_ms: first_frame_ms,
                    presented_width: 0,
                    presented_height: 0,
                    rx_bytes: stats.transport.rx_bytes,
                    tx_bytes: stats.transport.tx_bytes,
                }
            };

            let mut last_pixels: Option<PresentedPixels> = None;
            let mut compositor_rgba_scratch: Arc<Vec<u8>> = Arc::new(Vec::new());
            let mut compositor_rgba_dims: (u32, u32) = (0, 0);
            let mut compositor_rgba_gen: u64 = u64::MAX;
            let mut video_src_rgba_scratch: Arc<Vec<u8>> = Arc::new(Vec::new());
            let mut scale_scratch = RgbaScaleScratch::new();
            let target_px_override = args.target_px_override;
            let current_presentation = || -> Option<UspViewerPresentation> {
                if let Some(atom) = target_px_override.as_ref() {
                    return unpack_viewer_presentation(atom.load(Ordering::Acquire));
                }
                let session_packed = session_presentation.load(Ordering::Acquire);
                if session_packed != 0 {
                    return unpack_viewer_presentation(session_packed);
                }
                usp_viewer_presentation()
            };
            #[cfg(feature = "verify-stream")]
            let observer = crate::verify_stream::enabled()
                .then(|| std::cell::RefCell::new(crate::verify_stream::Observer::default()));
            let present = |rx: &UspReceiver,
                           pixels: &PresentedPixels,
                           mut telemetry: StreamTelemetrySnapshot| {
                let (logical_width, logical_height) = if rx.resolution_changes_applied() > 0 {
                    let scale = rx.source_scale_factor().max(0.5);
                    (
                        ((pixels.width as f32) / scale).round().max(1.0) as u32,
                        ((pixels.height as f32) / scale).round().max(1.0) as u32,
                    )
                } else {
                    (args.logical_width, args.logical_height)
                };
                if pixels.rgba.is_empty() {
                    telemetry.presented_width = 0;
                    telemetry.presented_height = 0;
                } else {
                    telemetry.presented_width = pixels.rgba_width;
                    telemetry.presented_height = pixels.rgba_height;
                }
                #[cfg(feature = "verify-stream")]
                if let Some(observer) = &observer {
                    observer.borrow_mut().frame(session_id, (pixels.width, pixels.height), pixels.rgba_width, &pixels.rgba, pixels.gpu_surface.as_deref());
                }
                args.notify_tx
                    .send(HubNotification::UspStreamFrame(UspDecodedFrame {
                        request_id: args.request_id,
                        session_id,
                        source: args.target.clone(),
                        frame_id: pixels.frame_id,
                        width: pixels.width,
                        height: pixels.height,
                        rgba_width: pixels.rgba_width,
                        rgba_height: pixels.rgba_height,
                        logical_width,
                        logical_height,
                        display_index: args.display_index,
                        logical_origin_x: args.logical_origin_x,
                        logical_origin_y: args.logical_origin_y,
                        rgba: Arc::clone(&pixels.rgba),
                        bgra: Arc::clone(&pixels.rgba),
                        gpu_surface: pixels.gpu_surface.clone(),
                        telemetry,
                    }))
                    .is_ok()
            };

            while !args.stop.stopped() {
                match receiver.poll_frame(Duration::from_millis(15)) {
                    Ok(Some(received)) => {
                        consecutive_recv_errors = 0;
                        if args.stop.stopped() {
                            break;
                        }
                        let prep_start = Instant::now();
                        let is_keyframe = matches!(&received, ReceivedFrame::Desktop {is_keyframe: true,..} | ReceivedFrame::Video {is_keyframe: true,..});
                        let mut visual_from_desktop = false;
                        let visual_frame = match received {
                            ReceivedFrame::Desktop { frame_id, .. } => {
                                visual_from_desktop = true;
                                let (cur_w, cur_h) = receiver.resolution();
                                let viewer_pres = current_presentation();
                                #[cfg(target_os = "macos")]
                                let (want_gpu_surface, scale_target) = resolve_receiver_presentation(
                                    viewer_pres,
                                    prefer_gpu_surface(),
                                    cur_w,
                                    cur_h,
                                );
                                #[cfg(not(target_os = "macos"))]
                                let (_, scale_target) =
                                    resolve_receiver_presentation(viewer_pres, false, cur_w, cur_h);
                                #[cfg(target_os = "macos")]
                                let mut desktop_gpu_surface: Option<
                                    Arc<dyn unbezel_stream_hw::FrameSurface>,
                                > = None;
                                #[cfg(not(target_os = "macos"))]
                                let desktop_gpu_surface: Option<
                                    Arc<dyn unbezel_stream_hw::FrameSurface>,
                                > = None;
                                #[cfg(target_os = "macos")]
                                if want_gpu_surface {
                                    if !metal_init_attempted {
                                        metal_init_attempted = true;
                                        metal_presenter =
                                            unbezel_stream_hw::MacMetalSurfacePresenter::new().ok();
                                    }
                                    if let Some(ref presenter) = metal_presenter
                                        && let Some(c) = receiver.compositor()
                                    {
                                        let fb = c.framebuffer();
                                        let expected = (cur_w as usize)
                                            .saturating_mul(cur_h as usize)
                                            .saturating_mul(4);
                                        if fb.len() == expected
                                            && expected > 0
                                            && let Ok(out_surf) =
                                                presenter.present_bgra_to_surface(fb, cur_w, cur_h)
                                        {
                                            // Keep lossless desktop/settle frames on the native
                                            // macOS CALayer instead of toggling back to CPU cpui
                                            // (eliminates G <-> C transparent flicker). Invalidate
                                            // cached RGBA dims so any later hybrid ROI video frame
                                            // refreshes `compositor_rgba_scratch` lazily.
                                            compositor_rgba_dims = (0, 0);
                                            compositor_rgba_gen = u64::MAX;
                                            desktop_gpu_surface = Some(Arc::new(out_surf));
                                        }
                                    }
                                }
                                // Set presentation telemetry explicitly for BOTH outcomes so a
                                // ring-exhaustion CPU fallback never leaves stale `gpu_zero_copy`.
                                last_gpu_zero_copy = desktop_gpu_surface.is_some();
                                last_gpu_cas_active = false;
                                let (rgba, rgba_w, rgba_h) = if desktop_gpu_surface.is_some() {
                                    (Some(Arc::from([])), 0, 0)
                                } else {
                                    receiver
                                        .compositor()
                                        .and_then(|c| {
                                            let fb = c.framebuffer();
                                            let expected = (cur_w as usize)
                                                .saturating_mul(cur_h as usize)
                                                .saturating_mul(4);
                                            if fb.len() != expected || expected == 0 {
                                                return None;
                                            }
                                            {
                                                let scratch =
                                                    Arc::make_mut(&mut compositor_rgba_scratch);
                                                if scratch.len() != expected {
                                                    scratch.resize(expected, 0);
                                                }
                                                bgra_to_rgba_opaque_into(fb, scratch);
                                            }
                                            compositor_rgba_dims = (cur_w, cur_h);
                                            compositor_rgba_gen = receiver.compositor_generation();
                                            if let Some((dst_w, dst_h)) = scale_target {
                                                let dst_len = (dst_w as usize)
                                                    .saturating_mul(dst_h as usize)
                                                    .saturating_mul(4);
                                                let buf = rgba_pool
                                                    .fill_frame(dst_len, |dst| -> Result<(), ()> {
                                                        scale_scratch.scale_rgba_opaque_arc_into(
                                                            &compositor_rgba_scratch,
                                                            cur_w,
                                                            cur_h,
                                                            dst,
                                                            dst_w,
                                                            dst_h,
                                                        );
                                                        Ok(())
                                                    })
                                                    .ok()?;
                                                Some((Some(buf), dst_w, dst_h))
                                            } else {
                                                let buf = rgba_pool
                                                    .fill_frame(expected, |dst| -> Result<(), ()> {
                                                        dst.copy_from_slice(
                                                            &compositor_rgba_scratch,
                                                        );
                                                        Ok(())
                                                    })
                                                    .ok()?;
                                                Some((Some(buf), cur_w, cur_h))
                                            }
                                        })
                                        .unwrap_or((None, cur_w, cur_h))
                                };
                                Some(PreparedVisualFrame {
                                    frame_id,
                                    width: cur_w,
                                    height: cur_h,
                                    rgba_width: rgba_w,
                                    rgba_height: rgba_h,
                                    decode_us: 0,
                                    rgba,
                                    gpu_surface: desktop_gpu_surface,
                                })
                            }
                            ReceivedFrame::Video {
                                frame_id, decoded, ..
                            } => {
                                let w = decoded.width;
                                let h = decoded.height;
                                let decode_latency_us = decoded.decode_latency_us;
                                let decode_done_ts_us = if decoded.decode_done_ts_us > 0 {
                                    decoded.decode_done_ts_us
                                } else {
                                    monotonic_now_us()
                                };
                                let expected =
                                    (w as usize).saturating_mul(h as usize).saturating_mul(4);
                                let viewer_pres = current_presentation();
                                #[cfg(target_os = "macos")]
                                let (want_gpu_surface, scale_target) = resolve_receiver_presentation(
                                    viewer_pres,
                                    prefer_gpu_surface(),
                                    w,
                                    h,
                                );
                                #[cfg(not(target_os = "macos"))]
                                let (_, scale_target) =
                                    resolve_receiver_presentation(viewer_pres, false, w, h);
                                // Prepare sharp 4:4:4 RGBA layer + R8UI tile mask when the sender
                                // announced partial video ROI regions alongside static UI.
                                let roi_mask_info = receiver.hybrid_roi_mask().filter(|_| {
                                    receiver.resolution() == (w, h)
                                        && receiver.compositor().is_some_and(|c| {
                                            c.framebuffer().len() == expected && expected > 0
                                        })
                                });
                                let comp_gen = receiver.compositor_generation();
                                if roi_mask_info.is_some()
                                    && (compositor_rgba_dims != (w, h)
                                        || compositor_rgba_gen != comp_gen)
                                    && let Some(c) = receiver.compositor()
                                {
                                    let scratch = Arc::make_mut(&mut compositor_rgba_scratch);
                                    if scratch.len() != expected {
                                        scratch.resize(expected, 0);
                                    }
                                    bgra_to_rgba_opaque_into(c.framebuffer(), scratch);
                                    compositor_rgba_dims = (w, h);
                                    compositor_rgba_gen = comp_gen;
                                }
                                let sharp_overlay = roi_mask_info
                                    .is_some()
                                    .then_some(compositor_rgba_scratch.as_slice());

                                let out = if expected == 0 {
                                    SurfacePresentOutput {
                                        rgba: None,
                                        gpu_surface: None,
                                        rgba_width: 0,
                                        rgba_height: 0,
                                        used_cas: false,
                                    }
                                } else if let Some(cpu) =
                                    decoded.surface.as_any().downcast_ref::<CpuFrameSurface>()
                                {
                                    let src = cpu.bgra_pixels();
                                    if src.len() == expected {
                                        if let Some((dst_w, dst_h)) = scale_target {
                                            {
                                                let scratch =
                                                    Arc::make_mut(&mut video_src_rgba_scratch);
                                                if scratch.len() != expected {
                                                    scratch.resize(expected, 0);
                                                }
                                                bgra_to_rgba_opaque_into(src, scratch);
                                                if let (
                                                    Some(sharp),
                                                    Some((mask, cols, rows, ts)),
                                                ) = (sharp_overlay, roi_mask_info)
                                                {
                                                    overlay_sharp_tiles_into_rgba(
                                                        scratch, sharp, w, h, mask, cols, rows, ts,
                                                    );
                                                }
                                            }
                                            let dst_len = (dst_w as usize)
                                                .saturating_mul(dst_h as usize)
                                                .saturating_mul(4);
                                            let buf = rgba_pool
                                                .fill_frame(dst_len, |dst| -> Result<(), ()> {
                                                    scale_scratch.scale_rgba_opaque_arc_into(
                                                        &video_src_rgba_scratch,
                                                        w,
                                                        h,
                                                        dst,
                                                        dst_w,
                                                        dst_h,
                                                    );
                                                    Ok(())
                                                })
                                                .ok();
                                            SurfacePresentOutput {
                                                rgba: buf,
                                                gpu_surface: None,
                                                rgba_width: dst_w,
                                                rgba_height: dst_h,
                                                used_cas: false,
                                            }
                                        } else {
                                            let buf = rgba_pool
                                                .fill_frame(expected, |dst| -> Result<(), ()> {
                                                    bgra_to_rgba_opaque_into(src, dst);
                                                    if let (
                                                        Some(sharp),
                                                        Some((mask, cols, rows, ts)),
                                                    ) = (sharp_overlay, roi_mask_info)
                                                    {
                                                        overlay_sharp_tiles_into_rgba(
                                                            dst, sharp, w, h, mask, cols, rows, ts,
                                                        );
                                                    }
                                                    Ok(())
                                                })
                                                .ok();
                                            SurfacePresentOutput {
                                                rgba: buf,
                                                gpu_surface: None,
                                                rgba_width: w,
                                                rgba_height: h,
                                                used_cas: false,
                                            }
                                        }
                                    } else {
                                        SurfacePresentOutput {
                                            rgba: None,
                                            gpu_surface: None,
                                            rgba_width: 0,
                                            rgba_height: 0,
                                            used_cas: false,
                                        }
                                    }
                                } else {
                                    // Hardware surface (macOS VideoToolbox IOSurface / Windows D3D11):
                                    // On macOS, run single-pass zero-copy Metal YUV->RGB (with hardware
                                    // bilinear 4:2:0 chroma upsampling + smart CAS + optional R8UI
                                    // hybrid ROI mask). When the desktop viewer opts into zero-copy
                                    // GPU surfaces, output straight to a triple-buffered sRGB BGRA8
                                    // `IOSurface` (0 bytes read back to CPU!).
                                    let is_gpu = decoded.surface.is_zero_copy_gpu();
                                    last_gpu_zero_copy = is_gpu;
                                    let presented = {
                                        #[cfg(target_os = "macos")]
                                        {
                                            let mut cas = false;
                                            if is_gpu && !metal_init_attempted {
                                                metal_init_attempted = true;
                                                metal_presenter =
                                                    unbezel_stream_hw::MacMetalSurfacePresenter::new().ok();
                                            }
                                            // Disable CAS on native 4:4:4 (already razor-sharp text;
                                            // avoids haloing), and use tasteful 0.18 CAS on 4:2:0.
                                            let cas_sharpness =
                                                if args.chroma == ChromaFormat::Yuv444 {
                                                    0.0
                                                } else {
                                                    0.18
                                                };
                                            if is_gpu
                                                && let Some(ref presenter) = metal_presenter
                                            {
                                                if want_gpu_surface
                                                    && let Ok((out_surf, timing)) = presenter
                                                        .compose_hybrid_cas_to_surface(
                                                            &*decoded.surface,
                                                            sharp_overlay,
                                                            roi_mask_info,
                                                            cas_sharpness,
                                                        )
                                                {
                                                    cas = timing.cas_applied;
                                                    let surf: Arc<
                                                        dyn unbezel_stream_hw::FrameSurface,
                                                    > = Arc::new(out_surf);
                                                    SurfacePresentOutput {
                                                        rgba: Some(Arc::from([])),
                                                        gpu_surface: Some(surf),
                                                        rgba_width: 0,
                                                        rgba_height: 0,
                                                        used_cas: cas,
                                                    }
                                                } else if let Some((dst_w, dst_h)) = scale_target {
                                                    let gpu_res = {
                                                        let scratch = Arc::make_mut(
                                                            &mut video_src_rgba_scratch,
                                                        );
                                                        if scratch.len() != expected {
                                                            scratch.resize(expected, 0);
                                                        }
                                                        presenter.compose_hybrid_cas(
                                                            &*decoded.surface,
                                                            sharp_overlay,
                                                            roi_mask_info,
                                                            cas_sharpness,
                                                            Some(scratch),
                                                        )
                                                    };
                                                    if let Ok(timing) = gpu_res {
                                                        cas = timing.cas_applied;
                                                        let dst_len = (dst_w as usize)
                                                            .saturating_mul(dst_h as usize)
                                                            .saturating_mul(4);
                                                        let buf = rgba_pool
                                                            .fill_frame(dst_len, |dst| -> Result<(), ()> {
                                                                scale_scratch
                                                                    .scale_rgba_opaque_arc_into(
                                                                        &video_src_rgba_scratch,
                                                                        w,
                                                                        h,
                                                                        dst,
                                                                        dst_w,
                                                                        dst_h,
                                                                    );
                                                                Ok(())
                                                            })
                                                            .ok();
                                                        SurfacePresentOutput {
                                                            rgba: buf,
                                                            gpu_surface: None,
                                                            rgba_width: dst_w,
                                                            rgba_height: dst_h,
                                                            used_cas: cas,
                                                        }
                                                    } else {
                                                        let (buf_opt, rw, rh) =
                                                            read_surface_rgba_for_viewer(
                                                                &*decoded.surface,
                                                                w,
                                                                h,
                                                                scale_target,
                                                                sharp_overlay,
                                                                roi_mask_info,
                                                                &mut rgba_pool,
                                                                &mut video_src_rgba_scratch,
                                                                &mut scale_scratch,
                                                            );
                                                        SurfacePresentOutput {
                                                            rgba: buf_opt,
                                                            gpu_surface: None,
                                                            rgba_width: rw,
                                                            rgba_height: rh,
                                                            used_cas: cas,
                                                        }
                                                    }
                                                } else {
                                                    let gpu_res =
                                                        rgba_pool.fill_frame(expected, |dst| {
                                                            presenter
                                                                .compose_hybrid_cas(
                                                                    &*decoded.surface,
                                                                    sharp_overlay,
                                                                    roi_mask_info,
                                                                    cas_sharpness,
                                                                    Some(dst),
                                                                )
                                                                .map(|timing| {
                                                                    cas = timing.cas_applied;
                                                                })
                                                        });
                                                    let (buf_opt, rw, rh) = match gpu_res {
                                                        Ok(buf) => (Some(buf), w, h),
                                                        Err(_) => read_surface_rgba_for_viewer(
                                                            &*decoded.surface,
                                                            w,
                                                            h,
                                                            None,
                                                            sharp_overlay,
                                                            roi_mask_info,
                                                            &mut rgba_pool,
                                                            &mut video_src_rgba_scratch,
                                                            &mut scale_scratch,
                                                        ),
                                                    };
                                                    SurfacePresentOutput {
                                                        rgba: buf_opt,
                                                        gpu_surface: None,
                                                        rgba_width: rw,
                                                        rgba_height: rh,
                                                        used_cas: cas,
                                                    }
                                                }
                                            } else {
                                                let (buf_opt, rw, rh) =
                                                    read_surface_rgba_for_viewer(
                                                        &*decoded.surface,
                                                        w,
                                                        h,
                                                        scale_target,
                                                        sharp_overlay,
                                                        roi_mask_info,
                                                        &mut rgba_pool,
                                                        &mut video_src_rgba_scratch,
                                                        &mut scale_scratch,
                                                    );
                                                SurfacePresentOutput {
                                                    rgba: buf_opt,
                                                    gpu_surface: None,
                                                    rgba_width: rw,
                                                    rgba_height: rh,
                                                    used_cas: cas,
                                                }
                                            }
                                        }
                                        #[cfg(not(target_os = "macos"))]
                                        {
                                            let (buf_opt, rw, rh) = read_surface_rgba_for_viewer(
                                                &*decoded.surface,
                                                w,
                                                h,
                                                scale_target,
                                                sharp_overlay,
                                                roi_mask_info,
                                                &mut rgba_pool,
                                                &mut video_src_rgba_scratch,
                                                &mut scale_scratch,
                                            );
                                            SurfacePresentOutput {
                                                rgba: buf_opt,
                                                gpu_surface: None,
                                                rgba_width: rw,
                                                rgba_height: rh,
                                                used_cas: false,
                                            }
                                        }
                                    };
                                    last_gpu_cas_active = presented.used_cas;
                                    presented
                                };
                                // Closed-loop VSync PLL feedback on direct LAN/QUIC paths: emit
                                // phase updates only when a live hardware display VBlank clock
                                // (`CVDisplayLink` on macOS) is available — never synthesize fake
                                // phase error from an arbitrary process clock.
                                #[cfg(target_os = "macos")]
                                if !relay_active
                                    && let Some(ref dl) = display_link_vblank
                                {
                                    let (live, next_vb, period_us) = dl.predict_next_vblank_us();
                                    if live {
                                        receiver.set_vsync_nominal_period_us(period_us as f64);
                                        let _ = receiver.report_vblank(decode_done_ts_us, next_vb);
                                    }
                                }
                                #[cfg(not(target_os = "macos"))]
                                let _ = decode_done_ts_us;
                                Some(PreparedVisualFrame {
                                    frame_id,
                                    width: w,
                                    height: h,
                                    rgba_width: out.rgba_width,
                                    rgba_height: out.rgba_height,
                                    decode_us: decode_latency_us,
                                    rgba: out.rgba,
                                    gpu_surface: out.gpu_surface,
                                })
                            }
                            ReceivedFrame::Audio {
                                channels,
                                sample_rate_hz,
                                is_plc,
                                pcm,
                                ..
                            } => {
                                audio_frames_rx = audio_frames_rx.saturating_add(1);
                                if is_plc {
                                    audio_plc_frames = audio_plc_frames.saturating_add(1);
                                }
                                let muted = args.audio_muted.load(Ordering::Acquire);
                                if let Some(sink) = audio_sink.as_mut() {
                                    if muted != last_muted {
                                        sink.set_muted(muted);
                                        last_muted = muted;
                                    }
                                    if !muted {
                                        let _ = sink.write_pcm(&pcm, channels, sample_rate_hz);
                                    }
                                }
                                None
                            }
                            ReceivedFrame::Cursor {
                                x,
                                y,
                                visible,
                                shape_id,
                                shape,
                                ..
                            } => {
                                let shape_rgba = shape.map(|s| UspCursorShapeRgba {
                                    width: s.width,
                                    height: s.height,
                                    hotspot_x: s.hotspot_x,
                                    hotspot_y: s.hotspot_y,
                                    rgba: bgra_to_rgba_alpha_arc(&s.pixels),
                                });
                                let _ = args.notify_tx.send(HubNotification::UspStreamCursor(
                                    UspCursorUpdate {
                                        request_id: args.request_id,
                                        session_id,
                                        source: args.target.clone(),
                                        x,
                                        y,
                                        visible,
                                        shape_id,
                                        shape: shape_rgba,
                                    },
                                ));
                                None
                            }
                        };

                        if let Some(PreparedVisualFrame {
                            frame_id,
                            width,
                            height,
                            rgba_width,
                            rgba_height,
                            decode_us,
                            rgba: rgba_opt,
                            gpu_surface,
                        }) = visual_frame
                        {
                            let frame_prep_us =
                                u64::try_from(prep_start.elapsed().as_micros()).unwrap_or(u64::MAX);
                            let frame_interval_us = last_visual_frame_at.map_or(0, |prev| {
                                u64::try_from(prev.elapsed().as_micros()).unwrap_or(u64::MAX)
                            });
                            last_visual_frame_at = Some(Instant::now());
                            if decode_us > 0 {
                                last_decode_us = decode_us;
                            }
                            if frame_interval_us > 0 {
                                last_frame_interval_us = frame_interval_us;
                            }
                            if !first_frame_logged {
                                first_frame_logged = true;
                                let accept_to_first_ms = u64::try_from(
                                    args.accept_received_at.elapsed().as_millis(),
                                )
                                .unwrap_or(u64::MAX);
                                startup_first_frame_ms =
                                    u64::try_from(args.offer_started_at.elapsed().as_millis())
                                        .unwrap_or(u64::MAX);
                                args.diag.update_startup_timing("receiver", session_id, |s| {
                                    s.offer_to_accept_ms = args.offer_to_accept_ms;
                                    s.receiver_decoder_setup_ms = args.receiver_decoder_setup_ms;
                                    s.accept_to_first_frame_ms = accept_to_first_ms;
                                    s.offer_to_first_frame_ms = startup_first_frame_ms;
                                });
                                if let Some(ref store) = args.log_store {
                                    store.record(
                                        "info",
                                        "usp",
                                        format!(
                                            "rx first frame peer={} sid={} {}x{} chroma={:?} total={}ms (offer_to_accept={}ms, dec_setup={}ms, accept_to_first={}ms, decode={}us, prep={}us)",
                                            peer_label,
                                            session_id,
                                            width,
                                            height,
                                            args.chroma,
                                            startup_first_frame_ms,
                                            args.offer_to_accept_ms,
                                            args.receiver_decoder_setup_ms,
                                            accept_to_first_ms,
                                            decode_us,
                                            frame_prep_us
                                        ),
                                    );
                                }
                                args.diag.trace().record_fast(
                                    TraceEventKind::StreamEvent,
                                    session_id,
                                    Some(&peer_label),
                                    frame_id,
                                    0,
                                    false,
                                    args.offer_to_accept_ms.saturating_mul(1_000),
                                    accept_to_first_ms.saturating_mul(1_000),
                                    startup_first_frame_ms.saturating_mul(1_000),
                                    0,
                                    Some("rx_first_frame".to_owned()),
                                );
                            }

                            window_frames = window_frames.saturating_add(1);
                            let dt = window_start.elapsed();
                            if dt >= Duration::from_millis(250) {
                                let secs = dt.as_secs_f32().max(0.001);
                                let inst_fps = (window_frames as f32) / secs;
                                smoothed_fps = if smoothed_fps <= 0.1 {
                                    inst_fps
                                } else {
                                    smoothed_fps * 0.5 + inst_fps * 0.5
                                };
                                let cur_bytes = receiver.stats().transport.rx_bytes;
                                let delta_bytes = cur_bytes.saturating_sub(last_rx_bytes);
                                last_rx_bytes = cur_bytes;
                                smoothed_kbps = (((delta_bytes as f64) * 8.0)
                                    / (f64::from(secs) * 1000.0))
                                    .round() as u32;
                                window_frames = 0;
                                window_start = Instant::now();
                            } else if smoothed_fps <= 0.1 {
                                smoothed_fps = (window_frames as f32) / dt.as_secs_f32().max(0.016);
                            }

                            if let Some(rgba) = rgba_opt {
                                last_frame_prep_us = frame_prep_us;
                                visual_frames += 1;
                                visual_keyframes += u64::from(is_keyframe);
                                let telemetry = build_telemetry(
                                    &receiver,
                                    visual_frames,
                                    visual_keyframes,
                                    smoothed_fps,
                                    smoothed_kbps,
                                    frame_prep_us,
                                    last_decode_us,
                                    last_frame_interval_us,
                                    startup_first_frame_ms,
                                    audio_frames_rx,
                                    audio_plc_frames,
                                    last_gpu_zero_copy,
                                    last_gpu_cas_active,
                                );
                                args.diag.trace().record_fast(
                                    if visual_from_desktop {TraceEventKind::DesktopRx} else {TraceEventKind::VideoRx},
                                    session_id,
                                    Some(&peer_label),
                                    frame_id,
                                    u32::try_from(rgba.len()).unwrap_or(u32::MAX),
                                    is_keyframe,
                                    decode_us,
                                    frame_prep_us,
                                    frame_interval_us,
                                    telemetry.rtt_us,
                                    None,
                                );
                                if frame_interval_us > 0 {
                                    if should_trigger_rx_frame_stall(
                                        frame_interval_us,
                                        recent_active_rx_frames,
                                        last_visual_from_desktop,
                                        visual_from_desktop,
                                    ) {
                                        let _ = args.diag.trace().trigger_anomaly(
                                            "rx_frame_stall",
                                            format!(
                                                "peer={peer_label} sid={session_id} frame={frame_id} gap={}ms decode={}us prep={}us rtt={}ms loss={:.1}%",
                                                frame_interval_us / 1_000,
                                                decode_us,
                                                frame_prep_us,
                                                telemetry.rtt_us / 1_000,
                                                telemetry.loss_pct,
                                            ),
                                            false,
                                        );
                                        recent_active_rx_frames = 0;
                                    } else if !last_visual_from_desktop && visual_from_desktop {
                                        // Intentional `Video -> Desktop/SettleRefine` debounce gap
                                        // (`6..10` stationary frames ≈ `100..220 ms`).
                                        recent_active_rx_frames = 0;
                                    } else if frame_interval_us <= 80_000 {
                                        recent_active_rx_frames =
                                            recent_active_rx_frames.saturating_add(1);
                                    } else if frame_interval_us > 500_000 {
                                        recent_active_rx_frames = 0;
                                    }
                                }
                                last_visual_from_desktop = visual_from_desktop;
                                if frame_prep_us >= 20_000 {
                                    consec_slow_prep = consec_slow_prep.saturating_add(1);
                                    if consec_slow_prep == 3 {
                                        let _ = args.diag.trace().trigger_anomaly(
                                            "rx_slow_prep",
                                            format!(
                                                "peer={peer_label} sid={session_id} frame={frame_id} prep={}ms decode={}us {}x{}->{}x{}",
                                                frame_prep_us / 1_000,
                                                decode_us,
                                                width,
                                                height,
                                                rgba_width,
                                                rgba_height,
                                            ),
                                            false,
                                        );
                                    }
                                } else {
                                    consec_slow_prep = 0;
                                }
                                if decode_us >= 30_000 {
                                    consec_slow_decode = consec_slow_decode.saturating_add(1);
                                    if consec_slow_decode == 3 {
                                        let _ = args.diag.trace().trigger_anomaly(
                                            "rx_slow_decode",
                                            format!(
                                                "peer={peer_label} sid={session_id} frame={frame_id} decode={}ms prep={}us codec={codec_label}",
                                                decode_us / 1_000,
                                                frame_prep_us,
                                            ),
                                            false,
                                        );
                                    }
                                } else {
                                    consec_slow_decode = 0;
                                }
                                let push_hist = last_history_at.elapsed() >= Duration::from_secs(1);
                                if push_hist {
                                    last_history_at = Instant::now();
                                }
                                args.diag.update_stream_sample(
                                    "receiver",
                                    session_id,
                                    UspSecondSample {
                                        ts_ms: 0,
                                        fps: telemetry.fps,
                                        bitrate_kbps: telemetry.bitrate_kbps,
                                        rtt_us: telemetry.rtt_us,
                                        rtt_p99_us: telemetry.rtt_p99_us,
                                        loss_pct: telemetry.loss_pct,
                                        fec_recovered: telemetry.fec_recovered,
                                        frames_dropped: telemetry.frames_dropped,
                                        decode_us: telemetry.decode_us,
                                        frame_prep_us: telemetry.frame_prep_us,
                                        frame_interval_us: telemetry.frame_interval_us,
                                        encode_wait_us: 0,
                                        send_us: 0,
                                        keyframes: visual_keyframes,
                                    },
                                    visual_frames,
                                    telemetry.frames_dropped,
                                    visual_keyframes,
                                    telemetry.rx_bytes,
                                    telemetry.tx_bytes,
                                    push_hist,
                                );
                                let pixels = PresentedPixels {
                                    revision: receiver.resolution_changes_applied(),
                                    frame_id,
                                    width,
                                    height,
                                    rgba_width,
                                    rgba_height,
                                    rgba,
                                    gpu_surface,
                                    from_desktop_compositor: visual_from_desktop,
                                };
                                if !present(&receiver, &pixels, telemetry) {
                                    break;
                                }
                                last_pixels = Some(pixels);
                                last_telemetry_at = Instant::now();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if args.stop.stopped() {
                            break;
                        }
                        if is_fatal_stream_error(&e) {
                            let reason = format!("USP receiver error: {e}");
                            stop_reason = Some(reason.clone());
                            let _ = args.notify_tx.send(HubNotification::UspStreamStopped {
                                request_id: args.request_id,
                                session_id,
                                target: args.target.clone(),
                                reason,
                                is_error: true,
                            });
                            break;
                        }
                        consecutive_recv_errors = consecutive_recv_errors.saturating_add(1);
                        if consecutive_recv_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
                            let reason = format!("USP receiver error: {e}");
                            stop_reason = Some(reason.clone());
                            let _ = args.notify_tx.send(HubNotification::UspStreamStopped {
                                request_id: args.request_id,
                                session_id,
                                target: args.target.clone(),
                                reason,
                                is_error: true,
                            });
                            break;
                        }
                        let _ = receiver.send_feedback_ack();
                    }
                }

                let cur_muted = args.audio_muted.load(Ordering::Acquire);
                if cur_muted != last_muted
                    && let Some(sink) = audio_sink.as_ref()
                {
                    sink.set_muted(cur_muted);
                    last_muted = cur_muted;
                }

                // A retried DPI announcement or viewer window resize can arrive while idle.
                // Reuse existing pixels for DPI-only changes, or re-scale from the lossless
                // desktop compositor scratch buffer when the viewer's physical size changes.
                if last_pixels.as_ref().is_some_and(|p| !receiver.can_reuse_pixels(p.revision)) {
                    last_pixels = None;
                }
                let mut idle_target_resized = false;
                if let Some(ref mut p) = last_pixels {
                    let pres_now = current_presentation();
                    let target_px_now = match pres_now {
                        Some(UspViewerPresentation::CpuScaled { width, height }) => {
                            Some((width, height))
                        }
                        Some(UspViewerPresentation::NativeGpuLayer) | None => None,
                    };
                    let comp_bgra = receiver
                        .compositor()
                        .map(unbezel_stream::Compositor::framebuffer);
                    idle_target_resized = refresh_idle_presented_pixels(
                        p,
                        pres_now,
                        target_px_now,
                        comp_bgra,
                        &mut compositor_rgba_scratch,
                        &mut compositor_rgba_dims,
                        &mut rgba_pool,
                        &mut video_src_rgba_scratch,
                        &mut scale_scratch,
                        &mut last_gpu_zero_copy,
                        &mut last_gpu_cas_active,
                    );
                }
                let refresh = last_pixels.as_mut().filter(|p| {
                    idle_target_resized || p.revision != receiver.resolution_changes_applied()
                });
                if refresh.is_some() || last_telemetry_at.elapsed() >= TELEMETRY_INTERVAL {
                    let dt = window_start.elapsed();
                    if dt >= Duration::from_millis(250) {
                        let secs = dt.as_secs_f32().max(0.001);
                        let inst_fps = (window_frames as f32) / secs;
                        smoothed_fps = if window_frames == 0 || smoothed_fps <= 0.1 {
                            inst_fps
                        } else {
                            smoothed_fps * 0.5 + inst_fps * 0.5
                        };
                        let cur_bytes = receiver.stats().transport.rx_bytes;
                        let delta_bytes = cur_bytes.saturating_sub(last_rx_bytes);
                        last_rx_bytes = cur_bytes;
                        smoothed_kbps = (((delta_bytes as f64) * 8.0) / (f64::from(secs) * 1000.0))
                            .round() as u32;
                        window_frames = 0;
                        window_start = Instant::now();
                    }
                    let telemetry = build_telemetry(
                        &receiver,
                        visual_frames,
                        visual_keyframes,
                        smoothed_fps,
                        smoothed_kbps,
                        last_frame_prep_us,
                        last_decode_us,
                        last_frame_interval_us,
                        startup_first_frame_ms,
                        audio_frames_rx,
                        audio_plc_frames,
                        last_gpu_zero_copy,
                        last_gpu_cas_active,
                    );
                    let push_hist = last_history_at.elapsed() >= Duration::from_secs(1);
                    if push_hist {
                        last_history_at = Instant::now();
                    }
                    args.diag.update_stream_sample(
                        "receiver",
                        session_id,
                        UspSecondSample {
                            ts_ms: 0,
                            fps: telemetry.fps,
                            bitrate_kbps: telemetry.bitrate_kbps,
                            rtt_us: telemetry.rtt_us,
                            rtt_p99_us: telemetry.rtt_p99_us,
                            loss_pct: telemetry.loss_pct,
                            fec_recovered: telemetry.fec_recovered,
                            frames_dropped: telemetry.frames_dropped,
                            decode_us: telemetry.decode_us,
                            frame_prep_us: telemetry.frame_prep_us,
                            frame_interval_us: telemetry.frame_interval_us,
                            encode_wait_us: 0,
                            send_us: 0,
                            keyframes: visual_keyframes,
                        },
                        visual_frames,
                        telemetry.frames_dropped,
                        visual_keyframes,
                        telemetry.rx_bytes,
                        telemetry.tx_bytes,
                        push_hist,
                    );
                    if let Some(pixels) = refresh {
                        pixels.revision = receiver.resolution_changes_applied();
                        if !present(&receiver, pixels, telemetry) {
                            break;
                        }
                    } else if args
                        .notify_tx
                        .send(HubNotification::UspStreamTelemetry {
                            request_id: args.request_id,
                            target: args.target.clone(),
                            telemetry,
                        })
                        .is_err()
                    {
                        break;
                    }
                    last_telemetry_at = Instant::now();
                }
            }

            // Shut down the transport first so background workers join before snapshotting exact
            // final wire counters (`into_decoder()` below reuses the idempotent shutdown guard).
            receiver.shutdown();
            let final_rx = receiver.stats().transport;
            args.diag
                .update_stream_bytes("receiver", session_id, final_rx.rx_bytes, final_rx.tx_bytes);
            args.diag
                .mark_stream_stopped("receiver", session_id, stop_reason.clone());
            let _ = args.notify_tx.send(HubNotification::UspStreamFinalBytes {
                request_id: args.request_id,
                session_id,
                target: args.target.clone(),
                rx_bytes: final_rx.rx_bytes,
                tx_bytes: final_rx.tx_bytes,
            });
            remove_usp_viewer_presentation_slot(session_id);
            if let Some(mut sink) = audio_sink {
                let _ = sink.stop();
            }
            // Recycle the flushed hardware decoder for instant 0ms reuse on clean stop (e.g.
            // Phone Drawer collapse -> reopen); discard on fatal decoder/stream error.
            if stop_reason.is_none()
                && let Some((cache_key, cache)) = args.decoder_cache_slot
                && let Some(dec) = receiver.into_decoder()
            {
                store_cached_decoder(&cache, cache_key, dec);
            }
        })
        .map_err(|e| {
            args.active_workers.fetch_sub(1, Ordering::AcqRel);
            format!("failed to spawn USP receiver thread: {e}")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exporter_secret_is_deterministic_and_identity_bound() {
        let fp = [0xAA; 32];
        let usp_id = [0x11; 16];
        let nonce = [0x22; 32];

        let s1 = derive_usp_exporter_secret("viewer", "sender", &fp, 7, &usp_id, &nonce);
        let s2 = derive_usp_exporter_secret("viewer", "sender", &fp, 7, &usp_id, &nonce);
        assert_eq!(s1, s2);

        // Changing any identity, fingerprint, session_id, or nonce produces a distinct secret.
        assert_ne!(
            s1,
            derive_usp_exporter_secret("viewer2", "sender", &fp, 7, &usp_id, &nonce)
        );
        assert_ne!(
            s1,
            derive_usp_exporter_secret("viewer", "sender", &[0xBB; 32], 7, &usp_id, &nonce)
        );
        assert_ne!(
            s1,
            derive_usp_exporter_secret("viewer", "sender", &fp, 8, &usp_id, &nonce)
        );
        assert_ne!(
            s1,
            derive_usp_exporter_secret("viewer", "sender", &fp, 7, &usp_id, &[0x33; 32])
        );
    }

    #[test]
    fn stream_dimensions_stay_even_and_preserve_aspect() {
        let retina = DisplaySpec::from_diagonal_inches(3024, 1964, 14.2, 2.0);
        let (w, h, lw, lh) = compute_stream_dimensions(retina, 1600);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert_eq!(w, 1600);
        assert!((1030..=1044).contains(&h), "unexpected height {h}");
        assert_eq!(lw, 3024);
        assert_eq!(lh, 1964);
    }

    #[test]
    fn incoming_accept_rejects_cipher_stream_id_and_dimension_mismatches() {
        let make_pending_mgr = || {
            let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
            let mut mgr = UspStreamManager::new(notify_tx);
            let (reply_tx, _reply_rx) = oneshot::channel();
            let prep = mgr
                .start_remote_offer(RemoteOfferParams {
                    viewer_id: DeviceId::new("viewer"),
                    target_peer: DeviceId::new("sender"),
                    target_display: DisplaySpec::from_diagonal_inches(1280, 720, 14.0, 1.0),
                    target_monitors: Vec::new(),
                    target_is_phone: false,
                    remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                    remote_cert_fp: PeerFingerprint([0x55; 32]),
                    initial_rtt_us: 1_000,
                    request: UspStreamRequest {
                        request_id: 1,
                        mode: StreamMode::SharpDesktop,
                        max_width: 1280,
                        target_fps: 60,
                        display_index: 0,
                        enable_audio: false,
                    },
                    reply: reply_tx,
                })
                .expect("prepare offer");
            let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
            assert_eq!(
                wire_offer.offer.capabilities.supported_ciphers,
                vec![unbezel_stream::CipherSuite::Aes128Gcm],
                "offer must restrict ciphers to the pre-bound 0-RTT UDP cipher suite"
            );
            (mgr, prep.session_id, wire_offer.offer)
        };

        let sender_id = DeviceId::new("sender");

        // 1. Cipher mismatch must fail immediately.
        let (mut mgr, sid, offer) = make_pending_mgr();
        let mut bad_accept = negotiate_stream_accept(&offer, &local_usp_capabilities(), 55_001);
        bad_accept.selected_cipher = unbezel_stream::CipherSuite::ChaCha20Poly1305;
        let bytes = encode_frame(&WireStreamAcceptPayload {
            accept: bad_accept,
            logical_width: 1280,
            logical_height: 720,
            hardware_accelerated: false,
        })
        .unwrap();
        let err = mgr
            .handle_incoming_accept(&sender_id, sid, 55_001, &bytes)
            .expect_err("cipher mismatch must be rejected");
        assert!(err.contains("selected_cipher"), "got: {err}");
        mgr.shutdown_all();

        // 2. Stream ID mismatch must fail immediately.
        let (mut mgr, sid, offer) = make_pending_mgr();
        let mut bad_accept = negotiate_stream_accept(&offer, &local_usp_capabilities(), 55_002);
        bad_accept.stream_id = 3;
        let bytes = encode_frame(&WireStreamAcceptPayload {
            accept: bad_accept,
            logical_width: 1280,
            logical_height: 720,
            hardware_accelerated: false,
        })
        .unwrap();
        let err = mgr
            .handle_incoming_accept(&sender_id, sid, 55_002, &bytes)
            .expect_err("stream_id mismatch must be rejected");
        assert!(err.contains("stream_id"), "got: {err}");
        mgr.shutdown_all();

        // 3. Oversized or odd dimensions must be rejected before allocating Compositor.
        for (w, h) in [(16_000u16, 16_000u16), (321u16, 180u16), (32u16, 32u16)] {
            let (mut mgr, sid, offer) = make_pending_mgr();
            let mut bad_accept = negotiate_stream_accept(&offer, &local_usp_capabilities(), 55_003);
            bad_accept.negotiated_width = w;
            bad_accept.negotiated_height = h;
            let bytes = encode_frame(&WireStreamAcceptPayload {
                accept: bad_accept,
                logical_width: 1280,
                logical_height: 720,
                hardware_accelerated: false,
            })
            .unwrap();
            let err = mgr
                .handle_incoming_accept(&sender_id, sid, 55_003, &bytes)
                .expect_err("out-of-bounds or odd dimensions must be rejected");
            assert!(err.contains("out of bounds"), "got: {err}");
            mgr.shutdown_all();
        }
    }

    #[test]
    fn default_stream_request_and_hidpi_highres_dimensions_support_4k_ultrawide_and_retina() {
        let def = UspStreamRequest::default();
        assert_eq!(def.max_width, 3840);
        assert_eq!(def.target_fps, 60);

        // 1080p, 2K, 3440x1440 ultrawide, and 4K all negotiate natively at default max_width=3840.
        for (pw, ph) in [(1920u32, 1080u32), (2560, 1440), (3440, 1440), (3840, 2160)] {
            let disp = DisplaySpec::from_diagonal_inches(pw, ph, 27.0, 1.0);
            let (w, h, lw, lh) = compute_stream_dimensions(disp, def.max_width);
            assert_eq!((w, h, lw, lh), (pw, ph, pw, ph));
        }

        // macOS 14" Retina (1512x982 logical @ 2x) streams full native 3024x1964 backing pixels
        // while keeping logical_width/height = 1512x982 for exact OS pointer coordinate mapping.
        let mac14 = DisplaySpec::from_diagonal_inches(1512, 982, 14.2, 2.0);
        let (w, h, lw, lh) = compute_stream_dimensions(mac14, 3840);
        assert_eq!((w, h), (3024, 1964));
        assert_eq!((lw, lh), (1512, 982));

        // macOS 16" Retina (1728x1117 logical @ 2x = 3456x2234) hits 2160 height cap and scales
        // BOTH axes uniformly so aspect ratio stays exact (no vertical squishing).
        let mac16 = DisplaySpec::from_diagonal_inches(1728, 1117, 16.2, 2.0);
        let (w16, h16, lw16, lh16) = compute_stream_dimensions(mac16, 3840);
        assert_eq!((lw16, lh16), (1728, 1117));
        assert_eq!(h16, 2160);
        assert_eq!(w16 % 2, 0);
        let src_aspect = 1728.0_f64 / 1117.0_f64;
        let out_aspect = f64::from(w16) / f64::from(h16);
        assert!(
            (src_aspect - out_aspect).abs() < 0.005,
            "aspect distorted: src={src_aspect:.4}, out={out_aspect:.4} ({w16}x{h16})"
        );

        // Lower toolbar presets (1600, 2560) cleanly cap ultrawide & 4K displays.
        let ultrawide = DisplaySpec::from_diagonal_inches(3440, 1440, 34.0, 1.0);
        let (uw_2k_w, uw_2k_h, uw_lw, uw_lh) = compute_stream_dimensions(ultrawide, 2560);
        assert_eq!((uw_2k_w, uw_lw, uw_lh), (2560, 3440, 1440));
        assert_eq!(uw_2k_h % 2, 0);
        assert!((1068..=1074).contains(&uw_2k_h));
    }

    #[test]
    fn parallel_single_pass_rgba_conversion_and_arc_pool_reuse() {
        // Verify exact BGRA -> opaque RGBA conversion for small (<720p), 720p, and 1080p frames.
        for (w, h) in [(17usize, 9usize), (1280, 720), (1920, 1080)] {
            let mut bgra = vec![0u8; w * h * 4];
            for (idx, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = (idx & 0xFF) as u8; // B
                px[1] = ((idx >> 3) & 0xFF) as u8; // G
                px[2] = ((idx >> 6) & 0xFF) as u8; // R
                px[3] = (idx & 0x7F) as u8; // non-opaque A (must become 0xFF)
            }

            let rgba = convert_bgra_to_rgba_opaque_arc(&bgra);
            assert_eq!(rgba.len(), bgra.len());
            for (src, dst) in bgra.as_chunks::<4>().0.iter().zip(rgba.as_chunks::<4>().0) {
                assert_eq!(dst, &[src[2], src[1], src[0], 0xFF]);
            }

            // In-place parallel conversion must produce bit-identical opaque RGBA8.
            let mut inplace = bgra.clone();
            bgra_to_rgba_opaque_in_place(&mut inplace);
            assert_eq!(inplace.as_slice(), &*rgba);
        }

        // Verify `RgbaFramePool` reuses the exact same `Arc<[u8]>` allocation once dropped.
        let mut pool = RgbaFramePool::new();
        let f1 = pool
            .fill_frame(4 * 4 * 4, |dst| -> Result<(), ()> {
                dst.fill(0x11);
                Ok(())
            })
            .unwrap();
        let ptr1 = Arc::as_ptr(&f1);
        // While `f1` is still held, the pool allocates a distinct second slot instead of mutating f1.
        let f2 = pool
            .fill_frame(4 * 4 * 4, |dst| -> Result<(), ()> {
                dst.fill(0x22);
                Ok(())
            })
            .unwrap();
        assert_ne!(ptr1, Arc::as_ptr(&f2));
        assert!(f1.iter().all(|&b| b == 0x11));
        assert!(f2.iter().all(|&b| b == 0x22));

        // Dropping `f1` makes slot 1 uniquely owned again -> zero-allocation reuse!
        drop(f1);
        let f3 = pool
            .fill_frame(4 * 4 * 4, |dst| -> Result<(), ()> {
                dst.fill(0x33);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            ptr1,
            Arc::as_ptr(&f3),
            "pool must reclaim idle Arc<[u8]> slot with zero extra heap allocation"
        );
        assert!(f3.iter().all(|&b| b == 0x33));
        assert!(f2.iter().all(|&b| b == 0x22));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn udp_to_quic_datagram_fallback_negotiation_delivers_live_rgba_frames() {
        use unbezel_platform::MockPlatform;
        use unbezel_stream_transport::{
            InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
        };

        let sender_id = DeviceId::new("win-sender");
        let viewer_id = DeviceId::new("mac-viewer");
        let sender_fp = PeerFingerprint([0x77; 32]);
        let disp = DisplaySpec::from_diagonal_inches(640, 360, 14.0, 1.0);

        // Helper: run a full offer -> sender lifecycle -> accept -> live RGBA8 frame reception
        // over an in-memory RFC 9221 QUIC datagram pair under the requested viewer/sender policies.
        let run_fallback_case =
            |viewer_policy: UdpBindPolicy, sender_policy: UdpBindPolicy| {
                let (viewer_ep, sender_ep) = InMemoryQuicDatagramPair::connected(256, 1200);
                let viewer_quic: Arc<dyn MediaDatagramTransport> = Arc::new(
                    QuicDatagramFallback::new(viewer_ep, QuicDatagramConfig::default(), None),
                );
                let sender_quic: Arc<dyn MediaDatagramTransport> = Arc::new(
                    QuicDatagramFallback::new(sender_ep, QuicDatagramConfig::default(), None),
                );

                let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
                let mut viewer_mgr = UspStreamManager::new(notify_tx);
                let (reply_tx, mut reply_rx) = oneshot::channel();

                let prep = viewer_mgr
                    .start_remote_offer_with_transport(
                        RemoteOfferParams {
                            viewer_id: viewer_id.clone(),
                            target_peer: sender_id.clone(),
                            target_display: disp,
                            target_monitors: Vec::new(),
                            target_is_phone: false,
                            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                            remote_cert_fp: sender_fp,
                            initial_rtt_us: 1_500,
                            request: UspStreamRequest {
                                request_id: 77,
                                mode: StreamMode::SharpDesktop,
                                max_width: 320,
                                target_fps: 30,
                                display_index: 0,
                                enable_audio: false,
                            },
                            reply: reply_tx,
                        },
                        viewer_policy,
                        Some(viewer_quic),
                    )
                    .expect("prepare offer");

                let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
                if viewer_policy == UdpBindPolicy::QuicFallbackOnly {
                    assert_eq!(prep.udp_port, 0);
                    assert_eq!(
                        wire_offer.offer.preferred_transport,
                        TransportMode::QuicDatagramFallback
                    );
                } else {
                    assert!(prep.udp_port > 0);
                    assert_eq!(wire_offer.offer.preferred_transport, TransportMode::RawUdp);
                }

                // Run sender lifecycle in background, capturing its ControlMessage::StreamAccept.
                let (_mock, bundle) = MockPlatform::create();
                let stop_sender = Arc::new(WorkerStop::default());
                let stop_sender_bg = Arc::clone(&stop_sender);
                let (ctl_tx, ctl_rx) = std::sync::mpsc::channel();
                let sender_params = SenderLifecycleParams {
                    viewer_peer: viewer_id.clone(),
                    viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    viewer_udp_port: prep.udp_port,
                    session_id: prep.session_id,
                    local_device_id: sender_id.clone(),
                    local_display: disp,
                    local_monitors: Vec::new(),
                    capture_mode: UspCaptureMode::Synthetic,
                    screen_capture: bundle.screen_capture,
                    wan_relay_server: None,
                    prebound_ubr3: None,
                    peer_relayed: false,
                    pending_resize: Arc::new(OrderedMutex::new(
                        None,
                        LockRank::LEAF,
                        "usp_stream::test::pending_resize",
                    )),
                    diag: Arc::new(UspDiagnosticsRegistry::new()),
                    log_store: None,
                };
                let sender_thread = std::thread::spawn(move || {
                    run_remote_sender_lifecycle(
                        sender_params,
                        &wire_offer,
                        &stop_sender_bg,
                        sender_policy,
                        Some(sender_quic),
                        move |msg| ctl_tx.send(msg).map_err(|e| e.to_string()),
                    );
                });

                let accept_msg = ctl_rx
                    .recv_timeout(Duration::from_secs(3))
                    .expect("sender must emit StreamAccept");
                let ControlMessage::StreamAccept {
                    session_id: acc_sid,
                    udp_port: sender_udp_port,
                    accept_bytes,
                } = accept_msg
                else {
                    panic!("expected StreamAccept, got {accept_msg:?}");
                };
                assert_eq!(acc_sid, prep.session_id);
                assert_eq!(
                    sender_udp_port, 0,
                    "QUIC fallback accept must use udp_port 0"
                );
                let wire_accept: WireStreamAcceptPayload = decode_frame(&accept_bytes).unwrap();
                assert!(wire_accept.accept.accepted);
                assert_eq!(
                    wire_accept.accept.selected_transport,
                    TransportMode::QuicDatagramFallback
                );
                assert_eq!(wire_accept.accept.receiver_udp_port, 0);

                // Viewer accepts the QUIC datagram fallback stream and receives live opaque RGBA8 frames!
                let started = viewer_mgr
                    .handle_incoming_accept(&sender_id, acc_sid, sender_udp_port, &accept_bytes)
                    .expect("viewer must accept QuicDatagramFallback cleanly");
                assert!(started);
                assert_eq!(reply_rx.try_recv().unwrap().unwrap(), prep.session_id);

                let deadline = Instant::now() + Duration::from_secs(4);
                let mut got_frame = None;
                while Instant::now() < deadline && got_frame.is_none() {
                    while let Ok(note) = notify_rx.try_recv() {
                        if let HubNotification::UspStreamFrame(frame) = note
                            && frame.session_id == prep.session_id
                        {
                            got_frame = Some(frame);
                            break;
                        }
                    }
                    if got_frame.is_none() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                let frame =
                    got_frame.expect("must receive live RGBA8 frame over QuicDatagramFallback");
                assert_eq!(
                    frame.rgba.len(),
                    (frame.width as usize) * (frame.height as usize) * 4
                );
                assert!(Arc::ptr_eq(&frame.rgba, &frame.bgra));
                assert!(
                    frame.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
                    "all viewer pixels must be opaque RGBA8"
                );
                assert_eq!(frame.telemetry.transport_label(), "QUIC");
                assert!(frame.telemetry.quic_fallback);

                stop_sender.cancel();
                viewer_mgr.shutdown_all();
                let _ = sender_thread.join();
                assert_eq!(viewer_mgr.active_worker_count(), 0);
            };

        // Case 1: Viewer UDP bind unavailable -> viewer directly offers QuicDatagramFallback.
        run_fallback_case(UdpBindPolicy::QuicFallbackOnly, UdpBindPolicy::PreferRawUdp);
        // Case 2: Viewer offers RawUdp with bound socket, sender UDP bind fails -> sender
        // downgrades to QuicDatagramFallback, viewer closes unused UDP socket & switches cleanly.
        run_fallback_case(UdpBindPolicy::PreferRawUdp, UdpBindPolicy::QuicFallbackOnly);

        // Case 3: Pure resolver helper automatically falls back when raw UDP bind returns Err(_).
        let (ep_a, _ep_b) = InMemoryQuicDatagramPair::connected(32, 1180);
        let fallback_tx: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
            ep_a,
            QuicDatagramConfig::default(),
            None,
        ));
        let resolved = resolve_offer_transport(
            UdpBindPolicy::PreferRawUdp,
            || Err("simulated firewall EACCES".to_owned()),
            Some(fallback_tx),
        )
        .expect("raw UDP bind failure with attached QUIC fallback must fall back");
        assert!(resolved.udp.is_none());
        assert!(resolved.quic_fallback.is_some());
        assert_eq!(resolved.viewer_udp_port, 0);
        assert!(resolved.fell_back_from_udp);
        assert_eq!(resolved.initial_mtu, 1180);

        // Case 4: Guardrails — RawUdp accept with port 0 fails; QuicDatagramFallback without
        // attached QUIC transport returns explicit `quic_fallback_unavailable` error.
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let mut mgr = UspStreamManager::new(notify_tx);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let prep = mgr
            .start_remote_offer(RemoteOfferParams {
                viewer_id,
                target_peer: sender_id.clone(),
                target_display: disp,
                target_monitors: Vec::new(),
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                remote_cert_fp: sender_fp,
                initial_rtt_us: 1_000,
                request: UspStreamRequest {
                    request_id: 88,
                    mode: StreamMode::SharpDesktop,
                    max_width: 320,
                    target_fps: 30,
                    display_index: 0,
                    enable_audio: false,
                },
                reply: reply_tx,
            })
            .unwrap();
        let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
        let mut fallback_accept =
            negotiate_stream_accept(&wire_offer.offer, &local_usp_capabilities(), 0);
        fallback_accept.selected_transport = TransportMode::QuicDatagramFallback;
        let bytes = encode_frame(&WireStreamAcceptPayload {
            accept: fallback_accept,
            logical_width: 640,
            logical_height: 360,
            hardware_accelerated: false,
        })
        .unwrap();
        let err = mgr
            .handle_incoming_accept(&sender_id, prep.session_id, 0, &bytes)
            .expect_err("missing QUIC fallback transport must report explicit error");
        assert!(err.contains("quic_fallback_unavailable"), "got: {err}");
        mgr.shutdown_all();
    }

    #[test]
    fn udp_fallback_peer_cache_promotes_only_when_quic_transport_attached() {
        use unbezel_stream_transport::{
            InMemoryQuicDatagramPair, QuicDatagramConfig, QuicDatagramFallback,
        };

        let sender_id = DeviceId::new("win-cache-peer");
        let viewer_id = DeviceId::new("mac-viewer");
        let sender_fp = PeerFingerprint([0x88; 32]);
        let disp = DisplaySpec::from_diagonal_inches(1280, 720, 14.0, 1.0);
        let make_params = || {
            let (reply_tx, _reply_rx) = oneshot::channel();
            RemoteOfferParams {
                viewer_id: viewer_id.clone(),
                target_peer: sender_id.clone(),
                target_display: disp,
                target_monitors: Vec::new(),
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                remote_cert_fp: sender_fp,
                initial_rtt_us: 1_000,
                request: UspStreamRequest {
                    request_id: 91,
                    mode: StreamMode::SharpDesktop,
                    max_width: 1280,
                    target_fps: 60,
                    display_index: 0,
                    enable_audio: false,
                },
                reply: reply_tx,
            }
        };

        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let mut mgr = UspStreamManager::new(notify_tx);
        mgr.mark_peer_udp_unreachable(sender_id.clone(), Instant::now());

        // 1. `start_remote_offer` (no QUIC fallback transport attached) must NOT fail with
        //    `quic_fallback_unavailable`; it still attempts direct RawUdp cleanly.
        let raw_prep = mgr
            .start_remote_offer(make_params())
            .expect("start_remote_offer without QUIC transport must still attempt RawUdp");
        assert!(raw_prep.udp_port > 0);
        let raw_wire: WireStreamOfferPayload = decode_frame(&raw_prep.offer_bytes).unwrap();
        assert_eq!(raw_wire.offer.preferred_transport, TransportMode::RawUdp);

        // 2. `start_remote_offer_with_transport` WITH an attached QUIC fallback transport must
        //    honor the cached UDP-unreachable entry and promote PreferRawUdp -> QuicFallbackOnly.
        let (ep_a, _ep_b) = InMemoryQuicDatagramPair::connected(32, 1200);
        let quic_tx: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
            ep_a,
            QuicDatagramConfig::default(),
            None,
        ));
        let cached_prep = mgr
            .start_remote_offer_with_transport(
                make_params(),
                UdpBindPolicy::PreferRawUdp,
                Some(quic_tx),
            )
            .expect("cached unreachable peer with attached QUIC fallback must promote to QUIC");
        assert_eq!(cached_prep.udp_port, 0);
        let cached_wire: WireStreamOfferPayload = decode_frame(&cached_prep.offer_bytes).unwrap();
        assert_eq!(
            cached_wire.offer.preferred_transport,
            TransportMode::QuicDatagramFallback
        );

        // 3. Disconnecting the peer clears the cache so reconnecting retries RawUdp first.
        mgr.stop_all_for_peer(&sender_id, "reconnect");
        let (ep_c, _ep_d) = InMemoryQuicDatagramPair::connected(32, 1200);
        let quic_tx2: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
            ep_c,
            QuicDatagramConfig::default(),
            None,
        ));
        let fresh_prep = mgr
            .start_remote_offer_with_transport(
                make_params(),
                UdpBindPolicy::PreferRawUdp,
                Some(quic_tx2),
            )
            .expect("after disconnect cache clear, PreferRawUdp retries RawUdp first");
        assert!(fresh_prep.udp_port > 0);
        let fresh_wire: WireStreamOfferPayload = decode_frame(&fresh_prep.offer_bytes).unwrap();
        assert_eq!(fresh_wire.offer.preferred_transport, TransportMode::RawUdp);

        mgr.shutdown_all();
    }

    #[test]
    fn multi_display_selection_maps_secondary_monitor_and_clamps_out_of_range() {
        let primary = DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0);
        let monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            MonitorRect {
                x: 2560,
                y: 180,
                width: 1920,
                height: 1080,
            },
        ];

        let (idx, spec, ox, oy) = resolve_display_selection(primary, &monitors, 1);
        assert_eq!(idx, 1);
        assert_eq!((spec.pixel_width, spec.pixel_height), (1920, 1080));
        assert!((ox - 2560.0).abs() < 1e-3 && (oy - 180.0).abs() < 1e-3);

        let (idx_fb, spec_fb, ox_fb, oy_fb) = resolve_display_selection(primary, &monitors, 99);
        assert_eq!(idx_fb, 0);
        assert_eq!((spec_fb.pixel_width, spec_fb.pixel_height), (2560, 1440));
        assert!((ox_fb).abs() < 1e-3 && (oy_fb).abs() < 1e-3);

        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let mut mgr = UspStreamManager::new(notify_tx);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let prep = mgr
            .start_remote_offer(RemoteOfferParams {
                viewer_id: DeviceId::new("mac-v"),
                target_peer: DeviceId::new("win-s"),
                target_display: primary,
                target_monitors: monitors,
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_477)),
                remote_cert_fp: PeerFingerprint([0x33; 32]),
                initial_rtt_us: 1_000,
                request: UspStreamRequest {
                    request_id: 7,
                    mode: StreamMode::HybridAdaptive,
                    max_width: 3840,
                    target_fps: 60,
                    display_index: 1,
                    enable_audio: false,
                },
                reply: reply_tx,
            })
            .unwrap();
        let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
        assert_eq!(wire_offer.offer.stream_id, 1);
        mgr.shutdown_all();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wan_encrypted_relay_handshake_streams_end_to_end_and_reports_relay_telemetry() {
        use unbezel_stream_transport::{RelayServerConfig, UdpRelayServer};

        let mut relay_server = UdpRelayServer::bind(RelayServerConfig {
            bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_sessions: 16,
            session_ttl: Duration::from_secs(30),
        })
        .expect("bind test WAN relay");

        let (viewer_tx, mut viewer_rx) = mpsc::unbounded_channel();
        let (sender_tx, _sender_rx) = mpsc::unbounded_channel();
        let mut viewer_mgr = UspStreamManager::new(viewer_tx);
        let mut sender_mgr = UspStreamManager::new(sender_tx);
        viewer_mgr.set_use_null_audio_sink(true);
        sender_mgr.set_use_null_audio_sink(true);
        viewer_mgr.set_wan_config(None, Some(relay_server.local_addr()));
        sender_mgr.set_wan_config(None, Some(relay_server.local_addr()));

        let viewer_id = DeviceId::new("wan-viewer");
        let sender_id = DeviceId::new("wan-sender");
        let sender_fp = PeerFingerprint([0x5Au8; 32]);
        let display = DisplaySpec::from_diagonal_inches(640, 360, 14.0, 1.0);

        let (reply_tx, _reply_rx) = oneshot::channel();
        let prep = viewer_mgr
            .start_remote_offer_with_transport(
                RemoteOfferParams {
                    viewer_id: viewer_id.clone(),
                    target_peer: sender_id.clone(),
                    target_display: display,
                    target_monitors: Vec::new(),
                    target_is_phone: false,
                    remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_477)),
                    remote_cert_fp: sender_fp,
                    initial_rtt_us: 12_000,
                    request: UspStreamRequest {
                        request_id: 99,
                        mode: StreamMode::SharpDesktop,
                        max_width: 640,
                        target_fps: 30,
                        display_index: 0,
                        enable_audio: false,
                    },
                    reply: reply_tx,
                },
                UdpBindPolicy::EncryptedRelayOnly,
                None,
            )
            .expect("viewer relay offer");
        assert_eq!(prep.udp_port, 0);

        let wire_offer: WireStreamOfferPayload = decode_frame(&prep.offer_bytes).unwrap();
        let (_mock, bundle) = unbezel_platform::MockPlatform::create();
        let stop_sender = Arc::new(WorkerStop::default());
        let stop_sender_bg = Arc::clone(&stop_sender);
        let (ctl_tx, ctl_rx) = std::sync::mpsc::channel();
        let sender_params = SenderLifecycleParams {
            viewer_peer: viewer_id,
            viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            viewer_udp_port: prep.udp_port,
            session_id: prep.session_id,
            local_device_id: sender_id.clone(),
            local_display: display,
            local_monitors: Vec::new(),
            capture_mode: UspCaptureMode::Synthetic,
            screen_capture: bundle.screen_capture,
            wan_relay_server: Some(relay_server.local_addr()),
            prebound_ubr3: None,
            peer_relayed: true,
            pending_resize: Arc::new(OrderedMutex::new(
                None,
                LockRank::LEAF,
                "usp_stream::test::pending_resize",
            )),
            diag: Arc::new(UspDiagnosticsRegistry::new()),
            log_store: None,
        };
        let sender_thread = std::thread::spawn(move || {
            run_remote_sender_lifecycle(
                sender_params,
                &wire_offer,
                &stop_sender_bg,
                UdpBindPolicy::EncryptedRelayOnly,
                None,
                move |msg| ctl_tx.send(msg).map_err(|e| e.to_string()),
            );
        });

        let accept_msg = ctl_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("sender must emit StreamAccept for WAN relay");
        let ControlMessage::StreamAccept {
            session_id,
            udp_port,
            accept_bytes,
        } = accept_msg
        else {
            panic!("expected StreamAccept, got {accept_msg:?}");
        };
        assert_eq!(udp_port, 0);
        assert!(
            viewer_mgr
                .handle_incoming_accept(&sender_id, session_id, udp_port, &accept_bytes)
                .expect("viewer must accept WAN relay stream")
        );

        let mut got_relay_frame = false;
        let frame_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < frame_deadline {
            while let Ok(ev) = viewer_rx.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = ev {
                    assert!(frame.telemetry.relay_active);
                    assert!(!frame.telemetry.quic_fallback);
                    assert_eq!(frame.telemetry.transport_label(), "Relay");
                    got_relay_frame = true;
                    break;
                }
            }
            if got_relay_frame {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            got_relay_frame,
            "expected decoded USP frame over zero-trust encrypted WAN relay"
        );
        assert!(relay_server.stats().packets_forwarded > 0);

        stop_sender.cancel();
        viewer_mgr.shutdown_all();
        let _ = sender_thread.join();
        relay_server.shutdown();
    }

    #[test]
    fn production_sender_config_and_transient_error_classification() {
        let mut cfg = SenderConfig::new(3440, 1440, 60, StreamMode::HybridAdaptive);
        configure_production_sender(&mut cfg);
        assert_eq!(cfg.pool_capacity, PRODUCTION_UDP_POOL_CAPACITY);
        assert_eq!(
            cfg.hybrid.classifier.settle_delay_frames,
            PRODUCTION_SETTLE_DELAY_FRAMES
        );
        assert_eq!(
            cfg.hybrid.classifier.max_settle_tiles_per_frame,
            PRODUCTION_MAX_SETTLE_TILES_PER_FRAME
        );
        assert_eq!(
            cfg.hybrid.classifier.max_settle_bytes_per_frame,
            PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME
        );
        assert!(cfg.hybrid.classifier.defer_settle_during_motion);
        assert_eq!(
            cfg.hybrid.classifier.max_concurrent_settle_dirty_tiles,
            PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES
        );

        let mut wan_cfg = SenderConfig::new(2560, 1654, 60, StreamMode::HybridAdaptive);
        configure_production_sender(&mut wan_cfg);
        configure_wan_relay_sender(&mut wan_cfg, 12_000, None);
        assert_eq!(
            wan_cfg.hybrid.classifier.max_settle_bytes_per_frame,
            WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME
        );
        assert_eq!(
            wan_cfg.hybrid.classifier.max_concurrent_settle_dirty_tiles,
            PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES
        );

        // Transient backpressure / codec hiccups must NOT immediately kill an active session.
        assert!(!is_fatal_stream_error(&StreamError::Transport(
            TransportError::PoolExhausted
        )));
        assert!(!is_fatal_stream_error(&StreamError::Transport(
            TransportError::QueueFull
        )));
        assert!(!is_fatal_stream_error(&StreamError::FrameTooLarge {
            bytes: 200_000,
            max_bytes: 180_000,
        }));
        assert!(!is_fatal_stream_error(&StreamError::Hw(HwError::Codec(
            "awaiting parameter sets".into()
        ))));

        // Terminal lifecycle / permission / closed transport errors remain fatal.
        assert!(is_fatal_stream_error(&StreamError::Shutdown));
        assert!(is_fatal_stream_error(&StreamError::Transport(
            TransportError::Closed
        )));
        assert!(is_fatal_stream_error(&StreamError::Hw(
            HwError::PermissionDenied("screen recording revoked".into())
        )));
    }

    #[test]
    fn compute_external_encoded_dimensions_preserves_android_aspect_and_16_alignment() {
        let portrait = DisplaySpec {
            pixel_width: 1080,
            pixel_height: 2400,
            physical_width_mm: 70.0,
            physical_height_mm: 155.0,
            scale_factor: 3.0,
        };
        let (w, h, lw, lh) = compute_external_encoded_dimensions(portrait, 3840);
        assert_eq!((w, h, lw, lh), (864, 1920, 1080, 2400));
        assert_eq!(w % 16, 0);
        assert_eq!(h % 16, 0);

        let (w_small, h_small, _, _) = compute_external_encoded_dimensions(portrait, 1600);
        assert_eq!((w_small, h_small), (720, 1600));

        let landscape = DisplaySpec {
            pixel_width: 2400,
            pixel_height: 1080,
            physical_width_mm: 155.0,
            physical_height_mm: 70.0,
            scale_factor: 3.0,
        };
        let (rw, rh, rlw, rlh) = compute_external_encoded_dimensions(landscape, 3840);
        assert_eq!((rw, rh, rlw, rlh), (1920, 864, 2400, 1080));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn external_encoded_h264_stream_delivers_live_usp_frames_end_to_end() {
        use unbezel_platform::{EncodedVideoFrame, PlatformError};

        #[derive(Debug)]
        struct MockExternalHandle {
            idr: Vec<u8>,
            sent: usize,
            keyframe_reqs: Arc<AtomicUsize>,
        }
        impl EncodedVideoStreamHandle for MockExternalHandle {
            fn negotiated_codec(&self) -> EncodedVideoCodec {
                EncodedVideoCodec::H264
            }
            fn negotiated_dimensions(&self) -> (u32, u32) {
                (256, 512)
            }
            fn next_frame(
                &mut self,
                timeout: Duration,
            ) -> Result<Option<EncodedVideoFrame>, PlatformError> {
                if self.sent >= 6 {
                    std::thread::sleep(timeout.min(Duration::from_millis(5)));
                    return Ok(None);
                }
                self.sent += 1;
                std::thread::sleep(Duration::from_millis(5));
                Ok(Some(EncodedVideoFrame {
                    codec: EncodedVideoCodec::H264,
                    width: 256,
                    height: 512,
                    pts_us: (self.sent as u64) * 16_666,
                    is_keyframe: true,
                    annex_b: self.idr.clone(),
                }))
            }
            fn request_keyframe(&self) {
                self.keyframe_reqs.fetch_add(1, Ordering::Relaxed);
            }
            fn set_bitrate(&self, _bitrate_bps: u32) {}
            fn stop(&mut self) {}
        }

        #[derive(Debug)]
        struct MockExternalCapture {
            idr: Vec<u8>,
            keyframe_reqs: Arc<AtomicUsize>,
        }
        impl ScreenCapture for MockExternalCapture {
            fn capture_screen(
                &self,
                _req: &ScreenCaptureRequest,
            ) -> Result<unbezel_proto::CapturedScreen, PlatformError> {
                Err(PlatformError::Unsupported("unused".into()))
            }
            fn supports_encoded_video_stream(&self) -> bool {
                true
            }
            fn start_encoded_video_stream(
                &self,
                _config: EncodedVideoStreamConfig,
            ) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
                Ok(Box::new(MockExternalHandle {
                    idr: self.idr.clone(),
                    sent: 0,
                    keyframe_reqs: Arc::clone(&self.keyframe_reqs),
                }))
            }
        }

        // Generate real valid Annex-B H.264 IDR payloads via host HW encoder when both encoder
        // and decoder are available (skips gracefully on headless VMs without HW/MF codecs).
        let enc_cfg = EncodeConfig::low_latency(256, 512, 60, VideoCodec::H264);
        let Ok(mut hw_enc) = unbezel_stream_hw::create_hardware_encoder(enc_cfg) else {
            return;
        };
        let dec_probe_cfg = DecodeConfig::low_latency(256, 512, VideoCodec::H264);
        if create_hardware_decoder(dec_probe_cfg).is_err() {
            return;
        }
        let mut bgra = vec![0u8; 256 * 512 * 4];
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i % 251) as u8;
            px[1] = ((i / 256) % 251) as u8;
            px[2] = 0x90;
            px[3] = 0xFF;
        }
        let surface: Arc<dyn unbezel_stream_hw::FrameSurface> =
            Arc::new(CpuFrameSurface::from_bgra(256, 512, bgra).unwrap());
        let mut idr_bytes = Vec::new();
        for frame_id in 1..=4u64 {
            let cap = CapturedFrame {
                frame_id,
                capture_ts_us: frame_id * 16_666,
                width: 256,
                height: 512,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: Vec::new(),
                move_rects: Vec::new(),
                surface: Arc::clone(&surface),
                is_idle: false,
            };
            hw_enc.force_keyframe();
            let Ok(slices) = hw_enc.encode_frame(&cap) else {
                return;
            };
            let bytes: Vec<u8> = slices.into_iter().flat_map(|s| s.payload).collect();
            if !bytes.is_empty() {
                idr_bytes = bytes;
                break;
            }
        }
        if idr_bytes.is_empty() {
            return;
        }

        let (viewer_tx, mut viewer_rx) = mpsc::unbounded_channel();
        let mut viewer_mgr = UspStreamManager::new(viewer_tx);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let android_display = DisplaySpec {
            pixel_width: 1080,
            pixel_height: 2400,
            physical_width_mm: 70.0,
            physical_height_mm: 155.0,
            scale_factor: 3.0,
        };
        let sender_fp = PeerFingerprint([0x7Au8; 32]);
        let prepared = viewer_mgr
            .start_remote_offer(RemoteOfferParams {
                viewer_id: DeviceId::new("mac-host"),
                target_peer: DeviceId::new("android-phone"),
                target_display: android_display,
                target_monitors: Vec::new(),
                target_is_phone: true,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 50000)),
                remote_cert_fp: sender_fp,
                initial_rtt_us: 1_200,
                request: UspStreamRequest {
                    request_id: 42,
                    mode: StreamMode::HybridAdaptive,
                    max_width: 1920,
                    target_fps: 60,
                    display_index: 0,
                    enable_audio: false,
                },
                reply: reply_tx,
            })
            .unwrap();

        let payload: WireStreamOfferPayload = decode_frame(&prepared.offer_bytes).unwrap();
        let stop_sender = Arc::new(WorkerStop::default());
        let stop_sender_clone = Arc::clone(&stop_sender);
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
        let capture: Arc<dyn ScreenCapture> = Arc::new(MockExternalCapture {
            idr: idr_bytes,
            keyframe_reqs: Arc::new(AtomicUsize::new(0)),
        });

        let sender_thread = std::thread::spawn(move || {
            run_remote_sender_lifecycle(
                SenderLifecycleParams {
                    viewer_peer: DeviceId::new("mac-host"),
                    viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    viewer_udp_port: prepared.udp_port,
                    session_id: prepared.session_id,
                    local_device_id: DeviceId::new("android-phone"),
                    local_display: android_display,
                    local_monitors: Vec::new(),
                    capture_mode: UspCaptureMode::Native,
                    screen_capture: capture,
                    wan_relay_server: None,
                    prebound_ubr3: None,
                    peer_relayed: false,
                    pending_resize: Arc::new(OrderedMutex::new(
                        None,
                        LockRank::LEAF,
                        "usp_stream::test::pending_resize",
                    )),
                    diag: Arc::new(UspDiagnosticsRegistry::new()),
                    log_store: None,
                },
                &payload,
                &stop_sender_clone,
                UdpBindPolicy::PreferRawUdp,
                None,
                move |msg| ctrl_tx.send(msg).map_err(|e| e.to_string()),
            );
        });

        let accept_msg = ctrl_rx
            .blocking_recv()
            .expect("sender must emit StreamAccept");
        let (sid, sender_udp_port, accept_bytes) = match accept_msg {
            ControlMessage::StreamAccept {
                session_id,
                udp_port,
                accept_bytes,
            } => (session_id, udp_port, accept_bytes),
            other => panic!("expected StreamAccept, got {other:?}"),
        };
        assert!(
            viewer_mgr
                .handle_incoming_accept(
                    &DeviceId::new("android-phone"),
                    sid,
                    sender_udp_port,
                    &accept_bytes,
                )
                .unwrap()
        );

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut decoded_frame = None;
        while Instant::now() < deadline && decoded_frame.is_none() {
            while let Ok(ev) = viewer_rx.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = ev {
                    decoded_frame = Some(frame);
                    break;
                }
            }
            if decoded_frame.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let frame = decoded_frame.expect("viewer must receive real decoded H.264 USP frame");
        assert_eq!(frame.width, 256);
        assert_eq!(frame.height, 512);
        assert_eq!(frame.logical_width, 1080);
        assert_eq!(frame.logical_height, 2400);

        stop_sender.cancel();
        viewer_mgr.shutdown_all();
        let _ = sender_thread.join();
    }

    #[test]
    fn portrait_phone_stream_dimensions_respect_long_edge_cap_and_decoder_prediction() {
        let android_display = DisplaySpec {
            pixel_width: 1080,
            pixel_height: 2400,
            physical_width_mm: 70.0,
            physical_height_mm: 155.0,
            scale_factor: 3.0,
        };
        let (w, h, lw, lh) =
            compute_stream_dimensions(android_display, PHONE_DRAWER_DEFAULT_MAX_LONG_EDGE);
        assert_eq!((lw, lh), (1080, 2400));
        assert_eq!(h, 1280, "portrait long-edge cap must clamp height to 1280");
        assert_eq!(w, 576);

        let pred =
            predict_receiver_decoder_key(StreamMode::HybridAdaptive, android_display, w, h, true)
                .expect("phone peer must predict H264 decoder key");
        let (ext_w, ext_h, _, _) = compute_external_encoded_dimensions(android_display, w.max(h));
        assert_eq!(pred.codec, CodecMode::H264);
        assert_eq!(pred.mode, StreamMode::UltraLowLatencyVideo);
        assert_eq!((pred.width, pred.height), (ext_w, ext_h));
        assert_eq!((ext_w, ext_h), (576, 1280));
    }

    #[test]
    fn filter_supported_video_codecs_drops_missing_hevc_and_keeps_h264_and_lossless() {
        let base = vec![
            CodecMode::Hevc,
            CodecMode::H264,
            CodecMode::YCoCgRLossless,
            CodecMode::BlitOps,
        ];
        // Simulates a Windows host without Microsoft HEVC Video Extensions installed.
        let filtered = filter_supported_video_codecs(base, |vc| vc == VideoCodec::H264);
        assert_eq!(
            filtered,
            vec![
                CodecMode::H264,
                CodecMode::YCoCgRLossless,
                CodecMode::BlitOps
            ]
        );
        // Sender encoder candidate selection must NEVER promote HEVC when viewer only offered H.264.
        assert_eq!(
            select_encoder_candidates(CodecMode::H264, &filtered),
            vec![VideoCodec::H264]
        );
    }

    #[test]
    fn wan_relay_sender_config_caps_bitrate_and_scales_control_interval() {
        let mut cfg = SenderConfig::new(2560, 1440, 30, StreamMode::HybridAdaptive);
        configure_wan_relay_sender(&mut cfg, 600_000, None);
        assert_eq!(cfg.cc.profile, LinkProfile::WanRelay);
        assert_eq!(cfg.cc.initial_bitrate_bps, WAN_RELAY_INITIAL_BITRATE_BPS);
        assert_eq!(cfg.cc.min_bitrate_bps, WAN_RELAY_MIN_BITRATE_BPS);
        assert_eq!(cfg.cc.max_bitrate_bps, WAN_RELAY_MAX_BITRATE_BPS);
        assert_eq!(cfg.cc.control_interval_us, 300_000);
        assert_eq!(cfg.cc.loss_tracker.reorder_window, WAN_RELAY_REORDER_WINDOW);
        assert_eq!(
            cfg.hybrid.classifier.max_settle_tiles_per_frame,
            WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME
        );

        // Offered bitrate from viewer is honored within the WAN relay envelope.
        let mut cfg_offered = SenderConfig::new(2560, 1440, 30, StreamMode::HybridAdaptive);
        configure_wan_relay_sender(&mut cfg_offered, 120_000, Some(6_500));
        assert_eq!(cfg_offered.cc.initial_bitrate_bps, 6_500_000);
        assert_eq!(cfg_offered.cc.control_interval_us, 150_000);

        let mut rx_cfg = ReceiverConfig::new(2560, 1440, 30, StreamMode::HybridAdaptive);
        configure_wan_relay_receiver(&mut rx_cfg);
        assert_eq!(rx_cfg.cc.profile, LinkProfile::WanRelay);
        assert_eq!(
            rx_cfg.cc.loss_tracker.reorder_window,
            WAN_RELAY_REORDER_WINDOW
        );
    }

    #[test]
    fn session_ids_from_separate_managers_use_distinct_high_prefixes() {
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let mut mgr1 = UspStreamManager::new(tx1);
        let mut mgr2 = UspStreamManager::new(tx2);
        let s1 = mgr1.alloc_session_id();
        let s2 = mgr2.alloc_session_id();
        assert_ne!(s1, 0);
        assert_ne!(s2, 0);
        assert_ne!(s1, s2, "independent peers must not collide on session_id=1");
        assert_eq!(mgr1.alloc_session_id(), s1 + 1);
    }

    #[test]
    fn mid_stream_reconfigure_sender_resolution_idle_dpi_refreshes_last_pixels() {
        use unbezel_stream::{HybridFrameView, HybridPixelFormat};
        use unbezel_stream_transport::InMemoryQuicDatagramPair;

        let (client, peer) = InMemoryQuicDatagramPair::connected(64, 1500);
        let wire = |end| {
            Arc::new(QuicDatagramFallback::new(
                end,
                QuicDatagramConfig::default(),
                None,
            ))
        };
        let mode = StreamMode::SharpDesktop;
        let mut sender = UspSender::with_transport(
            SenderConfig::new(64, 64, 60, mode),
            wire(client),
            None,
            None,
        )
        .unwrap();
        let mut cfg = ReceiverConfig::new(64, 64, 60, mode);
        cfg.max_symbol_bytes = 1500;
        cfg.reassembler_slots = 8;
        let receiver = UspReceiver::with_transport(cfg, wire(peer), None).unwrap();
        let stop = Arc::new(WorkerStop::default());
        let (notify_tx, mut events) = mpsc::unbounded_channel();
        let worker = spawn_receiver_worker(ReceiverWorkerArgs {
            request_id: 1,
            session_id: 1,
            target: None,
            mode,
            codec_label: "desktop".to_owned(),
            chroma: ChromaFormat::Yuv420,
            transport_kind: TransportKind::QuicDatagram,
            logical_width: 64,
            logical_height: 64,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            target_fps: 60,
            audio_enabled: false,
            audio_muted: Arc::new(AtomicBool::new(false)),
            audio_sink: None,
            receiver,
            rtt_us: Arc::new(AtomicU64::new(0)),
            offer_started_at: Instant::now(),
            accept_received_at: Instant::now(),
            offer_to_accept_ms: 0,
            receiver_decoder_setup_ms: 0,
            decoder_cache_slot: None,
            target_px_override: Some(Arc::new(AtomicU64::new(0))),
            finished: Arc::new(AtomicBool::new(false)),
            diag: Arc::new(UspDiagnosticsRegistry::new()),
            log_store: None,
            stop: Arc::clone(&stop),
            active_workers: Arc::new(AtomicUsize::new(0)),
            notify_tx,
        })
        .unwrap();
        let mut next = || {
            let end = Instant::now() + Duration::from_secs(2);
            while Instant::now() < end {
                while let Ok(ev) = events.try_recv() {
                    if let HubNotification::UspStreamFrame(frame) = ev {
                        return Some(frame);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        };
        let pixels = vec![123; 64 * 64 * 4];
        let view = HybridFrameView::new(&pixels, 64, 64, HybridPixelFormat::Bgra8).unwrap();
        sender.send_desktop_frame(view, &[], 42).unwrap();
        let first = next();
        // The only packet after the last image is a scale announcement.
        sender.reconfigure_resolution(64, 64, Some(1.25)).unwrap();
        let second = next();
        stop.cancel();
        worker.join().unwrap();
        let first = first.expect("no initial image");
        let second = second.expect("no DPI update while idle");
        assert_eq!((first.logical_width, first.logical_height), (64, 64));
        assert_eq!((second.logical_width, second.logical_height), (51, 51));
        assert_eq!(first.frame_id, second.frame_id);
        assert!(Arc::ptr_eq(&first.rgba, &second.rgba));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn mid_stream_reconfigure_sender_resolution_updates_viewer_dimensions_live() {
        let (viewer_tx, mut viewer_rx) = mpsc::unbounded_channel();
        let mut viewer_mgr = UspStreamManager::new(viewer_tx);
        let (reply_tx, _reply_rx) = oneshot::channel();
        let initial_display = DisplaySpec {
            pixel_width: 640,
            pixel_height: 360,
            physical_width_mm: 300.0,
            physical_height_mm: 170.0,
            scale_factor: 1.0,
        };
        let sender_fp = PeerFingerprint([0x5Cu8; 32]);
        let prepared = viewer_mgr
            .start_remote_offer(RemoteOfferParams {
                viewer_id: DeviceId::new("mac-viewer"),
                target_peer: DeviceId::new("win-sender"),
                target_display: initial_display,
                target_monitors: Vec::new(),
                target_is_phone: false,
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 50123)),
                remote_cert_fp: sender_fp,
                initial_rtt_us: 1_000,
                request: UspStreamRequest {
                    request_id: 99,
                    mode: StreamMode::HybridAdaptive,
                    max_width: 1920,
                    target_fps: 60,
                    display_index: 0,
                    enable_audio: false,
                },
                reply: reply_tx,
            })
            .unwrap();

        let payload: WireStreamOfferPayload = decode_frame(&prepared.offer_bytes).unwrap();
        let stop_sender = Arc::new(WorkerStop::default());
        let stop_sender_clone = Arc::clone(&stop_sender);
        let pending_resize: PendingSenderResize = Arc::new(OrderedMutex::new(
            None,
            LockRank::LEAF,
            "UspStreamManager::pending_resize",
        ));
        let pending_resize_for_sender = Arc::clone(&pending_resize);
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
        let (_mock, bundle) = unbezel_platform::MockPlatform::create();
        let capture = bundle.screen_capture;

        let sender_thread = std::thread::spawn(move || {
            run_remote_sender_lifecycle(
                SenderLifecycleParams {
                    viewer_peer: DeviceId::new("mac-viewer"),
                    viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    viewer_udp_port: prepared.udp_port,
                    session_id: prepared.session_id,
                    local_device_id: DeviceId::new("win-sender"),
                    local_display: initial_display,
                    local_monitors: Vec::new(),
                    capture_mode: UspCaptureMode::Synthetic,
                    screen_capture: capture,
                    wan_relay_server: None,
                    prebound_ubr3: None,
                    peer_relayed: false,
                    pending_resize: pending_resize_for_sender,
                    diag: Arc::new(UspDiagnosticsRegistry::new()),
                    log_store: None,
                },
                &payload,
                &stop_sender_clone,
                UdpBindPolicy::PreferRawUdp,
                None,
                move |msg| ctrl_tx.send(msg).map_err(|e| e.to_string()),
            );
        });

        let accept_msg = ctrl_rx
            .blocking_recv()
            .expect("sender must emit StreamAccept");
        let (sid, sender_udp_port, accept_bytes) = match accept_msg {
            ControlMessage::StreamAccept {
                session_id,
                udp_port,
                accept_bytes,
            } => (session_id, udp_port, accept_bytes),
            other => panic!("expected StreamAccept, got {other:?}"),
        };
        assert!(
            viewer_mgr
                .handle_incoming_accept(
                    &DeviceId::new("win-sender"),
                    sid,
                    sender_udp_port,
                    &accept_bytes,
                )
                .unwrap()
        );

        // Wait for an initial 640x360 decoded frame.
        // Drain all queued notifications (including high-rate synthetic cursor updates) on every
        // poll so the unbounded channel never builds a backlog faster than a single pop per sleep.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_initial = false;
        while Instant::now() < deadline && !saw_initial {
            while let Ok(ev) = viewer_rx.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = ev
                    && frame.width == 640
                    && frame.height == 360
                {
                    saw_initial = true;
                    break;
                }
            }
            if !saw_initial {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            saw_initial,
            "must decode initial 640x360 frame before resize"
        );

        // A DPI-only change must reach the viewer before any pixel resize.
        *pending_resize.lock().unwrap() = Some((640, 360, Some(2.0)));
        let dpi_deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_dpi = false;
        while !saw_dpi {
            while let Ok(ev) = viewer_rx.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = ev
                    && (frame.width, frame.height) == (640, 360)
                    && (frame.logical_width, frame.logical_height) == (320, 180)
                {
                    saw_dpi = true;
                    break;
                }
            }
            if saw_dpi {
                break;
            }
            assert!(
                Instant::now() < dpi_deadline,
                "viewer missed DPI-only update"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Trigger live mid-stream resolution + DPI reconfiguration to 800x450 @ 2.0x.
        *pending_resize.lock().unwrap() = Some((800, 450, Some(2.0)));

        let resize_deadline = Instant::now() + Duration::from_secs(5);
        let mut resized_frame = None;
        while Instant::now() < resize_deadline && resized_frame.is_none() {
            while let Ok(ev) = viewer_rx.try_recv() {
                if let HubNotification::UspStreamFrame(frame) = ev
                    && frame.width == 800
                    && frame.height == 450
                {
                    resized_frame = Some(frame);
                    break;
                }
            }
            if resized_frame.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let frame = resized_frame.expect("viewer must receive live resized 800x450 frame");
        assert_eq!(frame.width, 800);
        assert_eq!(frame.height, 450);
        assert_eq!(frame.logical_width, 400);
        assert_eq!(frame.logical_height, 225);

        stop_sender.cancel();
        viewer_mgr.shutdown_all();
        let _ = sender_thread.join();
    }

    #[test]
    fn mobile_usp_negotiation_gracefully_uses_sharp_desktop_without_hw_video_codecs() {
        let mut mobile_caps = StreamCapabilities::desktop_default();
        mobile_caps.supported_codecs = vec![CodecMode::YCoCgRLossless, CodecMode::BlitOps];
        mobile_caps.supported_modes = vec![StreamMode::SharpDesktop, StreamMode::HybridAdaptive];
        mobile_caps.supported_chroma_formats = vec![ChromaFormat::Yuv420];
        mobile_caps.supported_bit_depths = vec![BitDepth::Bit8];
        mobile_caps.supports_ltr_recovery = false;

        // Viewer-side offer builder coerces video modes to SharpDesktop when no HW decoder exists.
        assert_eq!(
            resolve_viewer_offer_mode(StreamMode::HybridAdaptive, &mobile_caps),
            StreamMode::SharpDesktop
        );
        assert_eq!(
            resolve_viewer_offer_mode(StreamMode::UltraLowLatencyVideo, &mobile_caps),
            StreamMode::SharpDesktop
        );
        assert_eq!(
            resolve_viewer_offer_mode(StreamMode::SharpDesktop, &mobile_caps),
            StreamMode::SharpDesktop
        );
        // Desktop capabilities with HW video codecs preserve requested video mode.
        let desktop_caps = StreamCapabilities::desktop_default();
        assert_eq!(
            resolve_viewer_offer_mode(StreamMode::HybridAdaptive, &desktop_caps),
            StreamMode::HybridAdaptive
        );
        assert_eq!(
            resolve_viewer_offer_mode(StreamMode::UltraLowLatencyVideo, &desktop_caps),
            StreamMode::UltraLowLatencyVideo
        );

        let creds = SessionCredentials::new([0x33u8; 32], [0x44u8; 16], 0).unwrap();
        let sender_caps = StreamCapabilities::desktop_default();

        // 1. SharpDesktop offer from mobile negotiates directly with YCoCgRLossless.
        let sharp_cfg = SenderConfig::new(1280, 720, 60, StreamMode::SharpDesktop);
        let mut sharp_offer = build_stream_offer(&sharp_cfg, &creds, 54_001, None).unwrap();
        sharp_offer.capabilities = mobile_caps.clone();
        let accept_sharp = negotiate_sender_stream_accept(&sharp_offer, &sender_caps, 54_002);
        assert!(accept_sharp.accepted, "SharpDesktop must accept cleanly");
        assert_eq!(accept_sharp.selected_mode, StreamMode::SharpDesktop);
        assert_eq!(accept_sharp.selected_video_codec, CodecMode::YCoCgRLossless);

        // 2. Legacy/mobile HybridAdaptive offer with zero HW video codecs falls back to SharpDesktop.
        let hybrid_cfg = SenderConfig::new(1280, 720, 60, StreamMode::HybridAdaptive);
        let mut hybrid_offer = build_stream_offer(&hybrid_cfg, &creds, 54_003, None).unwrap();
        hybrid_offer.capabilities = mobile_caps.clone();
        let accept_hybrid = negotiate_sender_stream_accept(&hybrid_offer, &sender_caps, 54_004);
        assert!(
            accept_hybrid.accepted,
            "HybridAdaptive offer without HW codecs must gracefully negotiate SharpDesktop, got {:?}",
            accept_hybrid.reject_reason
        );
        assert_eq!(accept_hybrid.selected_mode, StreamMode::SharpDesktop);
        assert_eq!(
            accept_hybrid.selected_video_codec,
            CodecMode::YCoCgRLossless
        );

        // 3. UltraLowLatencyVideo offer with zero HW video codecs also falls back to SharpDesktop
        // when the peer supports SharpDesktop / YCoCgRLossless.
        let video_cfg = SenderConfig::new(1280, 720, 60, StreamMode::UltraLowLatencyVideo);
        let mut video_offer = build_stream_offer(&video_cfg, &creds, 54_005, None).unwrap();
        video_offer.capabilities = mobile_caps;
        let accept_video = negotiate_sender_stream_accept(&video_offer, &sender_caps, 54_006);
        assert!(accept_video.accepted);
        assert_eq!(accept_video.selected_mode, StreamMode::SharpDesktop);
        assert_eq!(accept_video.selected_video_codec, CodecMode::YCoCgRLossless);

        // 4. Peer advertising neither common HW video codecs nor SharpDesktop/YCoCgRLossless
        // is still rejected with NoCommonCodec.
        let mut incompatible_caps = StreamCapabilities::desktop_default();
        incompatible_caps.supported_codecs = vec![CodecMode::Av1];
        incompatible_caps.supported_modes = vec![StreamMode::UltraLowLatencyVideo];
        let mut desktop_h264_only = StreamCapabilities::desktop_default();
        desktop_h264_only.supported_codecs = vec![CodecMode::H264, CodecMode::YCoCgRLossless];
        let mut incompat_offer = build_stream_offer(&video_cfg, &creds, 54_007, None).unwrap();
        incompat_offer.capabilities = incompatible_caps;
        let rejected = negotiate_sender_stream_accept(&incompat_offer, &desktop_h264_only, 54_008);
        assert!(!rejected.accepted);
        assert_eq!(
            rejected.reject_reason,
            Some(StreamRejectReason::NoCommonCodec)
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usp_p0_p1_bitrate_pacer_slices_and_444_negotiation_invariants() {
        // 1. Recommended LAN initial bitrate scales cleanly with pixel rate & chroma.
        let br_1080p_420 =
            recommended_lan_initial_bitrate_bps(1920, 1080, 60, ChromaFormat::Yuv420);
        let br_1080p_444 =
            recommended_lan_initial_bitrate_bps(1920, 1080, 60, ChromaFormat::Yuv444);
        let br_4k_420 = recommended_lan_initial_bitrate_bps(3840, 2160, 60, ChromaFormat::Yuv420);
        assert!(br_1080p_420 >= 12_000_000);
        assert!(br_1080p_444 > br_1080p_420);
        assert!(br_4k_420 > br_1080p_420);

        // 2. Production LAN keeps direct wire-speed TX (avoids self-inflicted OWD vs 500 us LAN
        //    CC budget), while WAN relay enables burst-smoothing pacer + raised 32 Mbps ceiling
        //    and starts low-RTT (<40 ms) P2P WAN links at 12 Mbps.
        let mut scfg = SenderConfig::new(1920, 1080, 60, StreamMode::HybridAdaptive);
        configure_production_sender(&mut scfg);
        assert!(!scfg.enable_pacer);
        assert_eq!(scfg.preferred_slices_per_frame, 1);
        let mut wan_cfg = scfg;
        configure_wan_relay_sender(&mut wan_cfg, 25_000, None);
        assert!(wan_cfg.enable_pacer);
        assert_eq!(
            wan_cfg.cc.initial_bitrate_bps,
            WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS
        );
        assert_eq!(wan_cfg.cc.max_bitrate_bps, WAN_RELAY_MAX_BITRATE_BPS);

        // 3. Even when BOTH peers advertise `[Yuv444, Yuv420]`, negotiating H.264 must clamp
        //    chroma strictly to `Yuv420` (reserving 4:4:4 for HEVC / AV1).
        let creds = SessionCredentials::new([0x55u8; 32], [0x66u8; 16], 0).unwrap();
        let mut offer = build_stream_offer(&scfg, &creds, 55_001, None).unwrap();
        offer.capabilities.supported_codecs = vec![CodecMode::Hevc, CodecMode::H264];
        offer.capabilities.supported_chroma_formats =
            vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420];
        let mut h264_both_444_caps = StreamCapabilities::desktop_default();
        h264_both_444_caps.supported_codecs = vec![CodecMode::H264];
        h264_both_444_caps.supported_chroma_formats =
            vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420];
        let accept = negotiate_sender_stream_accept(&offer, &h264_both_444_caps, 55_002);
        assert!(accept.accepted);
        assert_eq!(accept.selected_video_codec, CodecMode::H264);
        assert_eq!(
            accept.selected_chroma,
            ChromaFormat::Yuv420,
            "H.264 negotiation must clamp to Yuv420 even when both peers advertise Yuv444"
        );
        // WAN / QUIC fallback sessions must also clamp HEVC chroma to Yuv420 so frames stay
        // compact and Metal CAS sharpening stays enabled while SettleRefine sharpens static text.
        let mut quic_offer = offer.clone();
        quic_offer.sender_udp_port = 0;
        let mut hevc_both_444_caps = StreamCapabilities::desktop_default();
        hevc_both_444_caps.supported_codecs = vec![CodecMode::Hevc];
        hevc_both_444_caps.supported_chroma_formats =
            vec![ChromaFormat::Yuv444, ChromaFormat::Yuv420];
        let quic_accept = negotiate_sender_stream_accept(&quic_offer, &hevc_both_444_caps, 0);
        assert!(quic_accept.accepted);
        assert_eq!(
            quic_accept.selected_transport,
            TransportMode::QuicDatagramFallback
        );
        assert_eq!(
            quic_accept.selected_chroma,
            ChromaFormat::Yuv420,
            "WAN/QUIC sessions must clamp HEVC chroma to Yuv420 even when both peers advertise 4:4:4"
        );
        // Late UDP bind failure -> fallback with both peers advertising HEVC 4:4:4 must still
        // clamp chroma to Yuv420, switch to WanRelay CC, and tune pacer to WAN initial rate!
        let mut udp_offer = offer.clone();
        udp_offer.initial_bitrate_kbps = 12_000;
        let mut late_accept =
            negotiate_sender_stream_accept(&udp_offer, &hevc_both_444_caps, 55_002);
        assert_eq!(late_accept.selected_transport, TransportMode::RawUdp);
        assert_eq!(late_accept.selected_chroma, ChromaFormat::Yuv444);
        let mut late_cfg = SenderConfig::new(2560, 1440, 60, StreamMode::HybridAdaptive);
        configure_production_sender(&mut late_cfg);
        let fallback_pacer = MicrosecondPacer::new(10_000_000, WAN_RELAY_PACER_BURST_US);
        let effective_bps = apply_resolved_sender_transport_policy(
            &mut late_accept,
            &mut late_cfg,
            true,
            2560,
            1440,
            60,
            udp_offer.initial_bitrate_kbps,
            Some(&fallback_pacer),
        );
        assert_eq!(late_accept.selected_chroma, ChromaFormat::Yuv420);
        assert_eq!(late_cfg.cc.profile, LinkProfile::WanRelay);
        assert_eq!(effective_bps, 12_000_000);
        assert_eq!(fallback_pacer.target_bps(), 15_000_000);
        assert_eq!(offer.preferred_slices_per_frame, 1);

        // Idle desktop GPU->CPU transition (with invalidated compositor_rgba_dims = (0, 0)) must
        // lazily repopulate the lossless scratch and support multiple successive CPU target sizes.
        let comp_bgra = vec![0x88u8; 640 * 360 * 4];
        let dummy_surf: Arc<dyn unbezel_stream_hw::FrameSurface> =
            Arc::new(CpuFrameSurface::from_bgra(640, 360, comp_bgra.clone()).unwrap());
        let mut idle_px = PresentedPixels {
            revision: 0,
            frame_id: 1,
            width: 640,
            height: 360,
            rgba_width: 0,
            rgba_height: 0,
            rgba: Arc::from([]),
            gpu_surface: Some(dummy_surf),
            from_desktop_compositor: true,
        };
        let mut comp_rgba_scratch: Arc<Vec<u8>> = Arc::new(Vec::new());
        let mut comp_rgba_dims = (0u32, 0u32);
        let mut pool = RgbaFramePool::new();
        let mut vid_scratch: Arc<Vec<u8>> = Arc::new(Vec::new());
        let mut scaler = RgbaScaleScratch::new();
        let mut gpu_zero_copy = true;
        let mut gpu_cas_active = true;
        assert!(refresh_idle_presented_pixels(
            &mut idle_px,
            Some(UspViewerPresentation::CpuScaled {
                width: 480,
                height: 270,
            }),
            Some((480, 270)),
            Some(&comp_bgra),
            &mut comp_rgba_scratch,
            &mut comp_rgba_dims,
            &mut pool,
            &mut vid_scratch,
            &mut scaler,
            &mut gpu_zero_copy,
            &mut gpu_cas_active,
        ));
        assert!(idle_px.gpu_surface.is_none());
        assert!(!gpu_zero_copy);
        assert!(!gpu_cas_active);
        assert_eq!((idle_px.rgba_width, idle_px.rgba_height), (480, 270));
        assert_eq!(comp_rgba_dims, (640, 360));
        // Second successive CPU window resize while still idle must rescale cleanly!
        assert!(refresh_idle_presented_pixels(
            &mut idle_px,
            Some(UspViewerPresentation::CpuScaled {
                width: 320,
                height: 180,
            }),
            Some((320, 180)),
            Some(&comp_bgra),
            &mut comp_rgba_scratch,
            &mut comp_rgba_dims,
            &mut pool,
            &mut vid_scratch,
            &mut scaler,
            &mut gpu_zero_copy,
            &mut gpu_cas_active,
        ));
        assert!(!gpu_zero_copy);
        assert!(!gpu_cas_active);
        assert_eq!((idle_px.rgba_width, idle_px.rgba_height), (320, 180));

        // 4. Local capability advertisement only puts Yuv444 ahead of Yuv420 when HEVC HW 4:4:4 is ready.
        let caps = local_usp_capabilities();
        let has_hevc = caps.supported_codecs.contains(&CodecMode::Hevc);
        if has_hevc && unbezel_stream_hw::has_hardware_hevc_444_encoder() {
            assert_eq!(
                caps.supported_chroma_formats.first().copied(),
                Some(ChromaFormat::Yuv444)
            );
        } else {
            assert_eq!(
                caps.supported_chroma_formats.first().copied(),
                Some(ChromaFormat::Yuv420)
            );
        }

        // 5. Coalescing early captures preserves damage rectangles and drops stale move rects.
        let s1 = Arc::new(CpuFrameSurface::from_bgra(64, 64, vec![0u8; 64 * 64 * 4]).unwrap());
        let s2 = Arc::new(CpuFrameSurface::from_bgra(64, 64, vec![1u8; 64 * 64 * 4]).unwrap());
        let r1 = unbezel_stream_hw::DirtyRect::new(0, 0, 16, 16);
        let r2 = unbezel_stream_hw::DirtyRect::new(32, 32, 16, 16);
        let f1 = CapturedFrame {
            frame_id: 1,
            capture_ts_us: 1_000,
            width: 64,
            height: 64,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: vec![r1],
            move_rects: Vec::new(),
            surface: s1,
            is_idle: false,
        };
        let f2 = CapturedFrame {
            frame_id: 2,
            capture_ts_us: 9_000,
            width: 64,
            height: 64,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: vec![r2],
            move_rects: Vec::new(),
            surface: s2,
            is_idle: false,
        };
        let merged = merge_coalesced_frame(f1, f2);
        assert_eq!(merged.frame_id, 2);
        assert!(merged.dirty_rects.contains(&r1));
        assert!(merged.dirty_rects.contains(&r2));
        assert!(!merged.is_idle);

        // Coalescing a real frame update with a subsequent idle DXGI pointer frame (empty
        // `dirty_rects`, `is_idle = true`) must NOT drop the earlier change as idle.
        let s3 = Arc::new(CpuFrameSurface::from_bgra(64, 64, vec![2u8; 64 * 64 * 4]).unwrap());
        let pointer_idle = CapturedFrame {
            frame_id: 3,
            capture_ts_us: 14_000,
            width: 64,
            height: 64,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: s3,
            is_idle: true,
        };
        let merged_ptr = merge_coalesced_frame(merged, pointer_idle);
        assert!(
            !merged_ptr.is_idle,
            "coalescing non-idle update with idle DXGI pointer frame must stay non-idle"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn viewer_scaler_handles_passthrough_upscale_downscale_odd_edges_and_clamping() {
        let mut scratch = RgbaScaleScratch::default();

        // 1. 1:1 passthrough copies RGB verbatim and guarantees opaque alpha (0xFF).
        let src_1to1 = vec![10, 20, 30, 0, 40, 50, 60, 128, 70, 80, 90, 255, 1, 2, 3, 7];
        let mut dst_1to1 = vec![0u8; src_1to1.len()];
        scratch.scale_rgba_opaque_into(&src_1to1, 2, 2, &mut dst_1to1, 2, 2);
        assert_eq!(
            dst_1to1,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255
            ]
        );

        // 2. Solid color stays bit-exact across exact 2:1 box, >2x pyramid+bilinear, odd dims,
        //    asymmetric ratios, 1x1 corners, and upscales.
        let solid_px = [0x37u8, 0x9Au8, 0xE2u8, 0x00u8];
        for (sw, sh, dw, dh) in [
            (64u32, 36u32, 32u32, 18u32), // exact 2:1 box
            (256, 144, 64, 36),           // 4:1 box pyramid
            (384, 216, 111, 63),          // >3x box + bilinear
            (3, 3, 1, 1),                 // odd 3x3 -> 1x1
            (7, 5, 3, 2),                 // odd -> odd/even
            (101, 57, 33, 19),            // odd >2x downscale
            (33, 19, 101, 57),            // odd upscale
            (200, 40, 50, 40),            // horizontal-only >2x downscale
            (40, 200, 40, 50),            // vertical-only >2x downscale
            (1, 1, 17, 13),               // 1x1 upscale
            (17, 13, 1, 1),               // -> 1x1 downscale
        ] {
            let src: Vec<u8> = solid_px
                .iter()
                .copied()
                .cycle()
                .take((sw * sh * 4) as usize)
                .collect();
            let mut dst = vec![0u8; (dw * dh * 4) as usize];
            scratch.scale_rgba_opaque_into(&src, sw, sh, &mut dst, dw, dh);
            for px in dst.as_chunks::<4>().0 {
                assert_eq!(
                    *px,
                    [0x37, 0x9A, 0xE2, 0xFF],
                    "solid color drift at {sw}x{sh} -> {dw}x{dh}: got {px:?}"
                );
            }
        }

        // 3. Upscaling a 2-pixel horizontal ramp [0, 255] -> 6 pixels uses smooth bilinear
        //    interpolation (intermediate grey values, NOT jagged nearest-neighbor repeats).
        let ramp_src = vec![0, 0, 0, 255, 255, 255, 255, 255];
        let mut ramp_dst = vec![0u8; 6 * 4];
        scratch.scale_rgba_opaque_into(&ramp_src, 2, 1, &mut ramp_dst, 6, 1);
        let reds: Vec<u8> = ramp_dst.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
        assert_eq!(reds[0], 0);
        assert_eq!(reds[5], 255);
        assert!(
            reds.windows(2).all(|w| w[0] <= w[1]),
            "upscaled ramp must be monotonic: {reds:?}"
        );
        assert!(
            reds.iter().any(|&v| v > 20 && v < 235),
            "upscaling must interpolate smoothly (not nearest-neighbor): {reds:?}"
        );

        // 4. Heavy >2x downscale averages high-frequency 1px checkerboard smoothly (~128)
        //    instead of aliasing to all-0 or all-255.
        let mut checker = vec![0u8; 128 * 128 * 4];
        for y in 0..128usize {
            for x in 0..128usize {
                let v = if ((x + y) & 1) == 0 { 0u8 } else { 255u8 };
                let off = (y * 128 + x) * 4;
                checker[off..off + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let mut down = vec![0u8; 30 * 30 * 4];
        scratch.scale_rgba_opaque_into(&checker, 128, 128, &mut down, 30, 30);
        for px in down.as_chunks::<4>().0 {
            assert!(
                (118..=138).contains(&px[0]) && px[3] == 0xFF,
                "4.2x checkerboard downscale must anti-alias near 128, got {px:?}"
            );
        }

        // 5. Degenerate zero or undersized buffers are safe no-ops without panicking.
        let mut tiny = vec![0xAAu8; 4];
        scratch.scale_rgba_opaque_into(&[], 0, 10, &mut tiny, 1, 1);
        scratch.scale_rgba_opaque_into(&ramp_src, 2, 1, &mut [], 6, 1);
        scratch.scale_rgba_opaque_into(&ramp_src, 2, 1, &mut tiny, 6, 1);
        assert_eq!(tiny, vec![0xAAu8; 4]);

        // 6. Multithreaded large-frame path (>= PARALLEL_SCALE_MIN_PIXELS) produces exact results.
        let big_w = 1280u32;
        let big_h = 720u32;
        let mut big_src = vec![0u8; (big_w * big_h * 4) as usize];
        for y in 0..big_h as usize {
            let g = ((y * 255) / (big_h as usize - 1)) as u8;
            for x in 0..big_w as usize {
                let r = ((x * 255) / (big_w as usize - 1)) as u8;
                let off = (y * big_w as usize + x) * 4;
                big_src[off..off + 4].copy_from_slice(&[r, g, 96, 255]);
            }
        }
        let mut big_dst = vec![0u8; 800 * 450 * 4];
        scratch.scale_rgba_opaque_into(&big_src, big_w, big_h, &mut big_dst, 800, 450);
        assert_eq!(big_dst[0..4], [0, 0, 96, 255]);
        let last_off = (800 * 450 - 1) * 4;
        assert_eq!(big_dst[last_off..last_off + 4], [255, 255, 96, 255]);
        let mid_off = (225 * 800 + 400) * 4;
        assert!((120..=135).contains(&big_dst[mid_off]));
        assert!((120..=135).contains(&big_dst[mid_off + 1]));
        assert_eq!(big_dst[mid_off + 2], 96);
        assert_eq!(big_dst[mid_off + 3], 255);
    }

    #[test]
    fn viewer_target_px_packing_clamping_and_aspect_resolution() {
        assert_eq!(pack_viewer_target_px(None), 0);
        assert_eq!(unpack_viewer_target_px(0), None);
        assert_eq!(pack_viewer_target_px(Some((0, 1080))), 0);
        assert_eq!(pack_viewer_target_px(Some((1920, 0))), 0);

        // Normal round-trip.
        let packed = pack_viewer_target_px(Some((1680, 945)));
        assert_eq!(unpack_viewer_target_px(packed), Some((1680, 945)));

        // Lower clamp to MIN_VIEWER_TARGET_DIM.
        assert_eq!(
            unpack_viewer_target_px(pack_viewer_target_px(Some((4, 8)))),
            Some((MIN_VIEWER_TARGET_DIM, MIN_VIEWER_TARGET_DIM))
        );

        // Upper clamp + pixel budget enforcement.
        let clamped = unpack_viewer_target_px(pack_viewer_target_px(Some((20_000, 20_000))))
            .expect("clamped target");
        assert!(clamped.0 <= MAX_VIEWER_TARGET_DIM && clamped.1 <= MAX_VIEWER_TARGET_DIM);
        assert!(u64::from(clamped.0) * u64::from(clamped.1) <= MAX_VIEWER_TARGET_PIXELS);

        // Exact 1:1 source match -> None (passthrough).
        assert_eq!(
            resolve_viewer_scale_target(3840, 2160, Some((3840, 2160))),
            None
        );
        // Aspect-matched downscale & upscale preserve exact target dims (including +/- 2 px rounding).
        assert_eq!(
            resolve_viewer_scale_target(3840, 2160, Some((1680, 946))),
            Some((1680, 946))
        );
        assert_eq!(
            resolve_viewer_scale_target(1920, 1080, Some((2560, 1440))),
            Some((2560, 1440))
        );
        // Stale landscape target against a portrait phone source fits cleanly without stretching.
        let fitted =
            resolve_viewer_scale_target(1080, 2400, Some((1104, 621))).expect("portrait fit");
        assert_eq!(fitted, (279, 621));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn read_surface_rgba_for_viewer_prefers_hardware_scaled_readback_and_falls_back_cleanly() {
        #[derive(Debug)]
        struct MockScaledSurface {
            width: u32,
            height: u32,
            hw_scale_supported: bool,
            scaled_calls: AtomicUsize,
            full_calls: AtomicUsize,
        }

        impl unbezel_stream_hw::FrameSurface for MockScaledSurface {
            fn width(&self) -> u32 {
                self.width
            }
            fn height(&self) -> u32 {
                self.height
            }
            fn pixel_format(&self) -> PixelFormat {
                PixelFormat::Bgra8
            }
            fn native_handle(&self) -> unbezel_stream_hw::NativeSurfaceHandle {
                unbezel_stream_hw::NativeSurfaceHandle::CpuBuffer
            }
            fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
                self.full_calls.fetch_add(1, Ordering::Relaxed);
                for px in dst.as_chunks_mut::<4>().0 {
                    *px = [0x33, 0x22, 0x11, 0x00];
                }
                Ok(())
            }
            fn read_rgba_scaled_into(
                &self,
                dst_w: u32,
                dst_h: u32,
                dst: &mut [u8],
            ) -> HwResult<bool> {
                self.scaled_calls.fetch_add(1, Ordering::Relaxed);
                if !self.hw_scale_supported {
                    return Ok(false);
                }
                let len = (dst_w as usize) * (dst_h as usize) * 4;
                for px in dst[..len].as_chunks_mut::<4>().0 {
                    // Deliberately return alpha=0 to verify viewer path forces opaque 0xFF.
                    *px = [0x44, 0x55, 0x66, 0x00];
                }
                Ok(true)
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let mut pool = RgbaFramePool::new();
        let mut src_scratch = Arc::new(Vec::new());
        let mut scale_scratch = RgbaScaleScratch::default();

        // 1. Hardware scaled readback succeeds -> zero full-res readback, opaque RGBA output.
        let hw_surf = MockScaledSurface {
            width: 128,
            height: 72,
            hw_scale_supported: true,
            scaled_calls: AtomicUsize::new(0),
            full_calls: AtomicUsize::new(0),
        };
        let (buf, rw, rh) = read_surface_rgba_for_viewer(
            &hw_surf,
            128,
            72,
            Some((64, 36)),
            None,
            None,
            &mut pool,
            &mut src_scratch,
            &mut scale_scratch,
        );
        let buf = buf.expect("hw scaled buffer");
        assert_eq!((rw, rh), (64, 36));
        assert_eq!(buf.len(), 64 * 36 * 4);
        assert_eq!(&buf[..4], &[0x44, 0x55, 0x66, 0xFF]);
        assert_eq!(hw_surf.scaled_calls.load(Ordering::Relaxed), 1);
        assert_eq!(hw_surf.full_calls.load(Ordering::Relaxed), 0);

        // 2. Active hybrid ROI mask composites sharp source tiles before CPU scaling.
        let sharp_overlay = vec![0xEEu8; 128 * 72 * 4];
        let mask = vec![0u8; 2 * 2]; // all sharp tiles
        let (roi_buf, rw, rh) = read_surface_rgba_for_viewer(
            &hw_surf,
            128,
            72,
            Some((64, 36)),
            Some(&sharp_overlay),
            Some((&mask, 2, 2, 64)),
            &mut pool,
            &mut src_scratch,
            &mut scale_scratch,
        );
        let roi_buf = roi_buf.expect("roi composited scaled buffer");
        assert_eq!((rw, rh), (64, 36));
        assert_eq!(&roi_buf[..4], &[0xEE, 0xEE, 0xEE, 0xFF]);
        assert_eq!(hw_surf.full_calls.load(Ordering::Relaxed), 1);

        // 3. Hardware scaled readback unsupported (Ok(false)) -> clean fallback to CPU scaler.
        let sw_surf = MockScaledSurface {
            width: 128,
            height: 72,
            hw_scale_supported: false,
            scaled_calls: AtomicUsize::new(0),
            full_calls: AtomicUsize::new(0),
        };
        let (fb_buf, rw, rh) = read_surface_rgba_for_viewer(
            &sw_surf,
            128,
            72,
            Some((64, 36)),
            None,
            None,
            &mut pool,
            &mut src_scratch,
            &mut scale_scratch,
        );
        let fb_buf = fb_buf.expect("cpu fallback scaled buffer");
        assert_eq!((rw, rh), (64, 36));
        assert_eq!(fb_buf.len(), 64 * 36 * 4);
        // BGRA [0x33, 0x22, 0x11] -> RGBA [0x11, 0x22, 0x33, 0xFF]
        assert_eq!(&fb_buf[..4], &[0x11, 0x22, 0x33, 0xFF]);
        assert_eq!(sw_surf.scaled_calls.load(Ordering::Relaxed), 1);
        assert_eq!(sw_surf.full_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn receiver_worker_pre_scales_desktop_frames_and_resizes_live_while_preserving_source_dims() {
        use unbezel_stream::{HybridFrameView, HybridPixelFormat, MediaDatagramTransport};
        use unbezel_stream_transport::{
            QuicDatagramBackend, QuicDatagramConfig, QuicDatagramFallback, TransportError,
        };

        #[derive(Debug)]
        struct LoopWire {
            tx: std::sync::mpsc::Sender<Bytes>,
            rx: OrderedMutex<std::sync::mpsc::Receiver<Bytes>>,
        }
        impl QuicDatagramBackend for LoopWire {
            fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
                self.tx.send(data).map_err(|_| TransportError::Closed)
            }
            fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
                let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
                match rx.try_recv() {
                    Ok(data) => Ok(Some(data)),
                    Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(TransportError::Closed),
                }
            }
            fn recv_datagram_timeout(
                &self,
                timeout: Duration,
            ) -> Result<Option<Bytes>, TransportError> {
                let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
                match rx.recv_timeout(timeout) {
                    Ok(data) => Ok(Some(data)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        Err(TransportError::Closed)
                    }
                }
            }
            fn max_datagram_size(&self) -> usize {
                1500
            }
            fn peer_addr(&self) -> SocketAddr {
                SocketAddr::from((Ipv4Addr::LOCALHOST, 1))
            }
            fn close(&self) {}
        }

        let (a_tx, b_rx) = std::sync::mpsc::channel();
        let (b_tx, a_rx) = std::sync::mpsc::channel();
        let client = LoopWire {
            tx: a_tx,
            rx: OrderedMutex::new(a_rx, LockRank::LEAF, "scale_test::a_rx"),
        };
        let peer = LoopWire {
            tx: b_tx,
            rx: OrderedMutex::new(b_rx, LockRank::LEAF, "scale_test::b_rx"),
        };
        let wire = |end: LoopWire| -> Arc<dyn MediaDatagramTransport> {
            Arc::new(QuicDatagramFallback::new(
                end,
                QuicDatagramConfig::default(),
                None,
            ))
        };

        let mode = StreamMode::SharpDesktop;
        let mut sender = UspSender::with_transport(
            SenderConfig::new(128, 72, 60, mode),
            wire(client),
            None,
            None,
        )
        .unwrap();
        let mut cfg = ReceiverConfig::new(128, 72, 60, mode);
        cfg.max_symbol_bytes = 1500;
        cfg.reassembler_slots = 8;
        let receiver = UspReceiver::with_transport(cfg, wire(peer), None).unwrap();

        let target_px = Arc::new(AtomicU64::new(pack_viewer_target_px(Some((64, 36)))));
        let stop = Arc::new(WorkerStop::default());
        let (notify_tx, mut events) = mpsc::unbounded_channel();
        let worker = spawn_receiver_worker(ReceiverWorkerArgs {
            request_id: 7,
            session_id: 7,
            target: None,
            mode,
            codec_label: "desktop".to_owned(),
            chroma: ChromaFormat::Yuv420,
            transport_kind: TransportKind::QuicDatagram,
            logical_width: 128,
            logical_height: 72,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            target_fps: 60,
            audio_enabled: false,
            audio_muted: Arc::new(AtomicBool::new(false)),
            audio_sink: None,
            receiver,
            rtt_us: Arc::new(AtomicU64::new(0)),
            offer_started_at: Instant::now(),
            accept_received_at: Instant::now(),
            offer_to_accept_ms: 0,
            receiver_decoder_setup_ms: 0,
            decoder_cache_slot: None,
            target_px_override: Some(Arc::clone(&target_px)),
            finished: Arc::new(AtomicBool::new(false)),
            diag: Arc::new(UspDiagnosticsRegistry::new()),
            log_store: None,
            stop: Arc::clone(&stop),
            active_workers: Arc::new(AtomicUsize::new(0)),
            notify_tx,
        })
        .unwrap();

        let mut next_frame = || {
            let end = Instant::now() + Duration::from_secs(2);
            while Instant::now() < end {
                while let Ok(ev) = events.try_recv() {
                    if let HubNotification::UspStreamFrame(frame) = ev {
                        return Some(frame);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        };

        // Solid BGRA [0x90, 0x50, 0x20, 0xFF] -> RGBA [0x20, 0x50, 0x90, 0xFF].
        let mut pixels = vec![0u8; 128 * 72 * 4];
        for px in pixels.as_chunks_mut::<4>().0 {
            *px = [0x90, 0x50, 0x20, 0xFF];
        }
        let view = HybridFrameView::new(&pixels, 128, 72, HybridPixelFormat::Bgra8).unwrap();
        sender.send_desktop_frame(view, &[], 101).unwrap();

        // 1. Initial frame is pre-scaled to 64x36 while preserving source 128x72 dimensions.
        let first = next_frame().expect("scaled initial desktop frame");
        assert_eq!((first.width, first.height), (128, 72));
        assert_eq!((first.logical_width, first.logical_height), (128, 72));
        assert_eq!((first.rgba_width, first.rgba_height), (64, 36));
        assert_eq!(
            (
                first.telemetry.presented_width,
                first.telemetry.presented_height
            ),
            (64, 36)
        );
        assert_eq!(first.rgba.len(), 64 * 36 * 4);
        assert_eq!(&first.rgba[..4], &[0x20, 0x50, 0x90, 0xFF]);

        // 2. Resizing the viewer target while static/idle re-scales from lossless compositor to 192x108.
        target_px.store(pack_viewer_target_px(Some((192, 108))), Ordering::Release);
        let resized = next_frame().expect("idle-resized desktop frame");
        assert_eq!((resized.width, resized.height), (128, 72));
        assert_eq!((resized.rgba_width, resized.rgba_height), (192, 108));
        assert_eq!(resized.rgba.len(), 192 * 108 * 4);
        assert_eq!(&resized.rgba[..4], &[0x20, 0x50, 0x90, 0xFF]);

        stop.cancel();
        worker.join().unwrap();
    }

    #[test]
    fn merge_coalesced_frame_preserves_dxgi_move_destinations_and_full_damage() {
        use unbezel_stream_hw::{DirtyRect, MoveRect};

        let make_frame = |frame_id: u64,
                          w: u32,
                          h: u32,
                          dirty: Vec<DirtyRect>,
                          moves: Vec<MoveRect>,
                          is_idle: bool| {
            CapturedFrame {
                frame_id,
                capture_ts_us: frame_id * 1_000,
                width: w,
                height: h,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: dirty,
                move_rects: moves,
                surface: Arc::new(
                    CpuFrameSurface::from_bgra(w, h, vec![0u8; (w * h * 4) as usize]).unwrap(),
                ),
                is_idle,
            }
        };

        // 1. Distinct dirty rects and DXGI move rects on both frames: all move destinations
        //    must be folded into `dirty_rects` before clearing `move_rects`.
        let r1 = DirtyRect::new(0, 0, 16, 16);
        let m1 = MoveRect {
            src_x: 0,
            src_y: 16,
            dst_x: 0,
            dst_y: 32,
            width: 32,
            height: 16,
        };
        let r2 = DirtyRect::new(48, 0, 16, 16);
        let m2 = MoveRect {
            src_x: 16,
            src_y: 16,
            dst_x: 16,
            dst_y: 48,
            width: 32,
            height: 16,
        };
        let m_empty = MoveRect {
            src_x: 0,
            src_y: 0,
            dst_x: 0,
            dst_y: 0,
            width: 0,
            height: 16,
        };
        let f1 = make_frame(1, 64, 64, vec![r1], vec![m1, m_empty], false);
        let f2 = make_frame(2, 64, 64, vec![r2], vec![m2], false);
        let merged = merge_coalesced_frame(f1, f2);
        assert!(merged.move_rects.is_empty());
        assert!(!merged.is_idle);
        assert!(merged.dirty_rects.contains(&r1));
        assert!(merged.dirty_rects.contains(&r2));
        assert!(merged.dirty_rects.contains(&DirtyRect::new(0, 32, 32, 16)));
        assert!(merged.dirty_rects.contains(&DirtyRect::new(16, 48, 32, 16)));
        assert_eq!(merged.dirty_rects.len(), 4);

        // 2. Pure DXGI scroll (empty dirty_rects, non-empty move_rects) coalesced with an idle
        //    DXGI pointer frame must keep non-idle status and preserve the moved destination rect.
        let scroll_only = make_frame(
            3,
            64,
            64,
            Vec::new(),
            vec![MoveRect {
                src_x: 0,
                src_y: 0,
                dst_x: 0,
                dst_y: 16,
                width: 64,
                height: 48,
            }],
            false,
        );
        let idle_ptr = make_frame(4, 64, 64, Vec::new(), Vec::new(), true);
        let merged_scroll = merge_coalesced_frame(scroll_only, idle_ptr);
        assert!(!merged_scroll.is_idle);
        assert!(merged_scroll.move_rects.is_empty());
        assert_eq!(
            merged_scroll.dirty_rects,
            vec![DirtyRect::new(0, 16, 64, 48)]
        );

        // 3. Non-idle full-frame damage (empty dirty_rects AND empty move_rects) on either frame
        //    must stay full-frame damage (empty dirty_rects, empty move_rects, non-idle).
        let full_prev = make_frame(5, 64, 64, Vec::new(), Vec::new(), false);
        let partial_newer = make_frame(6, 64, 64, vec![r2], vec![m2], false);
        let m_full_a = merge_coalesced_frame(full_prev, partial_newer);
        assert!(!m_full_a.is_idle);
        assert!(m_full_a.dirty_rects.is_empty());
        assert!(m_full_a.move_rects.is_empty());

        let partial_prev = make_frame(7, 64, 64, vec![r1], vec![m1], false);
        let full_newer = make_frame(8, 64, 64, Vec::new(), Vec::new(), false);
        let m_full_b = merge_coalesced_frame(partial_prev, full_newer);
        assert!(!m_full_b.is_idle);
        assert!(m_full_b.dirty_rects.is_empty());
        assert!(m_full_b.move_rects.is_empty());

        // 4. Dimension change resets to non-idle full-frame damage.
        let resized = merge_coalesced_frame(
            make_frame(9, 64, 64, vec![r1], Vec::new(), false),
            make_frame(10, 128, 64, vec![r2], vec![m2], true),
        );
        assert!(!resized.is_idle);
        assert!(resized.dirty_rects.is_empty());
        assert!(resized.move_rects.is_empty());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn decode_backpressure_skip_preserves_disjoint_dirty_edits_and_recovers_on_static_idle() {
        use unbezel_stream::MediaDatagramTransport;
        use unbezel_stream_hw::DirtyRect;
        use unbezel_stream_proto::{
            FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags, HEADER_LEN, PacketFlags, PacketHeader,
            PacketType, encode_feedback_ack_into, encode_header_into,
        };
        use unbezel_stream_transport::{
            QuicDatagramBackend, QuicDatagramConfig, QuicDatagramFallback, TransportError,
        };

        #[derive(Debug)]
        struct LoopWire {
            tx: std::sync::mpsc::Sender<Bytes>,
            rx: OrderedMutex<std::sync::mpsc::Receiver<Bytes>>,
        }
        impl QuicDatagramBackend for LoopWire {
            fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
                self.tx.send(data).map_err(|_| TransportError::Closed)
            }
            fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
                let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
                match rx.try_recv() {
                    Ok(data) => Ok(Some(data)),
                    Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(TransportError::Closed),
                }
            }
            fn recv_datagram_timeout(
                &self,
                timeout: Duration,
            ) -> Result<Option<Bytes>, TransportError> {
                let rx = self.rx.lock().map_err(|_| TransportError::Closed)?;
                match rx.recv_timeout(timeout) {
                    Ok(data) => Ok(Some(data)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        Err(TransportError::Closed)
                    }
                }
            }
            fn max_datagram_size(&self) -> usize {
                1500
            }
            fn peer_addr(&self) -> SocketAddr {
                SocketAddr::from((Ipv4Addr::LOCALHOST, 1))
            }
            fn close(&self) {}
        }

        fn paint_rect(buf: &mut [u8], width: u32, rect: DirtyRect, bgra: [u8; 4]) {
            for y in rect.y..(rect.y + rect.height) {
                for x in rect.x..(rect.x + rect.width) {
                    let off = ((y * width + x) as usize) * 4;
                    buf[off..off + 4].copy_from_slice(&bgra);
                }
            }
        }

        fn send_backpressure_acks(tx: &std::sync::mpsc::Sender<Bytes>) {
            // Two `FeedbackAck` datagrams with `decode_queue_depth = 6` raise `UspCc`'s
            // `recommended_fps_divisor` from 1 -> 2 so every odd capture is skipped.
            for seq in 1u16..=2 {
                let ack = FeedbackAck {
                    highest_packet_seq: seq,
                    decode_queue_depth: 6,
                    flags: FeedbackFlags::NONE,
                    echo_capture_ts_us: u32::from(seq) * 1_000,
                    sack_bitmap: u64::MAX,
                    owd_gradient_us: 0,
                    ltr_frame_id: 0,
                    ltr_slot_id: 0xFF,
                    recv_rate_kbps: 20_000,
                };
                let mut pkt = vec![0u8; HEADER_LEN + FEEDBACK_ACK_LEN];
                let hdr = PacketHeader::new(
                    PacketType::FeedbackAck,
                    PacketFlags::EMPTY,
                    0,
                    0,
                    0,
                    CodecMode::RawControl,
                    seq,
                    u32::from(seq),
                    0,
                    1,
                    0,
                    u32::from(seq) * 1_000,
                );
                encode_header_into(&hdr, &mut pkt[..HEADER_LEN]).unwrap();
                encode_feedback_ack_into(&ack, &mut pkt[HEADER_LEN..]).unwrap();
                tx.send(Bytes::from(pkt)).unwrap();
            }
        }

        #[derive(Debug)]
        struct ScriptedCapture {
            frames: std::collections::VecDeque<CapturedFrame>,
            idle_timeouts_before_stop: usize,
            stop: Arc<AtomicBool>,
        }
        impl VideoCaptureSource for ScriptedCapture {
            fn start(&mut self) -> HwResult<()> {
                Ok(())
            }
            fn stop(&mut self) -> HwResult<()> {
                Ok(())
            }
            fn is_running(&self) -> bool {
                !self.stop.load(Ordering::Relaxed)
            }
            fn next_frame(&mut self, _: Duration) -> HwResult<CapturedFrame> {
                if let Some(frame) = self.frames.pop_front() {
                    return Ok(frame);
                }
                if self.idle_timeouts_before_stop > 0 {
                    self.idle_timeouts_before_stop -= 1;
                    return Err(HwError::Timeout("static idle".into()));
                }
                self.stop.store(true, Ordering::Relaxed);
                Err(HwError::Timeout("done".into()))
            }
        }

        const W: u32 = 128;
        const H: u32 = 64;
        let bg = [0x20u8, 0x20, 0x20, 0xFF];
        let r0 = DirtyRect::new(0, 32, 16, 16);
        let r1 = DirtyRect::new(0, 0, 32, 32);
        let r2 = DirtyRect::new(64, 0, 32, 32);
        let r0_color = [0xCCu8, 0x88, 0x11, 0xFF];
        let r1_color = [0x00u8, 0x00, 0xEE, 0xFF];
        let r2_color = [0x00u8, 0xDD, 0x00, 0xFF];

        let run_case = |include_second_edit: bool, idle_timeouts: usize| -> (Vec<u8>, u64, u32) {
            let (a_tx, b_rx) = std::sync::mpsc::channel();
            let (b_tx, a_rx) = std::sync::mpsc::channel();
            send_backpressure_acks(&b_tx);

            let wire = |tx, rx, name| -> Arc<dyn MediaDatagramTransport> {
                Arc::new(QuicDatagramFallback::new(
                    LoopWire {
                        tx,
                        rx: OrderedMutex::new(rx, LockRank::LEAF, name),
                    },
                    QuicDatagramConfig::default(),
                    None,
                ))
            };
            // Keep `sender_wire` alive past `run_sender_loop` so both channel endpoints stay open
            // while `receiver.poll_frame` drains buffered frames and emits feedback ACKs.
            let sender_wire = wire(a_tx, a_rx, "bp_test::a_rx");
            let mut scfg = SenderConfig::new(W, H, 240, StreamMode::SharpDesktop);
            scfg.max_fec_parity_m = 0;
            let mut sender =
                UspSender::with_transport(scfg, Arc::clone(&sender_wire), None, None).unwrap();
            let ack_count = sender.poll_feedback().expect("poll backpressure ACKs");
            assert_eq!(
                ack_count, 2,
                "sender must ingest both backpressure FeedbackAcks"
            );
            assert_eq!(
                sender.recommended_fps_divisor(),
                2,
                "decode_queue_depth=6 must activate fps divisor = 2"
            );
            let mut rcfg = ReceiverConfig::new(W, H, 240, StreamMode::SharpDesktop);
            rcfg.max_symbol_bytes = 1500;
            rcfg.reassembler_slots = 16;
            let mut receiver =
                UspReceiver::with_transport(rcfg, wire(b_tx, b_rx, "bp_test::b_rx"), None).unwrap();

            // F1: initial keyframe (always sent; clears `pending_hybrid_keyframe`).
            // F2: first post-keyframe delta (`decode_skip_counter == 0` -> sent, counter -> 1).
            // F3: edit R1 (`decode_skip_counter == 1`, divisor == 2 -> SKIPPED!).
            // F4 (optional): disjoint edit R2 (`dirty_rects = [R2]` ONLY, counter == 2 -> sent).
            let mut base = bg.repeat((W * H) as usize);
            let f1 = CapturedFrame {
                frame_id: 1,
                capture_ts_us: 1_000,
                width: W,
                height: H,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: Vec::new(),
                move_rects: Vec::new(),
                surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base.clone()).unwrap()),
                is_idle: false,
            };
            paint_rect(&mut base, W, r0, r0_color);
            let f2 = CapturedFrame {
                frame_id: 2,
                capture_ts_us: 2_000,
                width: W,
                height: H,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: vec![r0],
                move_rects: Vec::new(),
                surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base.clone()).unwrap()),
                is_idle: false,
            };
            paint_rect(&mut base, W, r1, r1_color);
            let f3 = CapturedFrame {
                frame_id: 3,
                capture_ts_us: 3_000,
                width: W,
                height: H,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: vec![r1],
                move_rects: Vec::new(),
                surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base.clone()).unwrap()),
                is_idle: false,
            };
            let mut queue = std::collections::VecDeque::from([f1, f2, f3]);
            if include_second_edit {
                paint_rect(&mut base, W, r2, r2_color);
                let f4 = CapturedFrame {
                    frame_id: 4,
                    capture_ts_us: 4_000,
                    width: W,
                    height: H,
                    pixel_format: PixelFormat::Bgra8,
                    // Disjoint dirty rect reporting ONLY R2 (simulating DXGI after R1 was skipped).
                    dirty_rects: vec![r2],
                    move_rects: Vec::new(),
                    surface: Arc::new(CpuFrameSurface::from_bgra(W, H, base).unwrap()),
                    is_idle: false,
                };
                queue.push_back(f4);
            }

            let stop = Arc::new(AtomicBool::new(false));
            let capture = ScriptedCapture {
                frames: queue,
                idle_timeouts_before_stop: idle_timeouts,
                stop: Arc::clone(&stop),
            };
            run_sender_loop(
                W,
                H,
                0,
                240,
                Box::new(capture),
                None,
                None,
                sender,
                &stop,
                None,
                None,
                Some(&|err| panic!("unexpected sender error: {err}")),
            );

            let mut last_capture_ts_us = 0u32;
            while let Ok(Some(frame)) = receiver.poll_frame(Duration::from_millis(20)) {
                if let ReceivedFrame::Desktop { capture_ts_us, .. } = frame {
                    last_capture_ts_us = capture_ts_us;
                }
            }
            let completed = receiver.stats().frames_completed;
            let fb = receiver
                .compositor()
                .expect("compositor")
                .framebuffer()
                .to_vec();
            (fb, completed, last_capture_ts_us)
        };

        let px_at = |fb: &[u8], x: u32, y: u32| -> [u8; 4] {
            let off = ((y * W + x) as usize) * 4;
            [fb[off], fb[off + 1], fb[off + 2], fb[off + 3]]
        };

        // Control: verify F3 (edit R1) is genuinely skipped under decode backpressure before idle retry.
        let (fb_skipped_only, count_skipped_only, last_ts_skipped) = run_case(false, 0);
        assert_eq!(
            count_skipped_only, 2,
            "F3 must genuinely be skipped under decode backpressure (only F1 + F2 sent)"
        );
        assert_eq!(last_ts_skipped, 2_000);
        assert_eq!(px_at(&fb_skipped_only, 8, 8), bg);

        // Case 1: Two disjoint edits (F3=R1 skipped under decode backpressure, F4=R2 submitted next
        // with dirty_rects=[R2] only) -> only 3 frames transmitted (F1 + F2 + F4), yet BOTH R1 and
        // R2 arrive intact on the receiver!
        let (fb_disjoint, count_disjoint, last_ts_disjoint) = run_case(true, 0);
        assert_eq!(
            count_disjoint, 3,
            "F3 must be skipped while F4 carries both R1 and R2 (expected F1 + F2 + F4)"
        );
        assert_eq!(last_ts_disjoint, 4_000, "final delivered frame must be F4");
        assert_eq!(px_at(&fb_disjoint, 4, 36), r0_color);
        assert_eq!(
            px_at(&fb_disjoint, 8, 8),
            r1_color,
            "skipped dirty region R1 must NOT be lost when followed by disjoint edit R2"
        );
        assert_eq!(
            px_at(&fb_disjoint, 72, 8),
            r2_color,
            "second disjoint edit R2 must arrive intact"
        );
        assert_eq!(px_at(&fb_disjoint, 96, 48), bg);

        // Case 2: Skipped non-idle edit F3 (R1) followed by static idle timeouts -> deferred
        // recovery transmits cached F3 on timeout so R1 never stays permanently stale!
        let (fb_idle, count_idle, last_ts_idle) = run_case(false, 2);
        assert_eq!(
            count_idle, 3,
            "static idle timeout must recover skipped edit F3 (F1 + F2 + recovered F3)"
        );
        assert_eq!(last_ts_idle, 3_000, "recovered frame must be skipped F3");
        assert_eq!(px_at(&fb_idle, 4, 36), r0_color);
        assert_eq!(
            px_at(&fb_idle, 8, 8),
            r1_color,
            "skipped edit R1 must recover cleanly on subsequent static idle"
        );
        assert_eq!(px_at(&fb_idle, 96, 48), bg);
    }

    #[test]
    fn viewer_presentation_mode_overrides_gpu_preference_for_cpu_fallback_and_portrait() {
        assert_eq!(pack_viewer_presentation(None), 0);
        assert_eq!(unpack_viewer_presentation(0), None);

        let gpu_packed = pack_viewer_presentation(Some(UspViewerPresentation::NativeGpuLayer));
        assert_eq!(
            unpack_viewer_presentation(gpu_packed),
            Some(UspViewerPresentation::NativeGpuLayer)
        );
        assert_eq!(unpack_viewer_target_px(gpu_packed), None);

        let cpu_packed = pack_viewer_presentation(Some(UspViewerPresentation::CpuScaled {
            width: 540,
            height: 1200,
        }));
        assert_eq!(
            unpack_viewer_presentation(cpu_packed),
            Some(UspViewerPresentation::CpuScaled {
                width: 540,
                height: 1200,
            })
        );
        assert_eq!(unpack_viewer_target_px(cpu_packed), Some((540, 1200)));

        // Explicit CpuScaled overrides macOS `default_prefer_gpu = true` so portrait phone cards
        // and unavailable/failed CALayers scale off the UI thread instead of sending `gpu_surface`.
        assert_eq!(
            resolve_receiver_presentation(
                Some(UspViewerPresentation::CpuScaled {
                    width: 540,
                    height: 1200,
                }),
                true,
                1080,
                2400,
            ),
            (false, Some((540, 1200)))
        );
        // Even at 1:1 source size, explicit CpuScaled still disables `gpu_surface`.
        assert_eq!(
            resolve_receiver_presentation(
                Some(UspViewerPresentation::CpuScaled {
                    width: 1080,
                    height: 2400,
                }),
                true,
                1080,
                2400,
            ),
            (false, None)
        );
        // Explicit NativeGpuLayer preserves zero-copy GPU surface when host supports it.
        assert_eq!(
            resolve_receiver_presentation(
                Some(UspViewerPresentation::NativeGpuLayer),
                true,
                3840,
                2160,
            ),
            (true, None)
        );
        assert_eq!(
            resolve_receiver_presentation(
                Some(UspViewerPresentation::NativeGpuLayer),
                false,
                3840,
                2160,
            ),
            (false, None)
        );
        // Unset (`None`) defers to host default without forcing CPU scaling.
        assert_eq!(
            resolve_receiver_presentation(None, true, 3840, 2160),
            (true, None)
        );
        assert_eq!(
            resolve_receiver_presentation(None, false, 3840, 2160),
            (false, None)
        );
    }

    #[test]
    fn viewer_presentation_owner_prevents_stale_session_clear_from_wiping_active_viewer() {
        let owner_a = allocate_usp_viewer_presentation_owner();
        let owner_b = allocate_usp_viewer_presentation_owner();
        assert_ne!(owner_a, 0);
        assert_ne!(owner_b, 0);
        assert_ne!(owner_a, owner_b);

        let pres_a = UspViewerPresentation::CpuScaled {
            width: 800,
            height: 450,
        };
        let pres_b = UspViewerPresentation::CpuScaled {
            width: 1280,
            height: 720,
        };

        set_usp_viewer_presentation_for_owner(owner_a, pres_a);
        assert_eq!(usp_viewer_presentation(), Some(pres_a));
        assert_eq!(usp_viewer_target_px(), Some((800, 450)));

        // Session B takes ownership before session A's delayed stop arrives.
        set_usp_viewer_presentation_for_owner(owner_b, pres_b);
        assert_eq!(usp_viewer_presentation(), Some(pres_b));

        // Stale clear from owner A (and zero owner) must be no-ops!
        clear_usp_viewer_presentation_for_owner(owner_a);
        clear_usp_viewer_presentation_for_owner(0);
        assert_eq!(
            usp_viewer_presentation(),
            Some(pres_b),
            "stale clear from prior session must never wipe active viewer's presentation"
        );
        assert_eq!(usp_viewer_target_px(), Some((1280, 720)));

        // Clearing active owner B resets cleanly.
        clear_usp_viewer_presentation_for_owner(owner_b);
        assert_eq!(usp_viewer_presentation(), None);
        assert_eq!(usp_viewer_target_px(), None);
    }

    #[test]
    fn rgba_scale_scratch_persistent_pool_reuses_workers_across_repeated_4k_frames() {
        const SRC_W: u32 = 3840;
        const SRC_H: u32 = 2160;
        const PIXELS: usize = (SRC_W as usize) * (SRC_H as usize);
        const ITERS: usize = 6;

        // Synthetic 4K BGRA gradient (fast deterministic fill).
        let mut bgra = vec![0u8; PIXELS * 4];
        for y in 0..SRC_H as usize {
            let g = ((y * 255) / (SRC_H as usize - 1)) as u8;
            let row = &mut bgra[y * (SRC_W as usize) * 4..(y + 1) * (SRC_W as usize) * 4];
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let r = ((x * 255) / (SRC_W as usize - 1)) as u8;
                *px = [0x40, g, r, 0x00];
            }
        }

        let mut rgba_arc = Arc::new(vec![0u8; PIXELS * 4]);
        let mut scratch = RgbaScaleScratch::new();
        assert_eq!(scratch.worker_spawn_count(), 0);

        let mut dst_win = vec![0u8; 1120 * 630 * 4];
        let mut dst_1080 = vec![0u8; 1920 * 1080 * 4];

        // Warmup: convert BGRA->RGBA and scale both exact 2:1 (4K->1080p) and >2x box+bilinear
        // (4K->1120x630), initializing the persistent worker pool once.
        for _ in 0..2 {
            bgra_to_rgba_opaque_into(&bgra, Arc::make_mut(&mut rgba_arc).as_mut_slice());
            scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_win, 1120, 630);
            scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_1080, 1920, 1080);
        }
        let spawned_after_warmup = scratch.worker_spawn_count();
        let fingerprint_after_warmup = scratch.scratch_buffer_fingerprint();
        let rgba_ptr_after_warmup = rgba_arc.as_ptr();
        let avail_cores =
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        if avail_cores > 1 {
            assert!(
                (1..=MAX_SCALE_WORKERS).contains(&spawned_after_warmup),
                "expected 1..={MAX_SCALE_WORKERS} persistent pool workers on {avail_cores}-core host, got {spawned_after_warmup}"
            );
        }

        // Steady-state repeated 4K conversions: zero new threads created and zero buffer
        // reallocations across all frames (task/range arrays live on the stack).
        let t0 = Instant::now();
        for _ in 0..ITERS {
            bgra_to_rgba_opaque_into(&bgra, Arc::make_mut(&mut rgba_arc).as_mut_slice());
            scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_win, 1120, 630);
            scratch.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut dst_1080, 1920, 1080);
            assert_eq!(Arc::strong_count(&rgba_arc), 1);
            assert_eq!(rgba_arc.as_ptr(), rgba_ptr_after_warmup);
        }
        let elapsed = t0.elapsed();
        assert_eq!(
            scratch.worker_spawn_count(),
            spawned_after_warmup,
            "steady-state 4K scaling must reuse persistent workers with zero per-frame thread creation"
        );
        assert_eq!(
            scratch.scratch_buffer_fingerprint(),
            fingerprint_after_warmup,
            "steady-state 4K box+bilinear passes must reuse all scratch & worker buffers with zero reallocations"
        );
        assert!(
            elapsed < Duration::from_secs(30),
            "repeated 4K conversion/scaling unexpectedly slow: {elapsed:?}"
        );

        // Verify bit-exact equivalence against single-threaded reference for both target sizes.
        let mut single = RgbaScaleScratch::single_threaded();
        let mut ref_win = vec![0u8; dst_win.len()];
        let mut ref_1080 = vec![0u8; dst_1080.len()];
        single.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut ref_win, 1120, 630);
        single.scale_rgba_opaque_arc_into(&rgba_arc, SRC_W, SRC_H, &mut ref_1080, 1920, 1080);
        assert_eq!(
            dst_win, ref_win,
            "persistent pool 4K->1120x630 must match single-threaded ref"
        );
        assert_eq!(
            dst_1080, ref_1080,
            "persistent pool 4K->1080p must match single-threaded ref"
        );
        assert_eq!(&dst_win[..4], &[0, 0, 0x40, 0xFF]);
        let win_last = dst_win.len() - 4;
        assert_eq!(&dst_win[win_last..], &[255, 255, 0x40, 0xFF]);
    }

    #[test]
    fn rx_frame_stall_ignores_normal_video_to_settle_debounce_but_catches_real_stalls() {
        // Intentional `Video -> Desktop/SettleRefine` debounce gap (~120-220 ms) must not fire.
        assert!(!should_trigger_rx_frame_stall(120_388, 12, false, true));
        assert!(!should_trigger_rx_frame_stall(220_000, 12, false, true));
        // Severe >= 300 ms delay even on a settle transition still fires.
        assert!(should_trigger_rx_frame_stall(320_000, 12, false, true));
        // Active video-to-video or desktop-to-desktop stalls >= 120 ms still fire.
        assert!(should_trigger_rx_frame_stall(125_000, 5, false, false));
        assert!(should_trigger_rx_frame_stall(140_000, 5, true, true));
        // Idle wakes >= 2s or insufficient active warmup frames never fire.
        assert!(!should_trigger_rx_frame_stall(2_100_000, 20, false, false));
        assert!(!should_trigger_rx_frame_stall(150_000, 4, false, false));
    }

    #[test]
    fn sender_rtt_p99_falls_back_to_rolling_window_when_transport_histogram_empty() {
        let mut window = VecDeque::new();
        assert_eq!(
            resolve_sender_rtt_p99_us(15_400, 11_000, &mut window),
            15_400
        );
        assert!(window.is_empty());

        for rtt in [10_000, 11_000, 12_000, 21_500, 10_500] {
            let _ = resolve_sender_rtt_p99_us(0, rtt, &mut window);
        }
        assert_eq!(resolve_sender_rtt_p99_us(0, 11_200, &mut window), 21_500);
    }

    #[test]
    fn opaque_guaranteed_scaled_surface_skips_redundant_alpha_scan() {
        #[derive(Debug)]
        struct OpaqueMockSurface;
        impl unbezel_stream_hw::FrameSurface for OpaqueMockSurface {
            fn width(&self) -> u32 {
                64
            }
            fn height(&self) -> u32 {
                36
            }
            fn pixel_format(&self) -> PixelFormat {
                PixelFormat::Bgra8
            }
            fn native_handle(&self) -> unbezel_stream_hw::NativeSurfaceHandle {
                unbezel_stream_hw::NativeSurfaceHandle::CpuBuffer
            }
            fn read_bgra_into(&self, _dst: &mut [u8]) -> HwResult<()> {
                panic!("full-res readback must not run when scaled readback succeeds");
            }
            fn read_rgba_scaled_into(
                &self,
                dst_w: u32,
                dst_h: u32,
                dst: &mut [u8],
            ) -> HwResult<bool> {
                let len = (dst_w as usize) * (dst_h as usize) * 4;
                for px in dst[..len].as_chunks_mut::<4>().0 {
                    // Use sentinel alpha 0xFE to verify `force_rgba_opaque_in_place` was skipped.
                    *px = [0x11, 0x22, 0x33, 0xFE];
                }
                Ok(true)
            }
            fn read_rgba_scaled_guarantees_opaque(&self) -> bool {
                true
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let mut pool = RgbaFramePool::new();
        let mut src_scratch = Arc::new(Vec::new());
        let mut scale_scratch = RgbaScaleScratch::default();
        let (buf, rw, rh) = read_surface_rgba_for_viewer(
            &OpaqueMockSurface,
            64,
            36,
            Some((32, 18)),
            None,
            None,
            &mut pool,
            &mut src_scratch,
            &mut scale_scratch,
        );
        assert_eq!((rw, rh), (32, 18));
        assert_eq!(&buf.unwrap()[..4], &[0x11, 0x22, 0x33, 0xFE]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn paced_quic_sender_transport_tx_bytes_matches_wire_and_excludes_shutdown_drops() {
        use unbezel_stream::{HybridFrameView, HybridPixelFormat, SenderConfig};
        use unbezel_stream_transport::QuicDatagramBackend;

        #[derive(Debug)]
        struct RecordingQuicBackend {
            sent_wire_bytes: Arc<AtomicU64>,
            sent_packets: Arc<AtomicU64>,
            closed: Arc<AtomicBool>,
        }

        impl QuicDatagramBackend for RecordingQuicBackend {
            fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
                if self.closed.load(Ordering::Acquire) {
                    return Err(TransportError::Closed);
                }
                self.sent_wire_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                self.sent_packets.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }

            fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
                Ok(None)
            }

            fn recv_datagram_timeout(&self, timeout: Duration) -> Result<Option<Bytes>, TransportError> {
                std::thread::sleep(timeout.min(Duration::from_millis(5)));
                Ok(None)
            }

            fn max_datagram_size(&self) -> usize {
                1_200
            }

            fn peer_addr(&self) -> SocketAddr {
                SocketAddr::from((Ipv4Addr::LOCALHOST, 44_780))
            }

            fn close(&self) {
                self.closed.store(true, Ordering::Release);
            }
        }

        let make_sender = |pace_bps: u64, burst_us: u64| {
            let sent_wire_bytes = Arc::new(AtomicU64::new(0));
            let sent_packets = Arc::new(AtomicU64::new(0));
            let backend = RecordingQuicBackend {
                sent_wire_bytes: Arc::clone(&sent_wire_bytes),
                sent_packets: Arc::clone(&sent_packets),
                closed: Arc::new(AtomicBool::new(false)),
            };
            let pacer = Arc::new(MicrosecondPacer::new(pace_bps, burst_us));
            let tx_cfg =
                QuicPacedTxConfig::with_microsecond_pacer(128, Arc::clone(&pacer), 0);
            let transport: Arc<dyn MediaDatagramTransport> = Arc::new(
                QuicDatagramFallback::new_paced(
                    backend,
                    QuicDatagramConfig {
                        pool_capacity: 128,
                        pool_buf_size: 1_400,
                    },
                    None,
                    tx_cfg,
                ),
            );
            let cfg = SenderConfig::new(64, 64, 30, StreamMode::SharpDesktop);
            let sender = UspSender::with_transport(cfg, transport, Some(pacer), None)
                .expect("create paced QUIC UspSender");
            (sender, sent_wire_bytes, sent_packets)
        };

        // 1. Successful unencrypted-inner QUIC transmission: `transport.tx_bytes` matches exact
        // wire datagrams sent, whereas `wire_bytes_sent` overcounts by 16B AEAD tag per packet.
        let (mut fast_sender, fast_wire, fast_pkts) = make_sender(100_000_000, 4_000);
        let bgra = vec![0x7Fu8; 64 * 64 * 4];
        let view = HybridFrameView::new(&bgra, 64, 64, HybridPixelFormat::Bgra8).unwrap();
        fast_sender
            .send_desktop_frame(view, &[], 100_000)
            .expect("send frame");
        let wait_start = Instant::now();
        while fast_sender.transport().tx_queue_len() > 0 && wait_start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(2));
        }
        fast_sender.shutdown();
        let fast_stats = fast_sender.stats();
        let actual_fast_wire = fast_wire.load(Ordering::Relaxed);
        assert!(actual_fast_wire > 0 && fast_pkts.load(Ordering::Relaxed) > 0);
        assert_eq!(
            fast_stats.transport.tx_bytes, actual_fast_wire,
            "transport.tx_bytes must match actual QUIC datagram bytes transmitted"
        );
        assert!(
            fast_stats.wire_bytes_sent > fast_stats.transport.tx_bytes,
            "packetizer wire_bytes_sent includes 16B AEAD overhead absent on inner-plaintext QUIC"
        );

        // 2. Slow paced QUIC with queued packets discarded on shutdown: discarded queue items must
        // NEVER inflate post-shutdown `transport.tx_bytes`.
        let (mut slow_sender, slow_wire, _) = make_sender(8_000, 0);
        let mut frame = vec![0u8; 64 * 64 * 4];
        for i in 0..8u8 {
            for (idx, chunk) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                chunk[0] = ((idx as u8).wrapping_mul(37)).wrapping_add(i.wrapping_mul(29));
                chunk[1] = ((idx as u8).wrapping_mul(73)).wrapping_add(i.wrapping_mul(13));
                chunk[2] = ((idx as u8).wrapping_mul(19)).wrapping_add(i.wrapping_mul(53));
                chunk[3] = 0xFF;
            }
            let view = HybridFrameView::new(&frame, 64, 64, HybridPixelFormat::Bgra8).unwrap();
            let _ = slow_sender.send_desktop_frame(view, &[], 200_000 + u32::from(i) * 33_333);
        }
        assert!(
            slow_sender.transport().tx_queue_len() > 0,
            "slow pacer must leave queued packets pending before shutdown"
        );
        slow_sender.shutdown();
        let slow_stats = slow_sender.stats();
        let actual_slow_wire = slow_wire.load(Ordering::Relaxed);
        assert_eq!(
            slow_stats.transport.tx_bytes, actual_slow_wire,
            "post-shutdown transport.tx_bytes must exclude queued packets discarded on shutdown"
        );
        assert!(
            slow_stats.transport.tx_bytes < slow_stats.wire_bytes_sent,
            "discarded queued packets must not inflate transport.tx_bytes"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sender_loops_commit_final_traffic_and_preserve_error_reason_on_fatal_failure() {
        use unbezel_platform::{EncodedVideoFrame, PlatformError};
        use unbezel_stream::SenderConfig;
        use unbezel_stream_transport::QuicDatagramBackend;

        #[derive(Debug)]
        struct CountingQuicBackend {
            sent_wire_bytes: Arc<AtomicU64>,
            closed: Arc<AtomicBool>,
        }
        impl QuicDatagramBackend for CountingQuicBackend {
            fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
                if self.closed.load(Ordering::Acquire) {
                    return Err(TransportError::Closed);
                }
                self.sent_wire_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                Ok(())
            }
            fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
                Ok(None)
            }
            fn recv_datagram_timeout(&self, timeout: Duration) -> Result<Option<Bytes>, TransportError> {
                std::thread::sleep(timeout.min(Duration::from_millis(2)));
                Ok(None)
            }
            fn max_datagram_size(&self) -> usize {
                1_200
            }
            fn peer_addr(&self) -> SocketAddr {
                SocketAddr::from((Ipv4Addr::LOCALHOST, 44_781))
            }
            fn close(&self) {
                self.closed.store(true, Ordering::Release);
            }
        }

        #[derive(Debug)]
        struct OneFrameThenFailCapture {
            emitted: bool,
        }
        impl VideoCaptureSource for OneFrameThenFailCapture {
            fn start(&mut self) -> HwResult<()> {
                Ok(())
            }
            fn stop(&mut self) -> HwResult<()> {
                Ok(())
            }
            fn next_frame(&mut self, _timeout: Duration) -> HwResult<CapturedFrame> {
                if !self.emitted {
                    self.emitted = true;
                    return Ok(CapturedFrame {
                        frame_id: 1,
                        capture_ts_us: monotonic_now_us(),
                        width: 64,
                        height: 64,
                        pixel_format: PixelFormat::Bgra8,
                        dirty_rects: Vec::new(),
                        move_rects: Vec::new(),
                        surface: Arc::new(CpuFrameSurface::from_bgra(
                            64,
                            64,
                            vec![0x5Au8; 64 * 64 * 4],
                        )?),
                        is_idle: false,
                    });
                }
                Err(HwError::PermissionDenied("screen recording revoked".into()))
            }
            fn is_running(&self) -> bool {
                true
            }
        }

        #[derive(Debug)]
        struct OneIdrThenRotateHandle {
            emitted: bool,
        }
        impl EncodedVideoStreamHandle for OneIdrThenRotateHandle {
            fn negotiated_codec(&self) -> EncodedVideoCodec {
                EncodedVideoCodec::H264
            }
            fn negotiated_dimensions(&self) -> (u32, u32) {
                (64, 64)
            }
            fn next_frame(
                &mut self,
                _timeout: Duration,
            ) -> Result<Option<EncodedVideoFrame>, PlatformError> {
                if !self.emitted {
                    self.emitted = true;
                    return Ok(Some(EncodedVideoFrame {
                        codec: EncodedVideoCodec::H264,
                        width: 64,
                        height: 64,
                        pts_us: 16_666,
                        is_keyframe: true,
                        annex_b: vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21],
                    }));
                }
                Ok(Some(EncodedVideoFrame {
                    codec: EncodedVideoCodec::H264,
                    width: 128,
                    height: 64,
                    pts_us: 33_332,
                    is_keyframe: true,
                    annex_b: vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21],
                }))
            }
            fn request_keyframe(&self) {}
            fn set_bitrate(&self, _bitrate_bps: u32) {}
            fn stop(&mut self) {}
        }

        let make_direct_sender = || {
            let sent_wire_bytes = Arc::new(AtomicU64::new(0));
            let backend = CountingQuicBackend {
                sent_wire_bytes: Arc::clone(&sent_wire_bytes),
                closed: Arc::new(AtomicBool::new(false)),
            };
            let transport: Arc<dyn MediaDatagramTransport> = Arc::new(QuicDatagramFallback::new(
                backend,
                QuicDatagramConfig {
                    pool_capacity: 64,
                    pool_buf_size: 1_400,
                },
                None,
            ));
            let cfg = SenderConfig::new(64, 64, 30, StreamMode::SharpDesktop);
            let sender = UspSender::with_transport(cfg, transport, None, None)
                .expect("create UspSender");
            (sender, sent_wire_bytes)
        };

        // 1. Standard `run_sender_loop`: emit 1 frame then hit fatal PermissionDenied before
        //    any 1-second sample fires. Final wire bytes MUST reach lifetime & per-peer totals
        //    AND the error reason MUST be preserved on the stopped diagnostics record.
        let diag = UspDiagnosticsRegistry::new();
        diag.register_stream(UspStreamDiagnostics {
            role: "sender".to_owned(),
            peer_id: "viewer-std".to_owned(),
            session_id: 501,
            transport: "QUIC".to_owned(),
            ..UspStreamDiagnostics::default()
        });
        let (sender_std, wire_std) = make_direct_sender();
        let stop_std = AtomicBool::new(false);
        let cb_called = Arc::new(AtomicBool::new(false));
        let cb_called_clone = Arc::clone(&cb_called);
        let reason_std = run_sender_loop(
            64,
            64,
            MAX_STREAM_WIDTH,
            30,
            Box::new(OneFrameThenFailCapture { emitted: false }),
            None,
            None,
            sender_std,
            &stop_std,
            None,
            Some((&diag, 501, "viewer-std", None)),
            Some(&move |_| {
                cb_called_clone.store(true, Ordering::Release);
            }),
        );
        diag.mark_stream_stopped("sender", 501, reason_std.clone());

        assert!(cb_called.load(Ordering::Acquire));
        assert!(
            reason_std
                .as_deref()
                .is_some_and(|r| r.contains("missing_os_permission")),
            "unexpected std stop reason: {reason_std:?}"
        );
        let expected_std_wire = wire_std.load(Ordering::Relaxed);
        assert!(expected_std_wire > 0, "first frame must have emitted wire bytes");
        let streams_after_std = diag.snapshot_streams();
        let rec_std = streams_after_std
            .iter()
            .find(|s| s.session_id == 501)
            .expect("std sender record");
        assert!(!rec_std.active);
        assert_eq!(rec_std.stop_reason, reason_std);
        assert_eq!(rec_std.tx_bytes, expected_std_wire);

        // 2. External encoded `run_external_encoded_sender_loop`: emit 1 IDR frame then trigger
        //    orientation change before any 1-second sample fires.
        diag.register_stream(UspStreamDiagnostics {
            role: "sender".to_owned(),
            peer_id: "viewer-ext".to_owned(),
            session_id: 502,
            transport: "Relay".to_owned(),
            relayed: true,
            ..UspStreamDiagnostics::default()
        });
        let (sender_ext, wire_ext) = make_direct_sender();
        let stop_ext = AtomicBool::new(false);
        let ext_cb_called = Arc::new(AtomicBool::new(false));
        let ext_cb_clone = Arc::clone(&ext_cb_called);
        let reason_ext = run_external_encoded_sender_loop(
            502,
            "viewer-ext",
            64,
            64,
            Box::new(OneIdrThenRotateHandle { emitted: false }),
            sender_ext,
            &stop_ext,
            Instant::now(),
            &diag,
            None,
            &move |_| {
                ext_cb_clone.store(true, Ordering::Release);
            },
        );
        diag.mark_stream_stopped("sender", 502, reason_ext.clone());

        assert!(ext_cb_called.load(Ordering::Acquire));
        assert_eq!(reason_ext.as_deref(), Some("orientation_changed"));
        let expected_ext_wire = wire_ext.load(Ordering::Relaxed);
        assert!(expected_ext_wire > 0, "external IDR frame must have emitted wire bytes");

        let streams = diag.snapshot_streams();
        let rec_ext = streams
            .iter()
            .find(|s| s.session_id == 502)
            .expect("external sender record");
        assert!(!rec_ext.active);
        assert_eq!(rec_ext.stop_reason.as_deref(), Some("orientation_changed"));
        assert_eq!(rec_ext.tx_bytes, expected_ext_wire);

        let traffic = diag.snapshot_traffic();
        assert_eq!(traffic.total.tx_bytes, expected_std_wire + expected_ext_wire);
        assert_eq!(traffic.total.direct_bytes, expected_std_wire);
        assert_eq!(traffic.total.relay_bytes, expected_ext_wire);
        let std_peer = traffic
            .peers
            .iter()
            .find(|p| p.peer_id == "viewer-std")
            .expect("viewer-std bucket");
        assert_eq!(std_peer.totals.tx_bytes, expected_std_wire);
        let ext_peer = traffic
            .peers
            .iter()
            .find(|p| p.peer_id == "viewer-ext")
            .expect("viewer-ext bucket");
        assert_eq!(ext_peer.totals.tx_bytes, expected_ext_wire);
    }
}
