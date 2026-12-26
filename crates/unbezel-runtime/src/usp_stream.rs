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
    collections::HashMap,
    io::Cursor,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use unbezel_platform::ScreenCapture;
use unbezel_proto::{
    ControlMessage, DeviceId, DisplaySpec, ImageFormat, ScreenCaptureRequest, decode_frame,
    encode_frame,
};
use unbezel_stream::{
    BitDepth, ChromaFormat, CodecMode, MediaDatagramTransport, PollMode, ReceivedFrame,
    ReceiverConfig, SenderConfig, SessionCredentials, StreamAccept, StreamCapabilities, StreamMode,
    StreamOffer, TransportMode, UspReceiver, UspSender, VideoCodec, build_stream_offer,
    negotiate_stream_accept, video_codec_to_wire, wire_to_bit_depth, wire_to_chroma,
    wire_to_video_codec,
};
use unbezel_stream_hw::{
    CaptureConfig, CapturedFrame, CpuFrameSurface, DecodeConfig, EncodeConfig,
    HardwareVideoDecoder, HardwareVideoEncoder, HwError, HwResult, PixelFormat,
    SyntheticCaptureSource, VideoCaptureSource, create_hardware_capture, create_hardware_decoder,
    create_hardware_encoder, monotonic_now_us,
};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MicrosecondPacer, MtuConfig, NoopPacer, PacerHook, SAFE_ETHERNET_MTU,
    SessionRole, UdpMediaTransport, UdpTransportConfig,
};
use unbezel_transport::PeerFingerprint;

use crate::{control_writer::PeerControlTx, hub::HubNotification};

/// Re-exported USP streaming mode so downstream crates (e.g. `unbezel-app`) do not need direct
/// `unbezel-stream-proto` imports.
pub use unbezel_stream::StreamMode as UspStreamMode;

/// Maximum serialized control-plane payload size accepted in `StreamOffer` / `StreamAccept`.
const MAX_NEGOTIATION_PAYLOAD_BYTES: usize = 64 * 1024;
/// Negotiation timeout before an unanswered `StreamOffer` is cleaned up.
const OFFER_NEGOTIATION_TTL: Duration = Duration::from_secs(10);
/// Telemetry push cadence (ensures UI metrics stay fresh even during 0-byte static idle periods).
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum consecutive non-timeout capture errors before terminating the sender cleanly.
const MAX_CONSECUTIVE_CAPTURE_ERRORS: u32 = 10;
/// Default upper width cap for USP live streams (native 1080p, 2K, 3440×1440 ultrawide, and 4K).
pub const DEFAULT_USP_MAX_WIDTH: u32 = 3840;
/// Maximum negotiated stream width in pixels.
const MAX_STREAM_WIDTH: u32 = 3840;
/// Maximum negotiated stream height in pixels.
const MAX_STREAM_HEIGHT: u32 = 2160;
/// Minimum negotiated even dimension in pixels.
const MIN_STREAM_DIM: u32 = 64;
/// Pixel threshold (`>= 720p`) above which BGRA8->RGBA8 conversion uses parallel `std::thread::scope` stripes.
const PARALLEL_RGBA_MIN_PIXELS: usize = 1280 * 720;
/// Conservative QUIC datagram MTU ceiling when falling back from raw UDP.
const QUIC_FALLBACK_DEFAULT_MTU: usize = 1200;
/// How long to remember that direct UDP failed for a peer before retrying raw UDP.
const UDP_UNREACHABLE_REMEMBER_TTL: Duration = Duration::from_secs(120);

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
}

impl Default for UspStreamRequest {
    fn default() -> Self {
        Self {
            request_id: 0,
            mode: StreamMode::HybridAdaptive,
            max_width: DEFAULT_USP_MAX_WIDTH,
            target_fps: 60,
        }
    }
}

/// Live USP telemetry snapshot surfaced to the desktop viewer and diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
}

impl StreamTelemetrySnapshot {
    /// Short label for the active datagram transport (`"UDP"` or `"QUIC"`).
    pub const fn transport_label(&self) -> &'static str {
        if self.quic_fallback { "QUIC" } else { "UDP" }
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
    pub logical_width: u32,
    pub logical_height: u32,
    /// Tightly packed opaque RGBA8 pixel data (`width * height * 4` bytes) ready for zero-copy
    /// handoff into `cpui::Bitmap::from_rgba`.
    pub rgba: Arc<[u8]>,
    /// Backward-compatible alias sharing the exact same `Arc<[u8]>` pixel buffer (0 extra bytes /
    /// 0 extra copies) for legacy callers/tests checking `frame.bgra`.
    pub bgra: Arc<[u8]>,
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
}

struct LoopbackCodecs {
    mode: StreamMode,
    codec: CodecMode,
    encoder: Option<Box<dyn HardwareVideoEncoder>>,
    decoder: Option<Box<dyn HardwareVideoDecoder>>,
}

/// Controls whether raw UDP socket binding is attempted first or skipped directly in favor of
/// `TransportMode::QuicDatagramFallback`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UdpBindPolicy {
    /// Attempt raw UDP media bind first; fall back to `QuicDatagramFallback` if UDP binding fails
    /// and a QUIC datagram transport is available.
    PreferRawUdp,
    /// Skip raw UDP bind (e.g. direct UDP known blocked/unreachable) and negotiate
    /// `TransportMode::QuicDatagramFallback` directly.
    QuicFallbackOnly,
}

struct PendingViewerStream {
    request_id: u64,
    session_id: u64,
    peer_id: DeviceId,
    remote_ip: IpAddr,
    creds: SessionCredentials,
    /// Pre-bound 0-RTT direct UDP media socket (`None` when raw UDP failed/skipped and offer
    /// directly requested `TransportMode::QuicDatagramFallback`).
    udp: Option<Arc<UdpMediaTransport>>,
    /// Optional RFC 9221 QUIC datagram fallback transport ready if direct UDP cannot be used.
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    rtt_us: Arc<AtomicU64>,
    deadline: Instant,
    reply: Option<oneshot::Sender<Result<u64, String>>>,
}

