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
    CodecMode, MediaDatagramTransport, PollMode, ReceivedFrame, ReceiverConfig, SenderConfig,
    SessionCredentials, StreamAccept, StreamCapabilities, StreamMode, StreamOffer, UspReceiver,
    UspSender, VideoCodec, build_stream_offer, negotiate_stream_accept, video_codec_to_wire,
    wire_to_video_codec,
};
use unbezel_stream_hw::{
    CaptureConfig, CapturedFrame, CpuFrameSurface, DecodeConfig, EncodeConfig,
    HardwareVideoDecoder, HardwareVideoEncoder, HwError, HwResult, PixelFormat,
    SyntheticCaptureSource, VideoCaptureSource, create_hardware_capture, create_hardware_decoder,
    create_hardware_encoder, monotonic_now_us,
};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MtuConfig, SAFE_ETHERNET_MTU, SessionRole, UdpMediaTransport,
    UdpTransportConfig,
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
            max_width: 1600,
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
}

/// Decoded live screen frame delivered by a USP receiver (packed BGRA8, zero PNG roundtrip).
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
    /// Tightly packed BGRA8 pixel data (`width * height * 4` bytes).
    pub bgra: Arc<Vec<u8>>,
    pub telemetry: StreamTelemetrySnapshot,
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

struct PendingViewerStream {
    request_id: u64,
    session_id: u64,
    peer_id: DeviceId,
    remote_ip: IpAddr,
    creds: SessionCredentials,
    udp: Arc<UdpMediaTransport>,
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
            active_workers: Arc::new(AtomicUsize::new(0)),
            notify_tx,
        }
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
            let udp = bind_usp_udp_transport(
                &creds,
                SessionRole::Responder,
                bind_addr,
                SocketAddr::new(remote_ip, 0),
                true,
            )?;
            let viewer_udp_port = udp.local_addr().port();

            let mut offer_cfg = SenderConfig::new(width, height, fps, request.mode);
            offer_cfg.initial_mtu = SAFE_ETHERNET_MTU;
            let mut offer =
                build_stream_offer(&offer_cfg, &creds, viewer_udp_port, None).map_err(|e| {
                    udp.shutdown();
                    format!("failed to build USP StreamOffer: {e}")
                })?;
            let mut caps = local_usp_capabilities();
            // Pin offered ciphers strictly to the exact suite already bound into `udp` for 0-RTT RX.
            caps.supported_ciphers = vec![creds.cipher_suite];
            offer.capabilities = caps;

            let wire_payload = WireStreamOfferPayload {
                offer,
                session_nonce,
                sender_cert_fp,
            };
            let offer_bytes = encode_frame(&wire_payload).map_err(|e| {
                udp.shutdown();
                format!("failed to encode USP StreamOffer: {e}")
            })?;

            Ok((remote_ip, creds, udp, viewer_udp_port, offer_bytes))
        })();

        let (remote_ip, creds, udp, viewer_udp_port, offer_bytes) = match build {
            Ok(parts) => parts,
            Err(err) => {
                let _ = reply.send(Err(err.clone()));
                return Err(err);
            }
        };

        self.pending_viewer = Some(PendingViewerStream {
            request_id: request.request_id,
            session_id,
            peer_id: target_peer,
            remote_ip,
            creds,
            udp,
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
            shutdown_udp_in_background(pending.udp);
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(err));
            }
        }
    }

    /// Handles an authorized `ControlMessage::StreamOffer` on the screen-source (sender) peer.
    ///
    /// Callers MUST verify `allow_agent && effective_policy.screenshot` BEFORE invoking this.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn handle_incoming_offer(&mut self, params: IncomingOfferParams) {
        let session_id = params.session_id;
        if params.offer_bytes.len() > MAX_NEGOTIATION_PAYLOAD_BYTES {
            let _ = params.control.try_send(ControlMessage::StreamRejected {
                session_id,
                reason: "invalid_offer: offer payload exceeds limit".to_owned(),
            });
            return;
        }
        let payload: WireStreamOfferPayload = match decode_frame(&params.offer_bytes) {
            Ok(p) => p,
            Err(e) => {
                let _ = params.control.try_send(ControlMessage::StreamRejected {
                    session_id,
                    reason: format!("invalid_offer: failed to decode offer: {e}"),
                });
                return;
            }
        };
        if let Err(e) = payload.offer.validate() {
            let _ = params.control.try_send(ControlMessage::StreamRejected {
                session_id,
                reason: format!("invalid_offer: {e}"),
            });
            return;
        }
        if !params.local_fingerprint.trim().is_empty() {
            let offered_fp = PeerFingerprint(payload.sender_cert_fp);
            let local_fp = params.local_fingerprint.trim();
            if !local_fp.eq_ignore_ascii_case(&offered_fp.short_code())
                && !local_fp.eq_ignore_ascii_case(&offered_fp.full_hex())
            {
                let _ = params.control.try_send(ControlMessage::StreamRejected {
                    session_id,
                    reason: "identity_mismatch: peer certificate fingerprint mismatch".to_owned(),
                });
                return;
            }
        }
        if params.viewer_udp_port == 0 {
            let _ = params.control.try_send(ControlMessage::StreamRejected {
                session_id,
                reason: "invalid_offer: viewer UDP port must be non-zero".to_owned(),
            });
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
        let control_on_err = params.control.clone();

        active_workers.fetch_add(1, Ordering::AcqRel);
        let spawn_res = std::thread::Builder::new()
            .name(format!("unbezel-usp-tx-{session_id}"))
            .spawn(move || {
                let _guard = WorkerCountGuard(active_workers);
                run_remote_sender_lifecycle(params, &payload, &stop_for_thread);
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
        if !wire.accept.accepted || sender_udp_port == 0 {
            let err = format!("peer rejected USP stream: {:?}", wire.accept.reject_reason);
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
        if !(64..=3840).contains(&width)
            || !(64..=2160).contains(&height)
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
        {
            let err = format!(
                "invalid_accept: negotiated dimensions {width}x{height} out of bounds (must be even within 64..=3840 x 64..=2160)"
            );
            self.fail_pending_viewer(pending, err.clone());
            return Err(err);
        }
        let fps = u32::from(wire.accept.negotiated_fps).clamp(1, 120);
        let mode = wire.accept.selected_mode;
        let logical_width = wire.logical_width.max(1);
        let logical_height = wire.logical_height.max(1);

        // Lock UDP peer address to the authenticated peer IP + negotiated sender UDP port.
        pending
            .udp
            .set_peer_addr(SocketAddr::new(pending.remote_ip, sender_udp_port));

        let video_decoder =
            match build_receiver_decoder(mode, wire.accept.selected_video_codec, width, height) {
                Ok(dec) => dec,
                Err(err) => {
                    self.fail_pending_viewer(pending, err.clone());
                    return Err(err);
                }
            };

        let mut rx_cfg = ReceiverConfig::new(width, height, fps, mode);
        rx_cfg.stream_id = pending.creds.stream_id;
        rx_cfg.poll_mode = PollMode::Blocking {
            poll_timeout: Duration::from_millis(5),
        };
        let receiver = match UspReceiver::with_transport(
            rx_cfg,
            Arc::clone(&pending.udp) as Arc<dyn MediaDatagramTransport>,
            video_decoder,
        ) {
            Ok(r) => r,
            Err(e) => {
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
                shutdown_udp_in_background(pending.udp);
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
        shutdown_udp_in_background(pending.udp);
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
            shutdown_udp_in_background(pending.udp);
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
            shutdown_udp_in_background(pending.udp);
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
            shutdown_udp_in_background(pending.udp);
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
            pending.udp.shutdown();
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

/// Computes even, codec-safe `(stream_w, stream_h, logical_w, logical_h)` from a display spec.
fn compute_stream_dimensions(display: DisplaySpec, max_width: u32) -> (u32, u32, u32, u32) {
    let raw_w = display.pixel_width.max(64);
    let raw_h = display.pixel_height.max(64);
    let logical_w = display.pixel_width.max(1);
    let logical_h = display.pixel_height.max(1);
    let cap_w = max_width.clamp(64, 3840);
    let (scaled_w, scaled_h) = if raw_w > cap_w {
        let ratio = f64::from(cap_w) / f64::from(raw_w);
        let h = (f64::from(raw_h) * ratio).round() as u32;
        (cap_w, h.max(64))
    } else {
        (raw_w, raw_h)
    };
    // Hardware video encoders require even dimensions >= 64.
    let even_w = (scaled_w & !1).clamp(64, 3840);
    let even_h = (scaled_h & !1).clamp(64, 2160);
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
    }
    caps
}

fn try_create_hw_encoder(
    preferred: CodecMode,
    width: u32,
    height: u32,
    fps: u32,
) -> Option<(CodecMode, Box<dyn HardwareVideoEncoder>)> {
    let candidates: &[VideoCodec] = match preferred {
        CodecMode::H264 => &[VideoCodec::H264, VideoCodec::Hevc],
        CodecMode::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        _ => &[VideoCodec::Hevc, VideoCodec::H264],
    };
    for &codec in candidates {
        let cfg = EncodeConfig::low_latency(width, height, fps, codec);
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
) -> Result<Option<Box<dyn HardwareVideoDecoder>>, String> {
    if mode == StreamMode::SharpDesktop || selected_codec == CodecMode::YCoCgRLossless {
        return Ok(None);
    }
    let Some(codec) = wire_to_video_codec(selected_codec) else {
        return Ok(None);
    };
    let mut cfg = DecodeConfig::low_latency(width, height, codec);
    cfg.output_format = PixelFormat::Bgra8;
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
    if let Some((wire_codec, enc)) = try_create_hw_encoder(CodecMode::Hevc, width, height, fps)
        && let Ok(Some(dec)) = build_receiver_decoder(requested_mode, wire_codec, width, height)
    {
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

#[allow(clippy::too_many_lines)]
fn run_remote_sender_lifecycle(
    params: IncomingOfferParams,
    payload: &WireStreamOfferPayload,
    stop: &AtomicBool,
) {
    let session_id = params.session_id;
    let reject = |reason: String| {
        let _ = params
            .control
            .try_send(ControlMessage::StreamRejected { session_id, reason });
    };

    if stop.load(Ordering::Acquire) {
        return;
    }

    let (local_w, local_h, logical_width, logical_height) =
        compute_stream_dimensions(params.local_display, u32::from(payload.offer.width));
    let mut local_caps = local_usp_capabilities();
    local_caps.max_width = local_w.min(u32::from(u16::MAX)) as u16;
    local_caps.max_height = local_h.min(u32::from(u16::MAX)) as u16;

    // Provisional negotiation before binding socket port.
    let mut accept = negotiate_stream_accept(&payload.offer, &local_caps, 1);
    if !accept.accepted {
        reject(format!("negotiation_rejected: {:?}", accept.reject_reason));
        return;
    }

    // Enforce even dimensions matching local display aspect ratio.
    let width = (u32::from(accept.negotiated_width) & !1).max(64);
    let height = (u32::from(accept.negotiated_height) & !1).max(64);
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
            reject(reason);
            return;
        }
    };

    let (video_encoder, hardware_accelerated) = if accept.selected_mode == StreamMode::SharpDesktop
    {
        accept.selected_video_codec = CodecMode::YCoCgRLossless;
        (None, false)
    } else if let Some((wire_codec, enc)) =
        try_create_hw_encoder(accept.selected_video_codec, width, height, fps)
    {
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
    let mut sender = match UspSender::bind_udp(
        sender_cfg,
        &creds,
        bind_addr,
        viewer_udp_addr,
        video_encoder,
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = capture.stop();
            reject(format!("udp_bind_failed: {e}"));
            return;
        }
    };
    let sender_udp_port = sender.local_addr().map_or(0, |a| a.port());
    if sender_udp_port == 0 {
        let _ = capture.stop();
        sender.shutdown();
        reject("udp_bind_failed: missing bound sender UDP port".to_owned());
        return;
    }
    accept.receiver_udp_port = sender_udp_port;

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

    if params
        .control
        .try_send(ControlMessage::StreamAccept {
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

    let control_for_err = params.control;
    run_sender_loop(
        width,
        height,
        fps,
        capture,
        sender,
        stop,
        Some(&move |err_reason: String| {
            let _ = control_for_err.try_send(ControlMessage::StreamStop {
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

struct ReceiverWorkerArgs {
    request_id: u64,
    session_id: u64,
    target: Option<DeviceId>,
    mode: StreamMode,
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
            let target_fps = f32::from(args.target_fps.clamp(1, 240) as u16);

            let mut window_start = Instant::now();
            let mut window_frames = 0u32;
            let mut last_rx_bytes = 0u64;
            let mut last_telemetry_at = Instant::now();
            let mut smoothed_fps = 0.0f32;
            let mut smoothed_kbps = 0u32;

            let build_telemetry =
                |rx: &UspReceiver, fps: f32, kbps: u32| -> StreamTelemetrySnapshot {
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
                    }
                };

            while !args.stop.load(Ordering::Acquire) {
                match receiver.poll_frame(Duration::from_millis(15)) {
                    Ok(Some(received)) => {
                        if args.stop.load(Ordering::Acquire) {
                            break;
                        }
                        let (frame_id, width, height, bgra_opt) = match received {
                            ReceivedFrame::Desktop { frame_id, .. } => {
                                let bgra = receiver.compositor().map(|c| c.framebuffer().to_vec());
                                (frame_id, args.width, args.height, bgra)
                            }
                            ReceivedFrame::Video {
                                frame_id, decoded, ..
                            } => {
                                let w = decoded.width;
                                let h = decoded.height;
                                let bgra = decoded.surface.read_bgra().ok();
                                (frame_id, w, h, bgra)
                            }
                        };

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

                        if let Some(bgra) = bgra_opt {
                            let telemetry = build_telemetry(&receiver, smoothed_fps, smoothed_kbps);
                            let decoded = UspDecodedFrame {
                                request_id: args.request_id,
                                session_id,
                                source: args.target.clone(),
                                frame_id,
                                width,
                                height,
                                logical_width: args.logical_width,
                                logical_height: args.logical_height,
                                bgra: Arc::new(bgra),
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
                    let telemetry = build_telemetry(&receiver, smoothed_fps, smoothed_kbps);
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
}
