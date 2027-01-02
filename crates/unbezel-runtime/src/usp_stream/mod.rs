//! 0-RTT USP (`unbezel-stream`) live screen streaming orchestration for [`crate::DeskHubRuntime`].
//!
//! Modular architecture:
//! - [`types`]: Public request/frame/cursor/telemetry/mode types, wire payloads, and negotiation helpers.
//! - [`presentation`]: Session-scoped [`ViewerPresentationHandle`] / [`ViewerPresentationReader`]
//!   with backward-compatible global shims.
//! - [`session_machine`]: Pure, deterministic [`StreamSessionMachine`] enforcing TLA+ session,
//!   relay-offer, and permission-revocation invariants with zero threads/sockets/async I/O.
//! - [`transport_dialer`]: Unified [`MediaTransportDialer`] encapsulating Raw UDP, `UBR3`/`UBRL`
//!   Relay, and `QuicDatagramFallback` over mTLS [`PeerSession`](unbezel_transport::PeerSession).
//! - [`sender_pipeline`]: Modular capture, encode, coalescing, commit recovery, and diagnostics.
//! - [`receiver_pipeline`]: Modular decode, zero-copy GPU presentation, pooled RGBA scaling,
//!   audio/cursor routing, stall detection, and telemetry.
//! - [`manager`]: [`UspStreamManager`] wiring all components together under [`OrderedMutex`](unbezel_core::OrderedMutex).

mod manager;
mod presentation;
mod receiver_pipeline;
mod sender_pipeline;
mod session_machine;
mod transport_dialer;
mod types;
mod worker_stop;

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
#[cfg(test)]
mod tests;

pub use presentation::{
    UspViewerPresentation, ViewerPresentationHandle, ViewerPresentationReader,
    allocate_usp_viewer_presentation_owner, clear_usp_viewer_presentation_for_owner,
    clear_usp_viewer_presentation_for_session, resolve_viewer_scale_target,
    set_usp_prefer_gpu_surface, set_usp_viewer_presentation_for_owner,
    set_usp_viewer_presentation_for_session, set_usp_viewer_target_px, usp_viewer_presentation,
    usp_viewer_presentation_for_session, usp_viewer_target_px,
};
pub use receiver_pipeline::{
    RgbaScaleScratch, bgra_to_rgba_opaque_in_place, bgra_to_rgba_opaque_into,
    convert_bgra_to_rgba_opaque_arc, scale_rgba_opaque_into,
};
pub use types::{
    DEFAULT_USP_MAX_WIDTH, PHONE_DRAWER_DEFAULT_MAX_LONG_EDGE, StreamTelemetrySnapshot,
    USP_PREWARM_SKIPPED_DISPLAY_ASLEEP, UspCaptureMode, UspCursorShapeRgba, UspCursorUpdate,
    UspDecodedFrame, UspStreamMode, UspStreamRequest, derive_usp_exporter_secret,
    stream_mode_label, transport_mode_label,
};

pub(crate) use manager::UspStreamManager;
pub(crate) use session_machine::{RelayOffers, RelaySetup};
pub(crate) use transport_dialer::{
    PeerQuicMediaInbox, PreboundUbr3Relay, announce_quic_fallback, build_peer_quic_fallback,
    build_peer_quic_fallback_sender, prepare_ubr3_media_socket,
};
pub(crate) use types::{
    IncomingOfferParams, PreparedRemoteOffer, RemoteOfferParams, StartedLocalStream,
    USP_RELAY_QUIC_FALLBACK_PREFIX, UdpBindPolicy, WAN_RELAY_DEFAULT_MAX_WIDTH,
    offer_bytes_is_speculative_prewarm,
};

#[cfg(test)]
pub(crate) fn decode_wire_stream_offer_for_test(
    bytes: &[u8],
) -> (unbezel_stream::StreamOffer, bool) {
    let (payload, prewarm) = types::decode_wire_stream_offer(bytes).expect("decode wire offer");
    (payload.offer, prewarm)
}

#[cfg(test)]
pub(crate) fn encode_wire_stream_accept_for_test(
    accept: unbezel_stream::StreamAccept,
    logical_width: u32,
    logical_height: u32,
    hardware_accelerated: bool,
) -> Vec<u8> {
    unbezel_proto::encode_frame(&types::WireStreamAcceptPayload {
        accept,
        logical_width,
        logical_height,
        hardware_accelerated,
    })
    .expect("encode wire stream accept")
}

