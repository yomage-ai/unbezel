//! [`UspStreamManager`] wiring [`StreamSessionMachine`], [`ViewerPresentationHandle`],
//! [`MediaTransportDialer`], [`super::sender_pipeline`], and [`super::receiver_pipeline`] cleanly
//! with [`OrderedMutex`] lock ordering.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::{mpsc, oneshot};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_platform::ScreenCapture;
use unbezel_proto::{ControlMessage, DeviceId, DisplaySpec, MonitorRect, decode_frame};
use unbezel_stream::{
    AudioConfig, ChromaFormat, MediaDatagramTransport, PollMode, ReceiverConfig, SenderConfig,
    SessionCredentials, StreamMode, TransportMode, UspReceiver, UspSender, VsyncPllConfig,
    build_stream_offer, wire_to_video_codec,
};
use unbezel_stream_transport::{SAFE_ETHERNET_MTU, SessionRole, TransportKind, UdpMediaTransport};
use unbezel_transport::PeerFingerprint;

use crate::{
    hub::HubNotification,
    log_store::UnbezelLogStore,
    telemetry::{UspDiagnosticsRegistry, UspStartupTiming, UspStreamDiagnostics},
};

use super::{
    presentation::{ViewerPresentationHandle, ViewerPresentationReader},
    receiver_pipeline::{
        DecoderCacheKey, MAX_CACHED_RECEIVER_DECODERS, PrebuiltReceiverDecoder,
        ReceiverDecoderCache, ReceiverWorkerArgs, acquire_receiver_decoder,
        build_audio_render_sink, configure_wan_relay_receiver, has_cached_decoder,
        predict_receiver_decoder_key, recycle_prebuilt_in_background, spawn_decoder_prebuild,
        spawn_receiver_worker,
    },
    sender_pipeline::{
        LoopbackCodecs, SenderLifecycleParams, SenderWorkerArgs, build_and_start_audio_capture,
        build_and_start_capture, build_cursor_source, build_loopback_codecs,
        configure_production_sender, configure_wan_relay_sender, run_remote_sender_lifecycle,
        spawn_sender_worker,
    },
    session_machine::{
        ActiveSenderEntry, ActiveViewerEntry, IncomingAcceptDecision, PendingOfferEntry,
        StreamSessionMachine, ViewerStopOutcome,
    },
    transport_dialer::{
        MediaTransportDialer, PreboundUbr3Relay, bind_usp_udp_transport,
        shutdown_optional_transports, shutdown_transport_in_background, shutdown_udp_in_background,
    },
    types::{
        FinishFlagGuard, IncomingOfferParams, MAX_NEGOTIATION_PAYLOAD_BYTES, MAX_STREAM_HEIGHT,
        MAX_STREAM_WIDTH, MIN_STREAM_DIM, OFFER_NEGOTIATION_TTL, PRODUCTION_REASSEMBLER_SLOTS,
        PRODUCTION_UDP_POOL_CAPACITY, PendingSenderResize, PreparedRemoteOffer, RemoteOfferParams,
        StartedLocalStream, USP_PREWARM_SKIPPED_DISPLAY_ASLEEP, UdpBindPolicy, UspCaptureMode,
        UspStreamRequest, WAN_RELAY_DEFAULT_MAX_WIDTH, WAN_RELAY_HIGH_RTT_MAX_FPS,
        WAN_RELAY_HIGH_RTT_THRESHOLD_US, WireStreamAcceptPayload, WireStreamOfferPayload,
        WorkerCountGuard, WorkerExitGuard, WorkerExitSignal, WorkerHandle, codec_mode_label,
        compute_stream_dimensions, decode_wire_stream_offer, derive_usp_exporter_secret,
        encode_wire_stream_offer, is_error_stop_reason, local_viewer_usp_capabilities,
        random_bytes_16, random_bytes_32, resolve_display_selection, resolve_viewer_offer_mode,
        stream_mode_label, transport_kind_label,
    },
    worker_stop::WorkerStop,
};

pub(super) struct PendingViewerStream {
    pub(super) request_id: u64,
    pub(super) session_id: u64,
    pub(super) peer_id: DeviceId,
    pub(super) remote_ip: IpAddr,
    pub(super) display_index: u32,
    pub(super) logical_origin_x: f32,
    pub(super) logical_origin_y: f32,
    pub(super) creds: SessionCredentials,
    pub(super) udp: Option<Arc<UdpMediaTransport>>,
    pub(super) quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    pub(super) quic_backup: Option<Arc<dyn MediaDatagramTransport>>,
    pub(super) prebuild_decoder: Option<PrebuiltReceiverDecoder>,
    pub(super) presentation: ViewerPresentationHandle,
    pub(super) rtt_us: Arc<AtomicU64>,
    pub(super) peer_relayed: bool,
    pub(super) offer_started_at: Instant,
    #[allow(dead_code)]
    pub(super) deadline: Instant,
    pub(super) reply: Option<oneshot::Sender<Result<u64, String>>>,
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

pub(super) struct ActiveViewerStream {
    pub(super) request_id: u64,
    pub(super) session_id: u64,
    pub(super) target: Option<DeviceId>,
    pub(super) rtt_us: Arc<AtomicU64>,
    pub(super) audio_muted: Arc<AtomicBool>,
    pub(super) first_frame_received: Arc<AtomicBool>,
    pub(super) finished: Arc<AtomicBool>,
    pub(super) presentation: ViewerPresentationHandle,
    pub(super) local_tx_exit: Option<Arc<WorkerExitSignal>>,
    pub(super) worker: WorkerHandle,
}

struct ActiveSenderStream {
    session_id: u64,
    display_index: u32,
    audio_enabled: bool,
    finished: Arc<AtomicBool>,
    exit_signal: Arc<WorkerExitSignal>,
    pending_resize: PendingSenderResize,
    worker: WorkerHandle,
}

/// Tracks active and pending USP live streams inside [`crate::DeskHubRuntime`].
pub(crate) struct UspStreamManager {
    pub(super) next_session_id: u64,
    machine: StreamSessionMachine,
    dialer: MediaTransportDialer,
    pub(super) pending_viewers: HashMap<DeviceId, PendingViewerStream>,
    pub(super) active_viewers: HashMap<u64, ActiveViewerStream>,
    active_senders: HashMap<DeviceId, ActiveSenderStream>,
    retiring_sender_exits: Vec<Arc<WorkerExitSignal>>,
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
            .field("keep_warm_deadlines", &self.machine.keep_warm_count())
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
        let machine = StreamSessionMachine::with_random_session_id_start();
        let next_session_id = machine.next_session_id();
        Self {
            next_session_id,
            machine,
            dialer: MediaTransportDialer::default(),
            pending_viewers: HashMap::new(),
            active_viewers: HashMap::new(),
            active_senders: HashMap::new(),
            retiring_sender_exits: Vec::new(),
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
        self.dialer.set_wan_config(stun_server, relay_server);
    }

    #[allow(dead_code)]
    pub(crate) const fn wan_stun_server(&self) -> Option<SocketAddr> {
        self.dialer.wan_stun_server()
    }