struct WorkerHandle {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl WorkerHandle {
    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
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
    worker: WorkerHandle,
}

struct ActiveSenderStream {
    session_id: u64,
    worker: WorkerHandle,
}

/// Tracks active and pending USP live streams inside [`crate::DeskHubRuntime`].
pub(crate) struct UspStreamManager {
    next_session_id: u64,
    pending_viewer: Option<PendingViewerStream>,
    active_viewer: Option<ActiveViewerStream>,
    active_senders: HashMap<DeviceId, ActiveSenderStream>,
    /// Peers for which direct UDP recently failed binding or reachability, prompting immediate
    /// `TransportMode::QuicDatagramFallback` preference until TTL expires or peer reconnects.
    udp_fallback_peers: HashMap<DeviceId, Instant>,
    active_workers: Arc<AtomicUsize>,
    notify_tx: mpsc::UnboundedSender<HubNotification>,
}

impl std::fmt::Debug for UspStreamManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UspStreamManager")
            .field("next_session_id", &self.next_session_id)
            .field("has_pending_viewer", &self.pending_viewer.is_some())
            .field("has_active_viewer", &self.active_viewer.is_some())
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

impl UspStreamManager {
    pub(crate) fn new(notify_tx: mpsc::UnboundedSender<HubNotification>) -> Self {
        Self {
            next_session_id: 1,
            pending_viewer: None,
            active_viewer: None,
            active_senders: HashMap::new(),
            udp_fallback_peers: HashMap::new(),
            active_workers: Arc::new(AtomicUsize::new(0)),
            notify_tx,
        }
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

    /// Updates live QUIC RTT estimates for active/pending remote viewer streams.
    pub(crate) fn observe_peer_rtt(&self, peer_id: &DeviceId, rtt_us: u64) {
        if let Some(ref pending) = self.pending_viewer
            && pending.peer_id == *peer_id
        {
            pending.rtt_us.store(rtt_us, Ordering::Relaxed);
        }
        if let Some(ref active) = self.active_viewer
            && active.target.as_ref() == Some(peer_id)
        {
            active.rtt_us.store(rtt_us, Ordering::Relaxed);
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
    pub(crate) fn start_local_loopback(
        &mut self,
        local_device_id: &DeviceId,
        local_display: DisplaySpec,
        local_fingerprint: &str,
        capture_mode: UspCaptureMode,
        screen_capture: Arc<dyn ScreenCapture>,
        request: UspStreamRequest,
    ) -> Result<StartedLocalStream, String> {
        let prev_remote_stop =
            self.stop_viewer_stream_internal(None, "replaced by local stream", false);
        let session_id = self.alloc_session_id();
        let (width, height, logical_width, logical_height) =
            compute_stream_dimensions(local_display, request.max_width);
        let fps = request.target_fps.clamp(1, 120);

        // Initialize and start capture BEFORE binding sockets so missing OS permissions fail fast.
        let mut capture =
            build_and_start_capture(capture_mode, screen_capture, width, height, fps)?;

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
            poll_timeout: Duration::from_millis(5),
        };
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
        rx_cfg.poll_mode = PollMode::Blocking {
            poll_timeout: Duration::from_millis(5),
        };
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

        let stop = Arc::new(AtomicBool::new(false));
        let rtt_us = Arc::new(AtomicU64::new(350));

        let tx_thread = spawn_sender_worker(SenderWorkerArgs {
            session_id,
            target_width: width,
            target_height: height,
            fps,
            capture,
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

        let rx_thread = match spawn_receiver_worker(ReceiverWorkerArgs {
            request_id: request.request_id,
            session_id,
            target: None,
            mode: effective_mode,
            transport_mode: TransportMode::RawUdp,
            width,
            height,
            logical_width,
            logical_height,
            target_fps: fps,
            receiver,
            rtt_us: Arc::clone(&rtt_us),
            stop: Arc::clone(&stop),
            active_workers: Arc::clone(&self.active_workers),
            notify_tx: self.notify_tx.clone(),
        }) {
            Ok(t) => t,
            Err(err) => {
                stop.store(true, Ordering::Release);
                let _ = tx_thread.join();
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

        self.active_viewer = Some(ActiveViewerStream {
            request_id: request.request_id,
            session_id,
            target: None,
            rtt_us,
            worker: WorkerHandle {
                stop,
                threads: vec![tx_thread, rx_thread],
            },
        });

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
    #[allow(clippy::too_many_lines)]
    pub(crate) fn start_remote_offer_with_transport(
        &mut self,
        params: RemoteOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    ) -> Result<PreparedRemoteOffer, String> {
        let RemoteOfferParams {
            viewer_id,
            target_peer,
            target_display,
            remote_addr,
            remote_cert_fp,
            initial_rtt_us,
            request,
            reply,
        } = params;
        let prev_remote_stop =
            self.stop_viewer_stream_internal(None, "replaced by new stream", false);
        let session_id = self.alloc_session_id();
        let (width, height, _, _) = compute_stream_dimensions(target_display, request.max_width);
        let fps = request.target_fps.clamp(1, 120);

        // Promote to QUIC datagram fallback automatically only when a QUIC fallback transport is
        // actually attached and direct UDP recently failed for this peer.
        let effective_policy = if bind_policy == UdpBindPolicy::PreferRawUdp
            && quic_fallback.is_some()
            && self.should_prefer_quic_fallback(&target_peer, Instant::now())
        {
            UdpBindPolicy::QuicFallbackOnly
        } else {
            bind_policy
        };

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
            let creds = SessionCredentials::new(exporter_secret, usp_session_id, 0)
                .map_err(|e| format!("failed to build USP credentials: {e}"))?;

            let remote_ip = remote_addr.ip();
            let bind_addr = bind_addr_for_peer_ip(remote_ip);
            let resolved = resolve_offer_transport(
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
                quic_fallback.take(),
            )?;

            let mut offer_cfg = SenderConfig::new(width, height, fps, request.mode);
            offer_cfg.initial_mtu = resolved.initial_mtu;
            let mut offer = build_stream_offer(&offer_cfg, &creds, resolved.viewer_udp_port, None)
                .map_err(|e| {
                    shutdown_optional_transports(
                        resolved.udp.clone(),
                        resolved.quic_fallback.clone(),
                    );
                    format!("failed to build USP StreamOffer: {e}")
                })?;
            let mut caps = local_usp_capabilities();
            // Pin offered ciphers strictly to the exact suite already bound into `udp` for 0-RTT RX.
            caps.supported_ciphers = vec![creds.cipher_suite];
            caps.max_mtu = caps.max_mtu.min(resolved.initial_mtu as u16).max(512);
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
            offer_bytes,
        ) = match build {
            Ok(parts) => parts,
            Err(err) => {
                shutdown_optional_transports(None, quic_fallback.take());
                let _ = reply.send(Err(err.clone()));
                return Err(err);
            }
        };

        if fell_back_from_udp {
            self.mark_peer_udp_unreachable(target_peer.clone(), Instant::now());
        }

        self.pending_viewer = Some(PendingViewerStream {
            request_id: request.request_id,
            session_id,
            peer_id: target_peer,
            remote_ip,
            creds,
            udp,
            quic_fallback,
            rtt_us: Arc::new(AtomicU64::new(initial_rtt_us)),
            deadline: Instant::now() + OFFER_NEGOTIATION_TTL,
            reply: Some(reply),
        });

        Ok(PreparedRemoteOffer {
            session_id,
            udp_port: viewer_udp_port,
            offer_bytes,
            prev_remote_stop,
        })
    }

    /// Cancels a pending offer if sending `ControlMessage::StreamOffer` itself failed.
    pub(crate) fn abort_pending_offer(&mut self, session_id: u64, err: String) {
        if self
            .pending_viewer
            .as_ref()
            .is_some_and(|p| p.session_id == session_id)
            && let Some(mut pending) = self.pending_viewer.take()
        {
            shutdown_optional_transports(pending.udp.take(), pending.quic_fallback.take());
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
    #[allow(clippy::too_many_lines)]
    pub(crate) fn handle_incoming_offer_with_transport(
        &mut self,
        params: IncomingOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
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

        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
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
            capture_mode: params.capture_mode,
            screen_capture: params.screen_capture,
        };

        active_workers.fetch_add(1, Ordering::AcqRel);
        let spawn_res = std::thread::Builder::new()
            .name(format!("unbezel-usp-tx-{session_id}"))
            .spawn(move || {
                let _guard = WorkerCountGuard(active_workers);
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
    /// Returns `Ok(true)` when accepted and streaming, `Ok(false)` if stale (caller should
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
            .pending_viewer
            .as_ref()
            .is_some_and(|p| p.session_id == session_id && p.peer_id == *peer_id);
        if !matches_pending {
            return Ok(false);
        }
        let mut pending = self.pending_viewer.take().expect("checked pending");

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
        let fps = u32::from(wire.accept.negotiated_fps).clamp(1, 120);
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
                // Shut down unused QUIC fallback reader if one was staged.
                if let Some(unused_quic) = pending.quic_fallback.take() {
                    shutdown_transport_in_background(unused_quic);
                }
                // Lock UDP peer address to the authenticated peer IP + negotiated sender UDP port.
                udp.set_peer_addr(SocketAddr::new(pending.remote_ip, sender_udp_port));
                udp as Arc<dyn MediaDatagramTransport>
            }
            TransportMode::QuicDatagramFallback => {
                // Close any unused pre-bound UDP socket cleanly so zero sockets leak.
                if let Some(unused_udp) = pending.udp.take() {
                    shutdown_udp_in_background(unused_udp);
                }
                let Some(quic) = pending.quic_fallback.take() else {
                    let err = "quic_fallback_unavailable: peer selected QuicDatagramFallback but no QUIC datagram transport is attached to this session".to_owned();
                    self.fail_pending_viewer(pending, err.clone());
                    return Err(err);
                };
                quic
            }
        };

        let video_decoder = match build_receiver_decoder(
            mode,
            wire.accept.selected_video_codec,
            width,
            height,
            wire.accept.selected_chroma,
            wire.accept.selected_bit_depth,
            wire.accept.hdr_enabled,
        ) {
            Ok(dec) => dec,
            Err(err) => {
                shutdown_transport_in_background(rx_transport);
                self.fail_pending_viewer(pending, err.clone());
                return Err(err);
            }
        };

        let mut rx_cfg = ReceiverConfig::new(width, height, fps, mode);
        rx_cfg.stream_id = pending.creds.stream_id;
        rx_cfg.poll_mode = PollMode::Blocking {
            poll_timeout: Duration::from_millis(5),
        };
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

        let stop = Arc::new(AtomicBool::new(false));
        let rx_thread = match spawn_receiver_worker(ReceiverWorkerArgs {
            request_id,
            session_id,
            target: Some(peer_id.clone()),
            mode,
            transport_mode: selected_transport,
            width,
            height,
            logical_width,
            logical_height,
            target_fps: fps,
            receiver,
            rtt_us: Arc::clone(&pending.rtt_us),
            stop: Arc::clone(&stop),
            active_workers: Arc::clone(&self.active_workers),
            notify_tx: self.notify_tx.clone(),
        }) {
            Ok(t) => t,
            Err(e) => {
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

        self.active_viewer = Some(ActiveViewerStream {
            request_id,
            session_id,
            target: Some(peer_id.clone()),
            rtt_us: pending.rtt_us,
            worker: WorkerHandle {
                stop,
                threads: vec![rx_thread],
            },
        });

        if let Some(reply) = pending.reply.take() {
            let _ = reply.send(Ok(session_id));
        }

        Ok(true)
    }

    fn fail_pending_viewer(&self, mut pending: PendingViewerStream, err: String) {
        shutdown_optional_transports(pending.udp.take(), pending.quic_fallback.take());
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
    ) {
        if self
            .pending_viewer
            .as_ref()
            .is_some_and(|p| p.session_id == session_id && p.peer_id == *peer_id)
            && let Some(pending) = self.pending_viewer.take()
        {
            self.fail_pending_viewer(pending, reason);
        }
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
            .pending_viewer
            .as_ref()
            .is_some_and(|p| p.session_id == session_id && p.peer_id == *peer_id)
            && let Some(mut pending) = self.pending_viewer.take()
        {
            let msg = reason
                .clone()
                .unwrap_or_else(|| "remote peer stopped stream".to_owned());
            let is_error = is_error_stop_reason(&msg);
            shutdown_optional_transports(pending.udp.take(), pending.quic_fallback.take());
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
            .active_viewer
            .as_ref()
            .is_some_and(|v| v.session_id == session_id && v.target.as_ref() == Some(peer_id))
            && let Some(active) = self.active_viewer.take()
        {
            let msg = reason.unwrap_or_else(|| "remote peer stopped stream".to_owned());
            let is_error = is_error_stop_reason(&msg);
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

    /// Stops the local viewer stream (pending or active). Returns `(peer_id, session_id)` if
    /// `ControlMessage::StreamStop` should be sent to the remote peer.
    pub(crate) fn stop_viewer_stream(
        &mut self,
        session_id: Option<u64>,
        reason: &str,
    ) -> Option<(DeviceId, u64)> {
        self.stop_viewer_stream_internal(session_id, reason, true)
    }

    fn stop_viewer_stream_internal(
        &mut self,
        session_id: Option<u64>,
        reason: &str,
        emit_stopped: bool,
    ) -> Option<(DeviceId, u64)> {
        let mut remote_to_notify = None;

        if self
            .pending_viewer
            .as_ref()
            .is_some_and(|p| session_id.is_none_or(|id| p.session_id == id))
            && let Some(mut pending) = self.pending_viewer.take()
        {
            let sid = pending.session_id;
            let peer = pending.peer_id.clone();
            shutdown_optional_transports(pending.udp.take(), pending.quic_fallback.take());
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
            remote_to_notify = Some((peer, sid));
        }

        if self
            .active_viewer
            .as_ref()
            .is_some_and(|v| session_id.is_none_or(|id| v.session_id == id))
            && let Some(active) = self.active_viewer.take()
        {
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
            if let Some(peer) = target {
                remote_to_notify = Some((peer, sid));
            }
        }

        remote_to_notify
    }

    /// Stops every USP sender & viewer session associated with `peer_id` on disconnect.
    pub(crate) fn stop_all_for_peer(&mut self, peer_id: &DeviceId, reason: &str) {
        self.udp_fallback_peers.remove(peer_id);
        if let Some(sender) = self.active_senders.remove(peer_id) {
            sender.worker.stop_in_background();
        }
        if self
            .pending_viewer
            .as_ref()
            .is_some_and(|p| p.peer_id == *peer_id)
            && let Some(mut pending) = self.pending_viewer.take()
        {
            let sid = pending.session_id;
            shutdown_optional_transports(pending.udp.take(), pending.quic_fallback.take());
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
        if self
            .active_viewer
            .as_ref()
            .is_some_and(|v| v.target.as_ref() == Some(peer_id))
            && let Some(active) = self.active_viewer.take()
        {
            let sid = active.session_id;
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
        let mut expired = Vec::new();
        if self
            .pending_viewer
            .as_ref()
            .is_some_and(|p| now >= p.deadline)
            && let Some(pending) = self.pending_viewer.take()
        {
            expired.push((pending.peer_id.clone(), pending.session_id));
            self.fail_pending_viewer(
                pending,
                "stream negotiation timed out waiting for peer".to_owned(),
            );
        }
        expired
    }

    /// Synchronously tears down and joins every USP worker thread and UDP socket on hub shutdown.
    pub(crate) fn shutdown_all(&mut self) {
        if let Some(mut pending) = self.pending_viewer.take() {
            if let Some(udp) = pending.udp.take() {
                udp.shutdown();
            }
            if let Some(quic) = pending.quic_fallback.take() {
                quic.shutdown();
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err("hub shut down".to_owned()));
            }
        }

        // Signal all stop flags first so threads shut down in parallel before joining.
        if let Some(ref active) = self.active_viewer {
            active.worker.signal_stop();
        }
        for sender in self.active_senders.values() {
            sender.worker.signal_stop();
        }

        if let Some(active) = self.active_viewer.take() {
            active.worker.stop_and_join();
        }
        for (_, sender) in self.active_senders.drain() {
            sender.worker.stop_and_join();
        }
    }
}

struct WorkerCountGuard(Arc<AtomicUsize>);

impl Drop for WorkerCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn is_error_stop_reason(reason: &str) -> bool {
    reason.starts_with("user_denied")
        || reason.starts_with("permission_revoked")
        || reason.starts_with("missing_os_permission")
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
        poll_timeout: Duration::from_millis(5),
    };
    cfg.pool_capacity = 512;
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
        UdpBindPolicy::QuicFallbackOnly => {
            let Some(fallback) = quic_fallback else {
                return Err(
                    "quic_fallback_unavailable: QUIC datagram fallback requested without attached QUIC transport"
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
                    pacer: None,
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
        pacer: None,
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
    let cap_h = f64::from(MAX_STREAM_HEIGHT);

    // Uniform scale preserving aspect ratio whenever either width or height exceeds its cap.
    let fit_scale = (cap_w / raw_w).min(cap_h / raw_h).min(1.0);
    let scaled_w = (raw_w * fit_scale).round() as u32;
    let scaled_h = (raw_h * fit_scale).round() as u32;

    // Hardware video encoders require even dimensions >= 64.
    let even_w = (scaled_w & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_WIDTH);
    let even_h = (scaled_h & !1).clamp(MIN_STREAM_DIM, MAX_STREAM_HEIGHT);
    (even_w, even_h, logical_w, logical_h)
}

fn local_usp_capabilities() -> StreamCapabilities {
    let mut caps = StreamCapabilities::desktop_default();
    caps.max_mtu = SAFE_ETHERNET_MTU as u16;
    caps.supports_jumbo_mtu = false;
    caps.supports_audio_opus = false;
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        caps.supported_codecs = vec![CodecMode::YCoCgRLossless, CodecMode::BlitOps];
        caps.supported_modes = vec![StreamMode::HybridAdaptive, StreamMode::SharpDesktop];
        caps.supported_chroma_formats = vec![ChromaFormat::Yuv420];
        caps.supported_bit_depths = vec![BitDepth::Bit8];
        caps.supports_ltr_recovery = false;
    }
    caps
}

#[allow(clippy::too_many_arguments)]
fn try_create_hw_encoder(
    preferred: CodecMode,
    width: u32,
    height: u32,
    fps: u32,
    slice_count: u8,
    chroma: ChromaFormat,
    bit_depth: BitDepth,
    hdr: bool,
) -> Option<(CodecMode, Box<dyn HardwareVideoEncoder>)> {
    let candidates: &[VideoCodec] = match preferred {
        CodecMode::H264 => &[VideoCodec::H264, VideoCodec::Hevc],
        CodecMode::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        _ => &[VideoCodec::Hevc, VideoCodec::H264],
    };
    for &codec in candidates {
        let mut cfg = EncodeConfig::low_latency(width, height, fps, codec);
        cfg.slice_count = slice_count.clamp(1, 16);
        cfg.chroma_format = wire_to_chroma(chroma);
        cfg.bit_depth = wire_to_bit_depth(bit_depth);
        cfg.hdr = hdr;
        if let Ok(enc) = create_hardware_encoder(cfg) {
            return Some((video_codec_to_wire(codec), enc));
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
    cfg.output_format = PixelFormat::Bgra8;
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
            encoder: None,
            decoder: None,
        };
    }
    if let Some((wire_codec, enc)) = try_create_hw_encoder(
        CodecMode::Hevc,
        width,
        height,
        fps,
        1,
        ChromaFormat::Yuv420,
        BitDepth::Bit8,
        false,
    ) && let Ok(Some(dec)) = build_receiver_decoder(
        requested_mode,
        wire_codec,
        width,
        height,
        ChromaFormat::Yuv420,
        BitDepth::Bit8,
        false,
    ) {
        return LoopbackCodecs {
            mode: requested_mode,
            codec: wire_codec,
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
    screen_capture: Arc<dyn ScreenCapture>,
    width: u32,
    height: u32,
    context: &str,
) -> Result<Box<dyn VideoCaptureSource>, String> {
    let mut bridge = PlatformScreenCaptureBridge {
        capture: screen_capture,
        width,
        height,
        running: false,
        frame_id: 0,
    };
    bridge.start().map_err(|e| match e {
        HwError::PermissionDenied(msg) => {
            format!("missing_os_permission: 缺少屏幕录制权限（{msg}）")
        }
        other => format!("{context}: {other}"),
    })?;
    Ok(Box::new(bridge))
}

fn build_and_start_capture(
    mode: UspCaptureMode,
    screen_capture: Arc<dyn ScreenCapture>,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<Box<dyn VideoCaptureSource>, String> {
    let cap_cfg = CaptureConfig {
        display_index: 0,
        width: Some(width),
        height: Some(height),
        fps,
        pixel_format: PixelFormat::Bgra8,
        show_cursor: true,
        queue_depth: 3,
    };

    match mode {
        UspCaptureMode::Synthetic => {
            let mut src = SyntheticCaptureSource::new(&cap_cfg)
                .map_err(|e| format!("synthetic capture init failed: {e}"))?;
            src.start()
                .map_err(|e| format!("synthetic capture start failed: {e}"))?;
            Ok(Box::new(src))
        }
        UspCaptureMode::PlatformScreenCapture => {
            start_platform_capture_bridge(screen_capture, width, height, "capture start failed")
        }
        UspCaptureMode::Native => match create_hardware_capture(cap_cfg) {
            Ok(mut hw) => match hw.start() {
                Ok(()) => Ok(hw),
                Err(HwError::PermissionDenied(msg)) => Err(format!(
                    "missing_os_permission: 缺少系统屏幕录制权限（{msg}）"
                )),
                Err(HwError::Unsupported(_)) => start_platform_capture_bridge(
                    screen_capture,
                    width,
                    height,
                    "fallback capture start failed",
                ),
                Err(other) => Err(format!("hardware capture start failed: {other}")),
            },
            Err(HwError::PermissionDenied(msg)) => Err(format!(
                "missing_os_permission: 缺少系统屏幕录制权限（{msg}）"
            )),
            Err(HwError::Unsupported(_)) => start_platform_capture_bridge(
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
    capture_mode: UspCaptureMode,
    screen_capture: Arc<dyn ScreenCapture>,
}

#[allow(clippy::too_many_lines)]
fn run_remote_sender_lifecycle<F>(
    params: SenderLifecycleParams,
    payload: &WireStreamOfferPayload,
    stop: &AtomicBool,
    bind_policy: UdpBindPolicy,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    send_control: F,
) where
    F: Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static,
{
    let session_id = params.session_id;
    let send_control = Arc::new(send_control);
    let reject = |reason: String| {
        let _ = send_control(ControlMessage::StreamRejected { session_id, reason });
    };

    if stop.load(Ordering::Acquire) {
        if let Some(q) = quic_fallback {
            q.shutdown();
        }
        return;
    }

    let (local_w, local_h, logical_width, logical_height) =
        compute_stream_dimensions(params.local_display, u32::from(payload.offer.width));
    let mut local_caps = local_usp_capabilities();
    local_caps.max_width = local_w.min(u32::from(u16::MAX)) as u16;
    local_caps.max_height = local_h.min(u32::from(u16::MAX)) as u16;

    // Provisional negotiation before binding socket port: preserve QUIC fallback when offered.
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

    // Enforce even dimensions matching local display aspect ratio.
    let width = (u32::from(accept.negotiated_width) & !1).max(MIN_STREAM_DIM);
    let height = (u32::from(accept.negotiated_height) & !1).max(MIN_STREAM_DIM);
    let fps = u32::from(accept.negotiated_fps).clamp(1, 120);
    accept.negotiated_width = width as u16;
    accept.negotiated_height = height as u16;
    accept.negotiated_fps = fps as u16;

    let mut capture = match build_and_start_capture(
        params.capture_mode,
        params.screen_capture,
        width,
        height,
        fps,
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

    let (video_encoder, hardware_accelerated) = if accept.selected_mode == StreamMode::SharpDesktop
    {
        accept.selected_video_codec = CodecMode::YCoCgRLossless;
        (None, false)
    } else if let Some((wire_codec, enc)) = try_create_hw_encoder(
        accept.selected_video_codec,
        width,
        height,
        fps,
        accept.negotiated_slices_per_frame,
        accept.selected_chroma,
        accept.selected_bit_depth,
        accept.hdr_enabled,
    ) {
        let hw = enc.is_hardware_accelerated();
        accept.selected_video_codec = wire_codec;
        (Some(enc), hw)
    } else {
        // Headless/VM fallback: stay on lossless 4:4:4 hybrid tiles so both sides match cleanly.
        if accept.selected_mode == StreamMode::UltraLowLatencyVideo {
            accept.selected_mode = StreamMode::HybridAdaptive;
        }
        accept.selected_video_codec = CodecMode::YCoCgRLossless;
        (None, false)
    };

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
        poll_timeout: Duration::from_millis(5),
    };
    if let Some(codec) = wire_to_video_codec(accept.selected_video_codec) {
        sender_cfg.video_codec = codec;
    }

    let bind_addr = bind_addr_for_peer_ip(params.viewer_ip);
    let viewer_udp_addr = SocketAddr::new(params.viewer_ip, params.viewer_udp_port);
    let resolved_tx = match resolve_sender_transport(
        &accept,
        bind_policy,
        || {
            let cipher = creds
                .derive_cipher(SessionRole::Initiator)
                .map_err(|e| format!("failed to derive 0-RTT USP media cipher: {e}"))?;
            let (pacer_opt, pacer_hook): (Option<Arc<MicrosecondPacer>>, Arc<dyn PacerHook>) =
                if sender_cfg.enable_pacer {
                    let initial_pace = (sender_cfg.cc.initial_bitrate_bps * 115) / 100;
                    let p = Arc::new(MicrosecondPacer::new(initial_pace, 250));
                    let hook: Arc<dyn PacerHook> = Arc::clone(&p) as Arc<dyn PacerHook>;
                    (Some(p), hook)
                } else {
                    (None, Arc::new(NoopPacer))
                };
            let mut udp_cfg = UdpTransportConfig::new(bind_addr, viewer_udp_addr);
            udp_cfg.poll_mode = sender_cfg.poll_mode;
            udp_cfg.pool_capacity = sender_cfg.pool_capacity;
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
        quic_fallback,
    ) {
        Ok(tx) => tx,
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

    let tx_for_err = Arc::clone(&resolved_tx.transport);
    let mut sender = match UspSender::with_transport(
        sender_cfg,
        resolved_tx.transport,
        resolved_tx.pacer,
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
    sender.set_ltr_native_recovery(accept.ltr_enabled);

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

    if stop.load(Ordering::Acquire) {
        let _ = capture.stop();
        sender.shutdown();
        return;
    }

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

    let send_err = Arc::clone(&send_control);
    run_sender_loop(
        width,
        height,
        fps,
        capture,
        sender,
        stop,
        Some(&move |err_reason: String| {
            let _ = send_err(ControlMessage::StreamStop {
                session_id,
                reason: Some(err_reason),
            });
        }),
    );
}

struct SenderWorkerArgs {
    session_id: u64,
    target_width: u32,
    target_height: u32,
    fps: u32,
    capture: Box<dyn VideoCaptureSource>,
    sender: UspSender,
    stop: Arc<AtomicBool>,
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
            run_sender_loop(
                args.target_width,
                args.target_height,
                args.fps,
                args.capture,
                args.sender,
                &args.stop,
                args.on_fatal_error.as_deref(),
            );
        })
        .map_err(|e| {
            args.active_workers.fetch_sub(1, Ordering::AcqRel);
            format!("failed to spawn USP sender thread: {e}")
        })
}

fn run_sender_loop(
    target_width: u32,
    target_height: u32,
    fps: u32,
    mut capture: Box<dyn VideoCaptureSource>,
    mut sender: UspSender,
    stop: &AtomicBool,
    on_fatal_error: Option<&(dyn Fn(String) + Send)>,
) {
    let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));
    let capture_timeout = Duration::from_millis(16);
    let mut consecutive_errors = 0u32;

    while !stop.load(Ordering::Acquire) {
        let iter_start = Instant::now();
        let _ = sender.poll_feedback();

        match capture.next_frame(capture_timeout) {
            Ok(raw_frame) => {
                consecutive_errors = 0;
                if stop.load(Ordering::Acquire) {
                    break;
                }
                match normalize_captured_frame(raw_frame, target_width, target_height) {
                    Ok(frame) => {
                        if let Err(e) = sender.send_captured_frame(&frame) {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                            if let Some(cb) = on_fatal_error {
                                cb(format!("stream_send_error: {e}"));
                            }
                            break;
                        }
                    }
                    Err(e) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        if consecutive_errors >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                            if let Some(cb) = on_fatal_error {
                                cb(format!("stream_capture_error: {e}"));
                            }
                            break;
                        }
                    }
                }
            }
            Err(HwError::Timeout(_)) => {
                // Static screen / no new OS compositor frame: 0 wire bytes sent.
                consecutive_errors = 0;
            }
            Err(HwError::PermissionDenied(msg)) => {
                if let Some(cb) = on_fatal_error {
                    cb(format!(
                        "missing_os_permission: 屏幕录制权限已失效（{msg}）"
                    ));
                }
                break;
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                if consecutive_errors >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                    if let Some(cb) = on_fatal_error {
                        cb(format!("stream_capture_error: {e}"));
                    }
                    break;
                }
            }
        }

        // Pace cleanly to target FPS while remaining responsive to stop signals (<= 5ms).
        let elapsed = iter_start.elapsed();
        if let Some(mut remaining) = frame_interval.checked_sub(elapsed) {
            while !remaining.is_zero() && !stop.load(Ordering::Acquire) {
                let slice = remaining.min(Duration::from_millis(5));
                std::thread::sleep(slice);
                remaining = remaining.saturating_sub(slice);
            }
        }
    }

    let _ = capture.stop();
    sender.shutdown();
}

fn parallel_stripe_threads(pixel_count: usize) -> usize {
    if pixel_count < PARALLEL_RGBA_MIN_PIXELS {
        return 1;
    }
    let avail = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    let cap = if pixel_count >= 2560 * 1440 { 6 } else { 4 };
    avail.clamp(1, cap)
}

#[inline]
fn bgra_to_rgba_opaque_chunk(src: &[u8], dst: &mut [u8]) {
    let (src_px, _) = src.as_chunks::<4>();
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 0xFF;
    }
}

#[inline]
fn bgra_to_rgba_opaque_in_place_chunk(buf: &mut [u8]) {
    let (pxs, _) = buf.as_chunks_mut::<4>();
    for px in pxs {
        px.swap(0, 2);
        px[3] = 0xFF;
    }
}

/// Converts tightly packed BGRA8 pixels into opaque RGBA8 directly into `dst` in a single pass.
///
/// Frames with `>= 720p` (`921,600` pixels) are split into horizontal stripes and converted in
/// parallel using `std::thread::scope` (with the calling thread processing the final stripe).
pub fn bgra_to_rgba_opaque_into(src: &[u8], dst: &mut [u8]) {
    let usable_bytes = src.len().min(dst.len()) & !3;
    let total_px = usable_bytes / 4;
    if total_px == 0 {
        return;
    }
    let src = &src[..usable_bytes];
    let dst = &mut dst[..usable_bytes];
    let threads = parallel_stripe_threads(total_px);
    if threads <= 1 {
        bgra_to_rgba_opaque_chunk(src, dst);
        return;
    }
    let stripe_bytes = total_px.div_ceil(threads) * 4;
    std::thread::scope(|scope| {
        let mut pairs = src.chunks(stripe_bytes).zip(dst.chunks_mut(stripe_bytes));
        let first = pairs.next();
        for (sc, dc) in pairs {
            scope.spawn(move || bgra_to_rgba_opaque_chunk(sc, dc));
        }
        if let Some((sc, dc)) = first {
            bgra_to_rgba_opaque_chunk(sc, dc);
        }
    });
}

/// Converts tightly packed BGRA8 pixels to opaque RGBA8 in-place inside `buf`, parallelizing
/// across stripes with `std::thread::scope` for frames `>= 720p`.
pub fn bgra_to_rgba_opaque_in_place(buf: &mut [u8]) {
    let usable_bytes = buf.len() & !3;
    let total_px = usable_bytes / 4;
    if total_px == 0 {
        return;
    }
    let buf = &mut buf[..usable_bytes];
    let threads = parallel_stripe_threads(total_px);
    if threads <= 1 {
        bgra_to_rgba_opaque_in_place_chunk(buf);
        return;
    }
    let stripe_bytes = total_px.div_ceil(threads) * 4;
    std::thread::scope(|scope| {
        let mut chunks = buf.chunks_mut(stripe_bytes);
        let first = chunks.next();
        for chunk in chunks {
            scope.spawn(move || bgra_to_rgba_opaque_in_place_chunk(chunk));
        }
        if let Some(chunk) = first {
            bgra_to_rgba_opaque_in_place_chunk(chunk);
        }
    });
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

struct ReceiverWorkerArgs {
    request_id: u64,
    session_id: u64,
    target: Option<DeviceId>,
    mode: StreamMode,
    transport_mode: TransportMode,
    width: u32,
    height: u32,
    logical_width: u32,
    logical_height: u32,
    target_fps: u32,
    receiver: UspReceiver,
    rtt_us: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    active_workers: Arc<AtomicUsize>,
    notify_tx: mpsc::UnboundedSender<HubNotification>,
}

#[allow(clippy::too_many_lines)]
fn spawn_receiver_worker(args: ReceiverWorkerArgs) -> Result<JoinHandle<()>, String> {
    args.active_workers.fetch_add(1, Ordering::AcqRel);
    let active_workers = Arc::clone(&args.active_workers);
    let session_id = args.session_id;
    std::thread::Builder::new()
        .name(format!("unbezel-usp-rx-{session_id}"))
        .spawn(move || {
            let _guard = WorkerCountGuard(active_workers);
            let mut receiver = args.receiver;
            let mode_label = stream_mode_label(args.mode).to_owned();
            let quic_fallback = args.transport_mode == TransportMode::QuicDatagramFallback;
            let target_fps = f32::from(args.target_fps.clamp(1, 240) as u16);

            let mut rgba_pool = RgbaFramePool::new();
            let mut window_start = Instant::now();
            let mut window_frames = 0u32;
            let mut last_rx_bytes = 0u64;
            let mut last_telemetry_at = Instant::now();
            let mut smoothed_fps = 0.0f32;
            let mut smoothed_kbps = 0u32;
            let mut last_frame_prep_us = 0u64;

            let build_telemetry = |rx: &UspReceiver,
                                   fps: f32,
                                   kbps: u32,
                                   frame_prep_us: u64|
             -> StreamTelemetrySnapshot {
                let stats = rx.stats();
                let rtt_us = if stats.transport.rtt.sample_count > 0 {
                    u64::from(stats.transport.rtt.p50_us)
                } else {
                    args.rtt_us.load(Ordering::Relaxed)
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
                }
            };

            while !args.stop.load(Ordering::Acquire) {
                match receiver.poll_frame(Duration::from_millis(15)) {
                    Ok(Some(received)) => {
                        if args.stop.load(Ordering::Acquire) {
                            break;
                        }
                        let prep_start = Instant::now();
                        let visual_frame = match received {
                            ReceivedFrame::Desktop { frame_id, .. } => {
                                let rgba = receiver.compositor().and_then(|c| {
                                    let fb = c.framebuffer();
                                    let expected = (args.width as usize)
                                        .saturating_mul(args.height as usize)
                                        .saturating_mul(4);
                                    if fb.len() != expected || expected == 0 {
                                        return None;
                                    }
                                    rgba_pool
                                        .fill_frame(expected, |dst| -> Result<(), ()> {
                                            bgra_to_rgba_opaque_into(fb, dst);
                                            Ok(())
                                        })
                                        .ok()
                                });
                                Some((frame_id, args.width, args.height, rgba))
                            }
                            ReceivedFrame::Video {
                                frame_id, decoded, ..
                            } => {
                                let w = decoded.width;
                                let h = decoded.height;
                                let expected =
                                    (w as usize).saturating_mul(h as usize).saturating_mul(4);
                                let rgba = if expected == 0 {
                                    None
                                } else if let Some(cpu) =
                                    decoded.surface.as_any().downcast_ref::<CpuFrameSurface>()
                                {
                                    let src = cpu.bgra_pixels();
                                    if src.len() == expected {
                                        rgba_pool
                                            .fill_frame(expected, |dst| -> Result<(), ()> {
                                                bgra_to_rgba_opaque_into(src, dst);
                                                Ok(())
                                            })
                                            .ok()
                                    } else {
                                        None
                                    }
                                } else {
                                    // Hardware surface (macOS VideoToolbox / Windows D3D11):
                                    // single-pass `FrameSurface::read_rgba_into` directly into the
                                    // pooled `Arc<[u8]>` slot — zero intermediate BGRA Vec!
                                    rgba_pool
                                        .fill_frame(expected, |dst| {
                                            decoded.surface.read_rgba_into(dst)
                                        })
                                        .ok()
                                };
                                Some((frame_id, w, h, rgba))
                            }
                            ReceivedFrame::Audio { .. } => {
                                // Audio jitter/A-V sync telemetry is already recorded inside
                                // `UspReceiver`; keep visual FPS cadence unaffected.
                                None
                            }
                            ReceivedFrame::Cursor { .. } => {
                                // `UspReceiver` has already updated `Compositor::update_cursor`
                                // and its decoupled LRU cursor cache with 0 framebuffer bytes.
                                None
                            }
                        };

                        if let Some((frame_id, width, height, rgba_opt)) = visual_frame {
                            let frame_prep_us =
                                u64::try_from(prep_start.elapsed().as_micros()).unwrap_or(u64::MAX);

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
                                let telemetry = build_telemetry(
                                    &receiver,
                                    smoothed_fps,
                                    smoothed_kbps,
                                    frame_prep_us,
                                );
                                let bgra_alias = Arc::clone(&rgba);
                                let decoded = UspDecodedFrame {
                                    request_id: args.request_id,
                                    session_id,
                                    source: args.target.clone(),
                                    frame_id,
                                    width,
                                    height,
                                    logical_width: args.logical_width,
                                    logical_height: args.logical_height,
                                    rgba,
                                    bgra: bgra_alias,
                                    telemetry,
                                };
                                if args
                                    .notify_tx
                                    .send(HubNotification::UspStreamFrame(decoded))
                                    .is_err()
                                {
                                    break;
                                }
                                last_telemetry_at = Instant::now();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if !args.stop.load(Ordering::Acquire) {
                            let _ = args.notify_tx.send(HubNotification::UspStreamStopped {
                                request_id: args.request_id,
                                session_id,
                                target: args.target.clone(),
                                reason: format!("USP receiver error: {e}"),
                                is_error: true,
                            });
                        }
                        break;
                    }
                }

                if last_telemetry_at.elapsed() >= TELEMETRY_INTERVAL {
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
                    let telemetry =
                        build_telemetry(&receiver, smoothed_fps, smoothed_kbps, last_frame_prep_us);
                    if args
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

            receiver.shutdown();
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
                    remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                    remote_cert_fp: PeerFingerprint([0x55; 32]),
                    initial_rtt_us: 1_000,
                    request: UspStreamRequest {
                        request_id: 1,
                        mode: StreamMode::SharpDesktop,
                        max_width: 1280,
                        target_fps: 60,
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
                            remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                            remote_cert_fp: sender_fp,
                            initial_rtt_us: 1_500,
                            request: UspStreamRequest {
                                request_id: 77,
                                mode: StreamMode::SharpDesktop,
                                max_width: 320,
                                target_fps: 30,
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
                let stop_sender = Arc::new(AtomicBool::new(false));
                let stop_sender_bg = Arc::clone(&stop_sender);
                let (ctl_tx, ctl_rx) = std::sync::mpsc::channel();
                let sender_params = SenderLifecycleParams {
                    viewer_peer: viewer_id.clone(),
                    viewer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                    viewer_udp_port: prep.udp_port,
                    session_id: prep.session_id,
                    local_device_id: sender_id.clone(),
                    local_display: disp,
                    capture_mode: UspCaptureMode::Synthetic,
                    screen_capture: bundle.screen_capture,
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
                while Instant::now() < deadline {
                    if let Ok(note) = notify_rx.try_recv()
                        && let HubNotification::UspStreamFrame(frame) = note
                        && frame.session_id == prep.session_id
                    {
                        got_frame = Some(frame);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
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

                stop_sender.store(true, Ordering::Release);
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
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                remote_cert_fp: sender_fp,
                initial_rtt_us: 1_000,
                request: UspStreamRequest {
                    request_id: 88,
                    mode: StreamMode::SharpDesktop,
                    max_width: 320,
                    target_fps: 30,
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
                remote_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 54_466)),
                remote_cert_fp: sender_fp,
                initial_rtt_us: 1_000,
                request: UspStreamRequest {
                    request_id: 91,
                    mode: StreamMode::SharpDesktop,
                    max_width: 1280,
                    target_fps: 60,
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
}