#[cfg(test)]
use {
    crate::{
        hub::HubNotification,
        telemetry::{UspDiagnosticsRegistry, UspStreamDiagnostics},
    },
    bytes::Bytes,
    presentation::{
        MAX_VIEWER_TARGET_DIM, MAX_VIEWER_TARGET_PIXELS, MIN_VIEWER_TARGET_DIM,
        get_or_create_session_presentation_slot, pack_viewer_presentation, pack_viewer_target_px,
        remove_usp_viewer_presentation_slot, resolve_receiver_presentation,
        unpack_viewer_presentation, unpack_viewer_target_px,
    },
    receiver_pipeline::{
        MAX_SCALE_WORKERS, PresentedPixels, ReceiverWorkerArgs, RgbaFramePool,
        configure_wan_relay_receiver, predict_receiver_decoder_key, read_surface_rgba_for_viewer,
        refresh_idle_presented_pixels, should_trigger_rx_frame_stall, spawn_receiver_worker,
    },
    sender_pipeline::{
        FirstFrameWakeRecovery, SenderLifecycleParams, SenderPipeline,
        apply_resolved_sender_transport_policy, configure_production_sender,
        configure_wan_relay_sender, merge_coalesced_frame, resolve_sender_rtt_p99_us,
        run_external_encoded_sender_loop, run_remote_sender_lifecycle, run_sender_loop,
        select_encoder_candidates,
    },
    std::{
        collections::VecDeque,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    },
    tokio::sync::{mpsc, oneshot},
    transport_dialer::resolve_offer_transport,
    types::{
        FinishFlagGuard, MAX_STREAM_WIDTH, PEER_QUIC_MAX_BUFFERED_BYTES,
        PEER_QUIC_MEDIA_QUEUE_CAPACITY, PEER_QUIC_URGENT_HEADROOM_BYTES,
        PRODUCTION_MAX_CONCURRENT_SETTLE_DIRTY_TILES, PRODUCTION_MAX_SETTLE_BYTES_PER_FRAME,
        PRODUCTION_MAX_SETTLE_TILES_PER_FRAME, PRODUCTION_SETTLE_DELAY_FRAMES,
        PRODUCTION_UDP_POOL_CAPACITY, PendingSenderResize, WAN_RELAY_INITIAL_BITRATE_BPS,
        WAN_RELAY_LOW_RTT_INITIAL_BITRATE_BPS, WAN_RELAY_MAX_BITRATE_BPS,
        WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME, WAN_RELAY_MAX_SETTLE_TILES_PER_FRAME,
        WAN_RELAY_MIN_BITRATE_BPS, WAN_RELAY_PACER_BURST_US, WAN_RELAY_REORDER_WINDOW,
        WireStreamAcceptPayload, WireStreamOfferPayload, WorkerCountGuard,
        compute_external_encoded_dimensions, compute_stream_dimensions, decode_wire_stream_offer,
        encode_wire_stream_offer, filter_supported_video_codecs, is_fatal_stream_error,
        local_usp_capabilities, negotiate_sender_stream_accept,
        recommended_lan_initial_bitrate_bps, resolve_display_selection, resolve_viewer_offer_mode,
    },
    unbezel_core::{LockRank, OrderedMutex},
    unbezel_platform::{
        EncodedVideoCodec, EncodedVideoStreamConfig, EncodedVideoStreamHandle, ScreenCapture,
    },
    unbezel_proto::{
        ControlMessage, DeviceId, DisplaySpec, MonitorRect, ScreenCaptureRequest, decode_frame,
        encode_frame,
    },
    unbezel_stream::{
        BitDepth, ChromaFormat, CodecMode, LinkProfile, MediaDatagramTransport, ReceivedFrame,
        ReceiverConfig, SenderConfig, SessionCredentials, StreamCapabilities, StreamError,
        StreamMode, TransportMode, UspReceiver, UspSender, VideoCodec, build_stream_offer,
        negotiate_stream_accept,
    },
    unbezel_stream_hw::{
        CapturedFrame, CpuFrameSurface, DecodeConfig, EncodeConfig, HwError, HwResult, PixelFormat,
        VideoCaptureSource, create_hardware_decoder, monotonic_now_us,
    },
    unbezel_stream_proto::StreamRejectReason,
    unbezel_stream_transport::{
        MicrosecondPacer, QuicDatagramBackend, QuicDatagramConfig, QuicDatagramFallback,
        QuicPacedTxConfig, TransportError, TransportKind,
    },
    unbezel_transport::PeerFingerprint,
    worker_stop::WorkerStop,
};