    pub(crate) fn set_use_null_audio_sink(&mut self, use_null: bool) {
        self.use_null_audio_sink = use_null;
    }

    /// Marks `peer_id` as requiring `TransportMode::QuicDatagramFallback` for upcoming offers
    /// until `UDP_UNREACHABLE_REMEMBER_TTL` expires or the peer disconnects.
    #[allow(dead_code)]
    pub(crate) fn mark_peer_udp_unreachable(&mut self, peer_id: DeviceId, now: Instant) {
        self.machine.mark_peer_udp_unreachable(peer_id, now);
    }

    pub(crate) fn active_worker_count(&self) -> usize {
        self.active_workers.load(Ordering::Acquire)
    }

    /// Returns a lock-free session-scoped [`ViewerPresentationReader`] for `session_id` if active
    /// or pending.
    #[allow(dead_code)]
    pub(crate) fn viewer_presentation_reader(
        &self,
        session_id: u64,
    ) -> Option<ViewerPresentationReader> {
        if let Some(active) = self.active_viewers.get(&session_id) {
            return Some(active.presentation.reader());
        }
        self.pending_viewers
            .values()
            .find(|p| p.session_id == session_id)
            .map(|p| p.presentation.reader())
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

    pub(crate) fn park_viewer_stream_keep_warm(
        &mut self,
        session_id: u64,
        timeout_ms: u64,
        now: Instant,
    ) -> bool {
        self.machine.park_keep_warm(session_id, timeout_ms, now)
    }

    pub(crate) fn cancel_viewer_keep_warm(&mut self, session_id: Option<u64>) -> bool {
        self.machine.cancel_keep_warm(session_id)
    }

    pub(crate) fn cancel_viewer_keep_warm_for_peer(&mut self, peer_id: &DeviceId) {
        self.machine.cancel_keep_warm_for_peer(peer_id);
    }

    pub(crate) fn next_keep_warm_deadline(&self) -> Option<Instant> {
        self.machine.next_keep_warm_deadline()
    }

    pub(crate) fn sweep_expired_keep_warms(&mut self, now: Instant) -> Vec<(DeviceId, u64)> {
        let expired_sids = self.machine.take_expired_keep_warm_sessions(now);
        let mut remote_stops = Vec::new();
        for sid in expired_sids {
            remote_stops.extend(self.stop_viewer_stream(Some(sid), "keep-warm idle expired"));
        }
        remote_stops
    }

    pub(crate) fn prune_finished_viewers(&mut self) -> Vec<(Option<DeviceId>, u64)> {
        let finished_sids: Vec<u64> = self
            .active_viewers
            .iter()
            .filter(|(_, v)| v.finished.load(Ordering::Acquire))
            .map(|(&sid, _)| sid)
            .collect();
        let mut pruned = Vec::with_capacity(finished_sids.len());
        for sid in finished_sids {
            let _ = self.machine.prune_viewer(sid);
            if let Some(active) = self.active_viewers.remove(&sid) {
                pruned.push((active.target, sid));
            }
        }
        pruned
    }

    fn prune_retiring_sender_exits(&mut self) {
        self.retiring_sender_exits.retain(|sig| !sig.is_exited());
    }

    fn snapshot_retiring_sender_exits(&mut self) -> Vec<Arc<WorkerExitSignal>> {
        self.prune_retiring_sender_exits();
        self.retiring_sender_exits.clone()
    }

    fn record_retiring_sender_exit(&mut self, exit_signal: &Arc<WorkerExitSignal>) {
        self.prune_retiring_sender_exits();
        if !exit_signal.is_exited() {
            self.retiring_sender_exits.push(Arc::clone(exit_signal));
        }
    }

    fn retire_sender_stream(&mut self, sender: ActiveSenderStream) {
        self.record_retiring_sender_exit(&sender.exit_signal);
        sender.worker.stop_in_background();
    }

    pub(crate) fn prune_finished_senders(&mut self) -> Vec<DeviceId> {
        self.prune_retiring_sender_exits();
        let finished_ids: Vec<DeviceId> = self
            .active_senders
            .iter()
            .filter(|(_, s)| s.finished.load(Ordering::Acquire))
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        for id in &finished_ids {
            let _ = self.machine.prune_sender(id);
            self.active_senders.remove(id);
        }
        finished_ids
    }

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

    pub(crate) fn stop_outgoing_senders(
        &mut self,
        peer_id: Option<&DeviceId>,
    ) -> Vec<(DeviceId, u64)> {
        let _ = self.prune_finished_senders();
        let stopped_entries = self.machine.stop_outgoing_senders(peer_id);
        let mut stopped = Vec::with_capacity(stopped_entries.len());
        for entry in stopped_entries {
            if let Some(sender) = self.active_senders.remove(&entry.peer_id) {
                stopped.push((entry.peer_id, sender.session_id));
                self.retire_sender_stream(sender);
            }
        }
        stopped
    }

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

    pub(super) fn alloc_session_id(&mut self) -> u64 {
        self.machine.set_next_session_id(self.next_session_id);
        let id = self.machine.alloc_session_id();
        self.next_session_id = self.machine.next_session_id();
        id
    }

    /// Starts an encrypted UDP local loopback USP stream (`target = None`) for self-testing
    /// capture, codec, FEC, AEAD UDP transport, and BGRA UI rendering without a remote peer.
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
        let replaced = self.machine.replace_local_loopback_viewers();
        let _ = self.apply_viewer_stop_outcome(replaced, "replaced by local stream", false);

        let session_id = self.alloc_session_id();
        let (eff_display_index, selected_display, logical_origin_x, logical_origin_y) =
            resolve_display_selection(local_display, local_monitors, request.display_index);
        let (width, height, logical_width, logical_height) =
            compute_stream_dimensions(selected_display, request.max_width);
        let fps = request.target_fps.clamp(1, 240);

        let cursor_source = build_cursor_source(
            capture_mode,
            unbezel_stream_hw::CursorCaptureConfig {
                display_origin_x: logical_origin_x,
                display_origin_y: logical_origin_y,
                logical_width,
                logical_height,
                stream_width: width,
                stream_height: height,
            },
        );
        let stop = Arc::new(WorkerStop::default());
        let (mut capture, _) = build_and_start_capture(
            &stop,
            capture_mode,
            screen_capture,
            eff_display_index,
            width,
            height,
            fps,
            cursor_source.is_none(),
            request.enable_audio,
        )?;
        let audio_capture =
            build_and_start_audio_capture(&stop, capture_mode, request.enable_audio);

        let creds = build_loopback_credentials(local_device_id, local_fingerprint, session_id)?;
        let LoopbackCodecs {
            mode: effective_mode,
            codec: selected_codec,
            chroma: loopback_chroma,
            initial_bitrate_bps: loopback_initial_bps,
            encoder: video_encoder,
            decoder: video_decoder,
        } = build_loopback_codecs(request.mode, width, height, fps);

        let (sender, receiver) = match build_loopback_endpoints(
            &creds,
            width,
            height,
            fps,
            effective_mode,
            selected_codec,
            loopback_initial_bps,
            video_encoder,
            video_decoder,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = capture.stop();
                return Err(err);
            }
        };

        self.spawn_local_loopback_workers(
            session_id,
            request,
            capture_mode,
            eff_display_index,
            width,
            height,
            logical_width,
            logical_height,
            logical_origin_x,
            logical_origin_y,
            fps,
            effective_mode,
            selected_codec,
            loopback_chroma,
            stop,
            capture,
            cursor_source,
            audio_capture,
            sender,
            receiver,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn spawn_local_loopback_workers(
        &mut self,
        session_id: u64,
        request: UspStreamRequest,
        capture_mode: UspCaptureMode,
        eff_display_index: u32,
        width: u32,
        height: u32,
        logical_width: u32,
        logical_height: u32,
        logical_origin_x: f32,
        logical_origin_y: f32,
        fps: u32,
        effective_mode: StreamMode,
        selected_codec: unbezel_stream::CodecMode,
        loopback_chroma: ChromaFormat,
        stop: Arc<WorkerStop>,
        capture: Box<dyn unbezel_stream_hw::VideoCaptureSource>,
        cursor_source: Option<Box<dyn unbezel_stream_hw::CursorCaptureSource>>,
        audio_capture: Option<Box<dyn unbezel_stream_hw::AudioCaptureSource>>,
        sender: UspSender,
        receiver: UspReceiver,
    ) -> Result<StartedLocalStream, String> {
        let rtt_us = Arc::new(AtomicU64::new(350));
        let audio_muted = Arc::new(AtomicBool::new(false));
        let audio_sink = build_audio_render_sink(capture_mode, request.enable_audio);
        let tx_exit = WorkerExitSignal::new();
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
            exit_signal: Arc::clone(&tx_exit),
            active_workers: Arc::clone(&self.active_workers),
            on_fatal_error: None,
        })?;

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
        self.register_local_loopback_diag(
            session_id,
            effective_mode,
            &loopback_codec,
            width,
            height,
        );
        let presentation = ViewerPresentationHandle::for_session(session_id);
        let first_frame_received = Arc::new(AtomicBool::new(false));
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
            presentation_reader: Some(presentation.reader()),
            target_px_override: None,
            first_frame_received: Arc::clone(&first_frame_received),
            finished: Arc::clone(&finished),
            diag: Arc::clone(&self.diag),
            log_store: self.log_store.clone(),
            stop: Arc::clone(&stop),
            active_workers: Arc::clone(&self.active_workers),
            notify_tx: self.notify_tx.clone(),
        }) {
            Ok(t) => t,
            Err(err) => {
                self.abort_local_loopback_spawn(
                    request.request_id,
                    session_id,
                    &stop,
                    tx_thread,
                    presentation,
                    &err,
                );
                return Err(err);
            }
        };

        self.commit_active_viewer(ActiveViewerStream {
            request_id: request.request_id,
            session_id,
            target: None,
            rtt_us,
            audio_muted,
            first_frame_received,
            finished,
            presentation,
            local_tx_exit: Some(tx_exit),
            worker: WorkerHandle {
                stop,
                threads: vec![tx_thread, rx_thread],
            },
        });

        Ok(StartedLocalStream {
            session_id,
            prev_remote_stop: None,
        })
    }

    fn register_local_loopback_diag(
        &self,
        session_id: u64,
        effective_mode: StreamMode,
        codec_label: &str,
        width: u32,
        height: u32,
    ) {
        self.diag.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "local-loopback".to_owned(),
            session_id,
            transport: "UDP".to_owned(),
            mode: stream_mode_label(effective_mode).to_owned(),
            codec: codec_label.to_owned(),
            width,
            height,
            loopback: true,
            ..UspStreamDiagnostics::default()
        });
    }

    fn abort_local_loopback_spawn(
        &self,
        request_id: u64,
        session_id: u64,
        stop: &Arc<WorkerStop>,
        tx_thread: std::thread::JoinHandle<()>,
        presentation: ViewerPresentationHandle,
        err: &str,
    ) {
        stop.cancel();
        let _ = tx_thread.join();
        self.diag
            .mark_stream_stopped("receiver", session_id, Some(err.to_owned()));
        drop(presentation);
        let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
            request_id,
            session_id,
            target: None,
            reason: err.to_owned(),
            is_error: true,
        });
    }

    fn commit_active_viewer(&mut self, stream: ActiveViewerStream) {
        self.machine.commit_active_viewer(ActiveViewerEntry {
            session_id: stream.session_id,
            request_id: stream.request_id,
            target: stream.target.clone(),
        });
        self.active_viewers.insert(stream.session_id, stream);
    }

    pub(crate) fn start_remote_offer(
        &mut self,
        params: RemoteOfferParams,
    ) -> Result<PreparedRemoteOffer, String> {
        self.start_remote_offer_with_transport(params, UdpBindPolicy::PreferRawUdp, None)
    }

    pub(crate) fn start_remote_offer_with_transport(
        &mut self,
        params: RemoteOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    ) -> Result<PreparedRemoteOffer, String> {
        self.start_remote_offer_internal(params, bind_policy, quic_fallback, None, None, false)
    }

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

    pub(crate) fn switch_pending_viewer_to_quic_backup(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
    ) {
        let has_live_backup = self
            .pending_viewers
            .get(peer_id)
            .is_some_and(|p| p.session_id == session_id && p.quic_backup.is_some());
        if self
            .machine
            .switch_pending_to_quic_backup(peer_id, session_id, has_live_backup)
            && let Some(pending) = self.pending_viewers.get_mut(peer_id)
            && let Some(backup) = pending.quic_backup.take()
            && let Some(unused_ubr3) = pending.quic_fallback.replace(backup)
        {
            shutdown_transport_in_background(unused_ubr3);
        }
    }

    fn start_remote_offer_internal(
        &mut self,
        params: RemoteOfferParams,
        bind_policy: UdpBindPolicy,
        mut quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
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
            speculative_prewarm,
            reply,
        } = params;

        let replaced = self.machine.replace_peer_viewer(&target_peer);
        let prev_remote_stop = self
            .apply_viewer_stop_outcome(replaced, "replaced by new stream", false)
            .pop();

        let session_id = self.alloc_session_id();
        let (eff_display_index, selected_display, logical_origin_x, logical_origin_y) =
            resolve_display_selection(target_display, &target_monitors, request.display_index);
        let stream_id = eff_display_index.min(15) as u8;

        let prefer_quic = self
            .machine
            .should_prefer_quic_fallback(&target_peer, Instant::now());
        let effective_policy =
            self.dialer
                .effective_offer_policy(bind_policy, prefer_quic, quic_fallback.is_some());
        let is_relayed_offer = prebound_ubr3.is_some()
            || matches!(
                effective_policy,
                UdpBindPolicy::EncryptedRelayOnly | UdpBindPolicy::QuicFallbackOnly
            );
        let (width, height, fps) = compute_remote_offer_profile(
            selected_display,
            target_is_phone,
            is_relayed_offer,
            initial_rtt_us,
            &request,
        );

        let build = self.build_remote_offer_payload(
            &viewer_id,
            &target_peer,
            session_id,
            stream_id,
            remote_addr.ip(),
            remote_cert_fp,
            effective_policy,
            is_relayed_offer,
            initial_rtt_us,
            width,
            height,
            fps,
            &request,
            speculative_prewarm,
            prebound_ubr3,
            &mut quic_fallback,
            &mut quic_backup,
        );

        let built = match build {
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

        if built.fell_back_from_udp {
            self.machine
                .mark_peer_udp_unreachable(target_peer.clone(), Instant::now());
        }

        Ok(self.stage_pending_remote_offer(
            session_id,
            request,
            target_peer,
            selected_display,
            target_is_phone,
            remote_addr.ip(),
            eff_display_index,
            logical_origin_x,
            logical_origin_y,
            width,
            height,
            initial_rtt_us,
            peer_relayed,
            prev_remote_stop,
            quic_backup,
            reply,
            built,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_pending_remote_offer(
        &mut self,
        session_id: u64,
        request: UspStreamRequest,
        target_peer: DeviceId,
        selected_display: DisplaySpec,
        target_is_phone: bool,
        remote_ip: IpAddr,
        eff_display_index: u32,
        logical_origin_x: f32,
        logical_origin_y: f32,
        width: u32,
        height: u32,
        initial_rtt_us: u64,
        peer_relayed: bool,
        prev_remote_stop: Option<(DeviceId, u64)>,
        quic_backup: Option<Arc<dyn MediaDatagramTransport>>,
        reply: oneshot::Sender<Result<u64, String>>,
        built: BuiltOfferParts,
    ) -> PreparedRemoteOffer {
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

        let now = Instant::now();
        let deadline = now + OFFER_NEGOTIATION_TTL;
        let presentation = ViewerPresentationHandle::for_session(session_id);
        self.machine.install_pending_offer(PendingOfferEntry {
            session_id,
            request_id: request.request_id,
            peer_id: target_peer.clone(),
            has_quic_backup: quic_backup.is_some(),
            deadline,
        });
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
                creds: built.creds,
                udp: built.udp,
                quic_fallback: built.quic_fallback,
                quic_backup,
                prebuild_decoder,
                presentation,
                rtt_us: Arc::new(AtomicU64::new(initial_rtt_us)),
                peer_relayed,
                offer_started_at: now,
                deadline,
                reply: Some(reply),
            },
        );

        PreparedRemoteOffer {
            session_id,
            udp_port: built.viewer_udp_port,
            offer_bytes: built.offer_bytes,
            prev_remote_stop,
            quic_fallback_only: built.quic_fallback_only,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_remote_offer_payload(
        &self,
        viewer_id: &DeviceId,
        target_peer: &DeviceId,
        session_id: u64,
        stream_id: u8,
        remote_ip: IpAddr,
        remote_cert_fp: PeerFingerprint,
        effective_policy: UdpBindPolicy,
        is_relayed_offer: bool,
        initial_rtt_us: u64,
        width: u32,
        height: u32,
        fps: u32,
        request: &UspStreamRequest,
        speculative_prewarm: bool,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        quic_fallback: &mut Option<Arc<dyn MediaDatagramTransport>>,
        quic_backup: &mut Option<Arc<dyn MediaDatagramTransport>>,
    ) -> Result<BuiltOfferParts, String> {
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

        let dialed = self.dialer.dial_viewer_offer(
            effective_policy,
            remote_ip,
            &creds,
            prebound_ubr3,
            quic_fallback,
            quic_backup,
        )?;
        let resolved = dialed.resolved;

        let mut caps = local_viewer_usp_capabilities();
        let relayed_or_fallback = is_relayed_offer || resolved.fell_back_from_udp;
        if relayed_or_fallback {
            caps.supported_chroma_formats = vec![ChromaFormat::Yuv420];
        }
        caps.supports_audio_opus = request.enable_audio;
        caps.supported_ciphers = vec![creds.cipher_suite];
        caps.max_mtu = caps.max_mtu.min(resolved.initial_mtu as u16).max(512);
        let effective_mode = resolve_viewer_offer_mode(request.mode, &caps);

        let mut offer_cfg = SenderConfig::new(width, height, fps, effective_mode);
        offer_cfg.stream_id = stream_id;
        offer_cfg.initial_mtu = resolved.initial_mtu;
        if relayed_or_fallback {
            configure_wan_relay_sender(&mut offer_cfg, initial_rtt_us, None);
        }
        let audio_proposal = request.enable_audio.then(AudioConfig::stereo_low_latency);
        let mut offer =
            build_stream_offer(&offer_cfg, &creds, resolved.viewer_udp_port, audio_proposal)
                .map_err(|e| {
                    shutdown_optional_transports(
                        resolved.udp.clone(),
                        resolved.quic_fallback.clone(),
                    );
                    format!("failed to build USP StreamOffer: {e}")
                })?;
        offer.preferred_slices_per_frame = 1;
        offer.capabilities = caps;

        let wire_payload = WireStreamOfferPayload {
            offer,
            session_nonce,
            sender_cert_fp,
        };
        let offer_bytes =
            encode_wire_stream_offer(&wire_payload, speculative_prewarm).map_err(|e| {
                shutdown_optional_transports(resolved.udp.clone(), resolved.quic_fallback.clone());
                format!("failed to encode USP StreamOffer: {e}")
            })?;

        Ok(BuiltOfferParts {
            creds,
            udp: resolved.udp,
            quic_fallback: resolved.quic_fallback,
            viewer_udp_port: resolved.viewer_udp_port,
            fell_back_from_udp: resolved.fell_back_from_udp,
            quic_fallback_only: dialed.quic_fallback_only,
            offer_bytes,
        })
    }

    pub(crate) fn abort_pending_offer(&mut self, session_id: u64, err: String) {
        if let Some(entry) = self.machine.abort_pending_offer(session_id)
            && let Some(mut pending) = self.pending_viewers.remove(&entry.peer_id)
        {
            pending.shutdown_transports_in_background();
            if let Some(prebuilt) = pending.prebuild_decoder.take() {
                recycle_prebuilt_in_background(prebuilt, Arc::clone(&self.decoder_cache));
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(err));
            }
        }
    }

    pub(crate) fn handle_incoming_offer(&mut self, params: IncomingOfferParams) {
        self.handle_incoming_offer_with_transport(params, UdpBindPolicy::PreferRawUdp, None);
    }

    pub(crate) fn handle_incoming_offer_with_transport(
        &mut self,
        params: IncomingOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    ) {
        self.handle_incoming_offer_internal(params, bind_policy, quic_fallback, None, false);
    }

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

    fn handle_incoming_offer_internal(
        &mut self,
        params: IncomingOfferParams,
        bind_policy: UdpBindPolicy,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        peer_relayed: bool,
    ) {
        let session_id = params.session_id;
        let (payload, speculative_prewarm) = match validate_incoming_offer(&params) {
            Ok(p) => p,
            Err(reason) => {
                shutdown_optional_transports(None, quic_fallback);
                let _ = params
                    .control
                    .try_send(ControlMessage::StreamRejected { session_id, reason });
                return;
            }
        };

        let display_index = u32::from(payload.offer.stream_id).min(15);
        let audio_enabled = payload.offer.audio.is_some();
        let viewer_peer = params.viewer_peer.clone();

        if let Some(prev) = self.active_senders.remove(&viewer_peer) {
            let _ = self.machine.prune_sender(&viewer_peer);
            self.retire_sender_stream(prev);
        }
        let retiring_sender_exits = self.snapshot_retiring_sender_exits();

        let stop = Arc::new(WorkerStop::default());
        let stop_for_thread = Arc::clone(&stop);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_for_thread = Arc::clone(&finished);
        let exit_signal = WorkerExitSignal::new();
        let exit_signal_for_thread = Arc::clone(&exit_signal);
        let pending_resize: PendingSenderResize = Arc::new(OrderedMutex::new(
            None,
            LockRank::LEAF,
            "UspStreamManager::pending_resize",
        ));
        let pending_resize_for_thread = Arc::clone(&pending_resize);
        let active_workers = Arc::clone(&self.active_workers);
        let control_tx = params.control.clone();
        let control_on_err = params.control;
        let quic_on_err = quic_fallback.clone();
        let lifecycle_params = SenderLifecycleParams {
            viewer_peer: params.viewer_peer,
            viewer_ip: params.viewer_ip,
            viewer_udp_port: params.viewer_udp_port,
            session_id: params.session_id,
            local_device_id: params.local_device_id,
            local_display: params.local_display,
            local_monitors: params.local_monitors,
            capture_mode: params.capture_mode,
            screen_capture: params.screen_capture,
            wan_relay_server: self.dialer.wan_relay_server(),
            prebound_ubr3,
            peer_relayed,
            speculative_prewarm,
            pending_resize: pending_resize_for_thread,
            retiring_sender_exits,
            diag: Arc::clone(&self.diag),
            log_store: self.log_store.clone(),
        };

        active_workers.fetch_add(1, Ordering::AcqRel);
        let spawn_res = std::thread::Builder::new()
            .name(format!("unbezel-usp-tx-{session_id}"))
            .spawn(move || {
                let _guard = WorkerCountGuard::new(active_workers);
                let _done = FinishFlagGuard(finished_for_thread);
                let _exit = WorkerExitGuard(exit_signal_for_thread);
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
                self.commit_active_sender(
                    viewer_peer,
                    ActiveSenderStream {
                        session_id,
                        display_index,
                        audio_enabled,
                        finished,
                        exit_signal,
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

    fn commit_active_sender(&mut self, viewer_peer: DeviceId, sender: ActiveSenderStream) {
        let _ = self.machine.register_sender(ActiveSenderEntry {
            session_id: sender.session_id,
            peer_id: viewer_peer.clone(),
            display_index: sender.display_index,
            audio_enabled: sender.audio_enabled,
        });
        self.active_senders.insert(viewer_peer, sender);
    }

    pub(crate) fn handle_incoming_accept(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        sender_udp_port: u16,
        accept_bytes: &[u8],
    ) -> Result<bool, String> {
        match self.machine.resolve_incoming_accept(peer_id, session_id) {
            IncomingAcceptDecision::AlreadyActive => return Ok(true),
            IncomingAcceptDecision::Stale => return Ok(false),
            IncomingAcceptDecision::Promote(_) => {}
        }
        let mut pending = self
            .pending_viewers
            .remove(peer_id)
            .expect("machine and pending_viewers must remain synchronized");

        let validated = match validate_incoming_accept(&pending, sender_udp_port, accept_bytes) {
            Ok(v) => v,
            Err(err) => {
                self.fail_pending_viewer(pending, err.clone());
                return Err(err);
            }
        };

        let rx_transport = match select_accepted_rx_transport(
            &mut pending,
            validated.wire.accept.selected_transport,
            sender_udp_port,
        ) {
            Ok(t) => t,
            Err(err) => {
                self.fail_pending_viewer(pending, err.clone());
                return Err(err);
            }
        };

        let accept_received_at = Instant::now();
        let offer_to_accept_ms =
            u64::try_from(pending.offer_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let decoder_setup_started_at = Instant::now();
        let decoder_key = DecoderCacheKey {
            mode: validated.mode,
            codec: validated.wire.accept.selected_video_codec,
            width: validated.width,
            height: validated.height,
            chroma: validated.wire.accept.selected_chroma,
            bit_depth: validated.wire.accept.selected_bit_depth,
            hdr: validated.wire.accept.hdr_enabled,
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

        let receiver = match build_remote_usp_receiver(
            &validated,
            pending.creds.stream_id,
            Arc::clone(&rx_transport),
            video_decoder,
        ) {
            Ok(r) => r,
            Err(err) => {
                shutdown_transport_in_background(rx_transport);
                self.fail_pending_viewer(pending, err.clone());
                return Err(err);
            }
        };

        self.launch_accepted_viewer(
            peer_id,
            session_id,
            pending,
            &validated,
            rx_transport,
            receiver,
            decoder_key,
            decoder_source,
            accept_received_at,
            offer_to_accept_ms,
            decoder_setup_started_at,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register_receiver_accept_diag(
        &self,
        peer_id: &DeviceId,
        session_id: u64,
        validated: &ValidatedAccept,
        codec_label: &str,
        rx_transport_kind: TransportKind,
        peer_relayed: bool,
        offer_to_accept_ms: u64,
        receiver_decoder_setup_ms: u64,
        decoder_source: &'static str,
    ) {
        let transport_label = transport_kind_label(rx_transport_kind).to_owned();
        self.diag.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: peer_id.as_str().to_owned(),
            session_id,
            transport: transport_label.clone(),
            mode: stream_mode_label(validated.mode).to_owned(),
            codec: codec_label.to_owned(),
            width: validated.width,
            height: validated.height,
            relayed: peer_relayed || rx_transport_kind == TransportKind::EncryptedRelay,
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
                    validated.width,
                    validated.height,
                    codec_label,
                    transport_label,
                    offer_to_accept_ms,
                    receiver_decoder_setup_ms,
                    decoder_source
                ),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_accepted_viewer(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        mut pending: PendingViewerStream,
        validated: &ValidatedAccept,
        rx_transport: Arc<dyn MediaDatagramTransport>,
        receiver: UspReceiver,
        decoder_key: DecoderCacheKey,
        decoder_source: &'static str,
        accept_received_at: Instant,
        offer_to_accept_ms: u64,
        decoder_setup_started_at: Instant,
    ) -> Result<bool, String> {
        let request_id = pending.request_id;
        let _ = self.notify_tx.send(HubNotification::UspStreamStarted {
            request_id,
            session_id,
            target: Some(peer_id.clone()),
            width: validated.width,
            height: validated.height,
            mode: validated.mode,
        });

        let stop = Arc::new(WorkerStop::default());
        let audio_enabled = validated.wire.accept.audio.is_some();
        // Mobile remote sessions start muted by default (`audio_muted = true`) so unmuting works
        // live without renegotiating the stream and without unexpected speaker bursts on connect.
        let initial_audio_muted = cfg!(any(target_os = "ios", target_os = "android"));
        let audio_muted = Arc::new(AtomicBool::new(initial_audio_muted));
        let audio_mode = if self.use_null_audio_sink {
            UspCaptureMode::Synthetic
        } else {
            UspCaptureMode::Native
        };
        let audio_sink = build_audio_render_sink(audio_mode, audio_enabled);
        let receiver_decoder_setup_ms =
            u64::try_from(decoder_setup_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let rx_transport_kind = rx_transport.kind();
        let codec_label = codec_mode_label(validated.wire.accept.selected_video_codec).to_owned();
        self.register_receiver_accept_diag(
            peer_id,
            session_id,
            validated,
            &codec_label,
            rx_transport_kind,
            pending.peer_relayed,
            offer_to_accept_ms,
            receiver_decoder_setup_ms,
            decoder_source,
        );
        let decoder_cache_slot = self.decoder_cache_slot_for(validated, decoder_key);
        let first_frame_received = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let rx_thread = match spawn_receiver_worker(ReceiverWorkerArgs {
            request_id,
            session_id,
            target: Some(peer_id.clone()),
            mode: validated.mode,
            codec_label,
            chroma: validated.wire.accept.selected_chroma,
            transport_kind: rx_transport_kind,
            logical_width: validated.logical_width,
            logical_height: validated.logical_height,
            display_index: pending.display_index,
            logical_origin_x: pending.logical_origin_x,
            logical_origin_y: pending.logical_origin_y,
            target_fps: validated.fps,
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
            presentation_reader: Some(pending.presentation.reader()),
            target_px_override: None,
            first_frame_received: Arc::clone(&first_frame_received),
            finished: Arc::clone(&finished),
            diag: Arc::clone(&self.diag),
            log_store: self.log_store.clone(),
            stop: Arc::clone(&stop),
            active_workers: Arc::clone(&self.active_workers),
            notify_tx: self.notify_tx.clone(),
        }) {
            Ok(t) => t,
            Err(e) => {
                self.abort_accepted_viewer_spawn(peer_id, session_id, pending, rx_transport, &e);
                return Err(e);
            }
        };

        self.commit_active_viewer(ActiveViewerStream {
            request_id,
            session_id,
            target: Some(peer_id.clone()),
            rtt_us: pending.rtt_us,
            audio_muted,
            first_frame_received,
            finished,
            presentation: pending.presentation,
            local_tx_exit: None,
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

    fn decoder_cache_slot_for(
        &self,
        validated: &ValidatedAccept,
        decoder_key: DecoderCacheKey,
    ) -> Option<(DecoderCacheKey, ReceiverDecoderCache)> {
        if !self.use_null_audio_sink
            && validated.mode != StreamMode::SharpDesktop
            && wire_to_video_codec(validated.wire.accept.selected_video_codec).is_some()
        {
            Some((decoder_key, Arc::clone(&self.decoder_cache)))
        } else {
            None
        }
    }

    fn abort_accepted_viewer_spawn(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        mut pending: PendingViewerStream,
        rx_transport: Arc<dyn MediaDatagramTransport>,
        err: &str,
    ) {
        self.machine.abort_promoted_accept(session_id);
        self.diag
            .mark_stream_stopped("receiver", session_id, Some(err.to_owned()));
        shutdown_transport_in_background(rx_transport);
        if let Some(reply) = pending.reply.take() {
            let _ = reply.send(Err(err.to_owned()));
        }
        let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
            request_id: pending.request_id,
            session_id,
            target: Some(peer_id.clone()),
            reason: err.to_owned(),
            is_error: true,
        });
    }

    fn fail_pending_viewer(&mut self, pending: PendingViewerStream, err: String) {
        self.fail_pending_viewer_with_error_flag(pending, err, true);
    }

    fn fail_pending_viewer_with_error_flag(
        &mut self,
        mut pending: PendingViewerStream,
        err: String,
        is_error: bool,
    ) {
        self.machine.abort_promoted_accept(pending.session_id);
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
            is_error,
        });
    }

    pub(crate) fn handle_incoming_rejected(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        reason: String,
    ) -> bool {
        if self
            .machine
            .reject_pending_offer(peer_id, session_id)
            .is_some()
            && let Some(pending) = self.pending_viewers.remove(peer_id)
        {
            let is_error = reason != USP_PREWARM_SKIPPED_DISPLAY_ASLEEP;
            self.fail_pending_viewer_with_error_flag(pending, reason, is_error);
            return true;
        }
        false
    }

    pub(crate) fn handle_incoming_stop(
        &mut self,
        peer_id: &DeviceId,
        session_id: u64,
        reason: Option<String>,
    ) {
        let outcome = self.machine.handle_incoming_stop(peer_id, session_id);
        if outcome.sender.is_some()
            && let Some(sender) = self.active_senders.remove(peer_id)
        {
            self.retire_sender_stream(sender);
        }
        if outcome.pending.is_some()
            && let Some(mut pending) = self.pending_viewers.remove(peer_id)
        {
            let msg = reason
                .clone()
                .unwrap_or_else(|| "remote peer stopped stream".to_owned());
            let is_error = is_error_stop_reason(&msg);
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
        if outcome.active.is_some()
            && let Some(active) = self.active_viewers.remove(&session_id)
        {
            let msg = reason.unwrap_or_else(|| "remote peer stopped stream".to_owned());
            let is_error = is_error_stop_reason(&msg);
            if let Some(ref tx_exit) = active.local_tx_exit {
                self.record_retiring_sender_exit(tx_exit);
            }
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

    pub(crate) fn active_viewer_has_received_frame(&self, peer_id: &DeviceId) -> bool {
        self.active_viewers.values().any(|viewer| {
            viewer.target.as_ref() == Some(peer_id)
                && !viewer.finished.load(Ordering::Acquire)
                && viewer.first_frame_received.load(Ordering::Acquire)
        })
    }

    #[cfg(test)]
    pub(crate) fn has_active_viewer_session(&self, session_id: u64) -> bool {
        self.active_viewers.contains_key(&session_id)
    }

    #[cfg(test)]
    pub(crate) fn mark_active_viewer_first_frame_for_test(&self, session_id: u64) {
        if let Some(viewer) = self.active_viewers.get(&session_id) {
            viewer.first_frame_received.store(true, Ordering::Release);
        }
    }

    pub(crate) fn stop_viewer_stream(
        &mut self,
        session_id: Option<u64>,
        reason: &str,
    ) -> Vec<(DeviceId, u64)> {
        let outcome = self.machine.stop_viewer(session_id);
        self.apply_viewer_stop_outcome(outcome, reason, true)
    }

    pub(crate) fn stop_viewer_stream_for_target(
        &mut self,
        target: Option<&DeviceId>,
        reason: &str,
    ) -> Vec<(DeviceId, u64)> {
        let outcome = self.machine.stop_viewer_for_target(target);
        self.apply_viewer_stop_outcome(outcome, reason, true)
    }

    fn apply_viewer_stop_outcome(
        &mut self,
        outcome: ViewerStopOutcome,
        reason: &str,
        emit_stopped: bool,
    ) -> Vec<(DeviceId, u64)> {
        let mut remote_to_notify = Vec::new();
        for entry in outcome.stopped_pending {
            if let Some(pending) = self.pending_viewers.remove(&entry.peer_id) {
                remote_to_notify.push(self.finish_stopped_pending_viewer(
                    pending,
                    reason,
                    emit_stopped,
                ));
            }
        }
        for entry in outcome.stopped_active {
            if let Some(active) = self.active_viewers.remove(&entry.session_id)
                && let Some(remote) =
                    self.finish_stopped_active_viewer(active, reason, emit_stopped)
            {
                remote_to_notify.push(remote);
            }
        }
        remote_to_notify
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
        &mut self,
        active: ActiveViewerStream,
        reason: &str,
        emit_stopped: bool,
    ) -> Option<(DeviceId, u64)> {
        let sid = active.session_id;
        let target = active.target.clone();
        if let Some(ref tx_exit) = active.local_tx_exit {
            self.record_retiring_sender_exit(tx_exit);
        }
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

    pub(crate) fn stop_all_for_peer(&mut self, peer_id: &DeviceId, reason: &str) {
        let outcome = self.machine.stop_all_for_peer(peer_id);
        if outcome.stopped_sender.is_some()
            && let Some(sender) = self.active_senders.remove(peer_id)
        {
            self.retire_sender_stream(sender);
        }
        if outcome.stopped_pending.is_some()
            && let Some(mut pending) = self.pending_viewers.remove(peer_id)
        {
            let sid = pending.session_id;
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
        for entry in outcome.stopped_active {
            if let Some(active) = self.active_viewers.remove(&entry.session_id) {
                if let Some(ref tx_exit) = active.local_tx_exit {
                    self.record_retiring_sender_exit(tx_exit);
                }
                active.worker.stop_in_background();
                let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
                    request_id: active.request_id,
                    session_id: entry.session_id,
                    target: Some(peer_id.clone()),
                    reason: format!("peer disconnected: {reason}"),
                    is_error: true,
                });
            }
        }
    }

    pub(crate) fn enforce_sender_permissions<F>(&mut self, is_allowed: F) -> Vec<(DeviceId, u64)>
    where
        F: FnMut(&DeviceId) -> bool,
    {
        let revoked_entries = self.machine.enforce_sender_permissions(is_allowed);
        let mut stopped = Vec::with_capacity(revoked_entries.len());
        for entry in revoked_entries {
            if let Some(sender) = self.active_senders.remove(&entry.peer_id) {
                stopped.push((entry.peer_id, sender.session_id));
                self.retire_sender_stream(sender);
            }
        }
        stopped
    }

    pub(crate) fn sweep_expired_offers(&mut self, now: Instant) -> Vec<(DeviceId, u64)> {
        let expired_entries = self.machine.sweep_expired_offers(now);
        let mut expired = Vec::with_capacity(expired_entries.len());
        for entry in expired_entries {
            if let Some(pending) = self.pending_viewers.remove(&entry.peer_id) {
                expired.push((pending.peer_id.clone(), pending.session_id));
                self.fail_pending_viewer(
                    pending,
                    "stream negotiation timed out waiting for peer".to_owned(),
                );
            }
        }
        expired
    }

    pub(crate) fn shutdown_all(&mut self) {
        let _ = self.machine.shutdown_all();
        for (_, mut pending) in self.pending_viewers.drain() {
            pending.shutdown_transports_sync();
            if let Some(prebuilt) = pending.prebuild_decoder.take() {
                let _ = prebuilt.handle.join();
            }
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err("hub shut down".to_owned()));
            }
        }

        for active in self.active_viewers.values() {
            active.worker.signal_stop();
        }
        for sender in self.active_senders.values() {
            sender.worker.signal_stop();
        }

        for (_, active) in self.active_viewers.drain() {
            active.worker.stop_and_join();
        }
        for (_, sender) in self.active_senders.drain() {
            sender.worker.stop_and_join();
        }
        let never_stop = WorkerStop::default();
        let shutdown_deadline = Instant::now() + super::types::SENDER_CAPTURE_HANDOVER_TIMEOUT;
        for retiring in self.retiring_sender_exits.drain(..) {
            let remaining = shutdown_deadline.saturating_duration_since(Instant::now());
            let _ = retiring.wait_until_exited_or_stopped(&never_stop, remaining);
        }
        let cached = if let Ok(mut guard) = self.decoder_cache.lock() {
            std::mem::take(&mut *guard)
        } else {
            Vec::new()
        };
        drop(cached);
    }
}

struct BuiltOfferParts {
    creds: SessionCredentials,
    udp: Option<Arc<UdpMediaTransport>>,
    quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    viewer_udp_port: u16,
    fell_back_from_udp: bool,
    quic_fallback_only: bool,
    offer_bytes: Vec<u8>,
}

struct ValidatedAccept {
    wire: WireStreamAcceptPayload,
    width: u32,
    height: u32,
    fps: u32,
    mode: StreamMode,
    logical_width: u32,
    logical_height: u32,
}

fn compute_remote_offer_profile(
    selected_display: DisplaySpec,
    target_is_phone: bool,
    is_relayed_offer: bool,
    initial_rtt_us: u64,
    request: &UspStreamRequest,
) -> (u32, u32, u32) {
    let effective_max_width =
        if is_relayed_offer && !target_is_phone && request.max_width >= MAX_STREAM_WIDTH {
            WAN_RELAY_DEFAULT_MAX_WIDTH
        } else {
            request.max_width
        };
    let (width, height, _, _) = compute_stream_dimensions(selected_display, effective_max_width);
    let mut fps = request.target_fps.clamp(1, 240);
    if is_relayed_offer && initial_rtt_us >= WAN_RELAY_HIGH_RTT_THRESHOLD_US {
        fps = fps.min(WAN_RELAY_HIGH_RTT_MAX_FPS);
    }
    (width, height, fps)
}

fn build_loopback_credentials(
    local_device_id: &DeviceId,
    local_fingerprint: &str,
    session_id: u64,
) -> Result<SessionCredentials, String> {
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
    SessionCredentials::new(exporter_secret, usp_session_id, 0)
        .map_err(|e| format!("failed to build USP credentials: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn build_loopback_endpoints(
    creds: &SessionCredentials,
    width: u32,
    height: u32,
    fps: u32,
    effective_mode: StreamMode,
    selected_codec: unbezel_stream::CodecMode,
    loopback_initial_bps: u64,
    video_encoder: Option<Box<dyn unbezel_stream_hw::HardwareVideoEncoder>>,
    video_decoder: Option<Box<dyn unbezel_stream_hw::HardwareVideoDecoder>>,
) -> Result<(UspSender, UspReceiver), String> {
    let rx_udp = bind_usp_udp_transport(
        creds,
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
        creds,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        SocketAddr::from((Ipv4Addr::LOCALHOST, rx_port)),
        video_encoder,
    )
    .map_err(|e| {
        rx_udp.shutdown();
        format!("failed to bind local USP sender: {e}")
    })?;
    let tx_port = sender
        .local_addr()
        .ok_or_else(|| "local USP sender missing bound address".to_owned())?
        .port();
    rx_udp.set_peer_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, tx_port)));

    let mut rx_cfg = ReceiverConfig::new(width, height, fps, effective_mode);
    rx_cfg.vsync_pll =
        VsyncPllConfig::for_refresh_hz(f64::from(unbezel_stream_hw::local_display_refresh_hz()));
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
        rx_udp.shutdown();
        format!("failed to create local USP receiver: {e}")
    })?;
    Ok((sender, receiver))
}

fn validate_incoming_offer(
    params: &IncomingOfferParams,
) -> Result<(WireStreamOfferPayload, bool), String> {
    if params.offer_bytes.len() > MAX_NEGOTIATION_PAYLOAD_BYTES {
        return Err("invalid_offer: offer payload exceeds limit".to_owned());
    }
    let (payload, speculative_prewarm) = decode_wire_stream_offer(&params.offer_bytes)
        .map_err(|e| format!("invalid_offer: failed to decode offer: {e}"))?;
    payload
        .offer
        .validate()
        .map_err(|e| format!("invalid_offer: {e}"))?;
    if !params.local_fingerprint.trim().is_empty() {
        let offered_fp = PeerFingerprint(payload.sender_cert_fp);
        let local_fp = params.local_fingerprint.trim();
        if !local_fp.eq_ignore_ascii_case(&offered_fp.short_code())
            && !local_fp.eq_ignore_ascii_case(&offered_fp.full_hex())
        {
            return Err("identity_mismatch: peer certificate fingerprint mismatch".to_owned());
        }
    }
    if payload.offer.preferred_transport == TransportMode::RawUdp && params.viewer_udp_port == 0 {
        return Err("invalid_offer: viewer UDP port must be non-zero for RawUdp".to_owned());
    }
    Ok((payload, speculative_prewarm))
}

fn validate_incoming_accept(
    pending: &PendingViewerStream,
    sender_udp_port: u16,
    accept_bytes: &[u8],
) -> Result<ValidatedAccept, String> {
    if accept_bytes.len() > MAX_NEGOTIATION_PAYLOAD_BYTES {
        return Err("invalid_accept: accept payload exceeds limit".to_owned());
    }
    let wire: WireStreamAcceptPayload =
        decode_frame(accept_bytes).map_err(|e| format!("invalid_accept: decode failed: {e}"))?;
    wire.accept
        .validate()
        .map_err(|e| format!("invalid_accept: {e}"))?;
    if !wire.accept.accepted {
        return Err(format!(
            "peer rejected USP stream: {:?}",
            wire.accept.reject_reason
        ));
    }
    if wire.accept.selected_transport == TransportMode::RawUdp && sender_udp_port == 0 {
        return Err("invalid_accept: RawUdp accept must carry non-zero sender UDP port".to_owned());
    }
    if wire.accept.session_id != pending.creds.session_id {
        return Err("invalid_accept: session_id mismatch".to_owned());
    }
    if wire.accept.stream_id != pending.creds.stream_id {
        return Err("invalid_accept: stream_id mismatch".to_owned());
    }
    if wire.accept.selected_cipher != pending.creds.cipher_suite {
        return Err(format!(
            "invalid_accept: selected_cipher {:?} does not match offered {:?}",
            wire.accept.selected_cipher, pending.creds.cipher_suite
        ));
    }
    let width = u32::from(wire.accept.negotiated_width);
    let height = u32::from(wire.accept.negotiated_height);
    if !(MIN_STREAM_DIM..=MAX_STREAM_WIDTH).contains(&width)
        || !(MIN_STREAM_DIM..=MAX_STREAM_HEIGHT).contains(&height)
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
    {
        return Err(format!(
            "invalid_accept: negotiated dimensions {width}x{height} out of bounds (must be even within {MIN_STREAM_DIM}..={MAX_STREAM_WIDTH} x {MIN_STREAM_DIM}..={MAX_STREAM_HEIGHT})"
        ));
    }
    let fps = u32::from(wire.accept.negotiated_fps).clamp(1, 240);
    let mode = wire.accept.selected_mode;
    let logical_width = wire.logical_width.max(1);
    let logical_height = wire.logical_height.max(1);
    Ok(ValidatedAccept {
        wire,
        width,
        height,
        fps,
        mode,
        logical_width,
        logical_height,
    })
}

fn select_accepted_rx_transport(
    pending: &mut PendingViewerStream,
    selected_transport: TransportMode,
    sender_udp_port: u16,
) -> Result<Arc<dyn MediaDatagramTransport>, String> {
    match selected_transport {
        TransportMode::RawUdp => {
            let udp = pending.udp.take().ok_or_else(|| {
                "invalid_accept: peer selected RawUdp without a bound viewer UDP socket".to_owned()
            })?;
            if let Some(unused_quic) = pending.quic_fallback.take() {
                shutdown_transport_in_background(unused_quic);
            }
            if let Some(unused_backup) = pending.quic_backup.take() {
                shutdown_transport_in_background(unused_backup);
            }
            udp.set_peer_addr(SocketAddr::new(pending.remote_ip, sender_udp_port));
            Ok(udp as Arc<dyn MediaDatagramTransport>)
        }
        TransportMode::QuicDatagramFallback => {
            if let Some(unused_udp) = pending.udp.take() {
                shutdown_udp_in_background(unused_udp);
            }
            if let Some(unused_backup) = pending.quic_backup.take() {
                shutdown_transport_in_background(unused_backup);
            }
            pending.quic_fallback.take().ok_or_else(|| {
                "quic_fallback_unavailable: peer selected QuicDatagramFallback but no QUIC datagram transport is attached to this session"
                    .to_owned()
            })
        }
    }
}

fn build_remote_usp_receiver(
    validated: &ValidatedAccept,
    stream_id: u8,
    rx_transport: Arc<dyn MediaDatagramTransport>,
    video_decoder: Option<Box<dyn unbezel_stream_hw::HardwareVideoDecoder>>,
) -> Result<UspReceiver, String> {
    let mut rx_cfg = ReceiverConfig::new(
        validated.width,
        validated.height,
        validated.fps,
        validated.mode,
    );
    rx_cfg.vsync_pll =
        VsyncPllConfig::for_refresh_hz(f64::from(unbezel_stream_hw::local_display_refresh_hz()));
    rx_cfg.stream_id = stream_id;
    rx_cfg.poll_mode = PollMode::Blocking {
        poll_timeout: Duration::from_millis(2),
    };
    rx_cfg.pool_capacity = PRODUCTION_UDP_POOL_CAPACITY;
    rx_cfg.reassembler_slots = PRODUCTION_REASSEMBLER_SLOTS;
    if rx_transport.kind() != TransportKind::RawUdp {
        configure_wan_relay_receiver(&mut rx_cfg);
    }
    UspReceiver::with_transport(rx_cfg, rx_transport, video_decoder)
        .map_err(|e| format!("failed to create USP receiver: {e}"))
}
