//! Unified USP media transport dialing (`MediaTransportDialer`) covering Raw UDP, zero-trust
//! `UBR3` / `UBRL` Encrypted Relay, and RFC 9221 `QuicDatagramFallback` over an existing mTLS
//! [`PeerSession`].
//!
//! Enforces `MediaInbox.tla` (`OnlyCurrent`, `Isolation`) and `QuicPacing.tla` /
//! `CongestionLoop.tla` (`LocalOnly`, bounded Quinn send-buffer backlog, microsecond pacing).

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Condvar,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::ControlMessage;
use unbezel_stream::{
    MediaDatagramTransport, PollMode, SenderConfig, SessionCredentials, StreamAccept, TransportMode,
};
use unbezel_stream_transport::{
    LAN_JUMBO_MTU_BYTES, MicrosecondPacer, MtuConfig, NoopPacer, PacerHook, QuicDatagramBackend,
    QuicDatagramConfig, QuicDatagramFallback, QuicPacedTxConfig, RelayMediaTransport,
    RelayTransportConfig, SAFE_ETHERNET_MTU, SessionRole, TransportError, TransportKind,
    Ubr3MediaTransport, Ubr3TransportConfig, UdpMediaTransport, UdpTransportConfig,
    derive_relay_session_id,
};
use unbezel_transport::{PeerFingerprint, PeerSession, RelayControlEndpoint, RelayLease};

use super::types::{
    PEER_QUIC_MAX_BUFFERED_BYTES, PEER_QUIC_MEDIA_QUEUE_CAPACITY, PEER_QUIC_POOL_BUF_SIZE,
    PEER_QUIC_URGENT_HEADROOM_BYTES, PRODUCTION_LAN_PACER_BURST_US, PRODUCTION_UDP_POOL_CAPACITY,
    QUIC_FALLBACK_DEFAULT_MTU, USP_RELAY_QUIC_FALLBACK_PREFIX, UdpBindPolicy,
    WAN_RELAY_INITIAL_BITRATE_BPS, WAN_RELAY_PACER_BURST_US,
};

#[cfg(feature = "verify-stream")]
use std::sync::atomic::AtomicU64;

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
pub(super) struct PeerQuicInboxState {
    pub(super) queue: VecDeque<Bytes>,
    pub(super) epoch: u64,
    pub(super) active: bool,
    pub(super) closed_permanently: bool,
}

impl PeerQuicInboxState {
    fn pop(&mut self, epoch: u64) -> Result<Option<Bytes>, TransportError> {
        // Activation, ownership check and dequeue all use the same mutex (`MediaInbox.tla`).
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
    pub(super) state: Arc<OrderedMutex<PeerQuicInboxState>>,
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

    pub(super) fn activate(&self) -> u64 {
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

    pub(super) fn deactivate(&self, epoch: u64) {
        if let Ok(mut guard) = self.state.lock()
            && guard.epoch == epoch
        {
            guard.active = false;
            guard.queue.clear();
            drop(guard);
            self.not_empty.notify_all();
        }
    }

    pub(super) fn try_pop(&self, epoch: u64) -> Result<Option<Bytes>, TransportError> {
        let Ok(mut guard) = self.state.lock() else {
            return Err(TransportError::Closed);
        };
        guard.pop(epoch)
    }

    pub(super) fn pop_timeout(
        &self,
        epoch: u64,
        timeout: Duration,
    ) -> Result<Option<Bytes>, TransportError> {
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

pub(super) fn bind_addr_for_peer_ip(ip: IpAddr) -> SocketAddr {
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        IpAddr::V6(v6) if v6.is_loopback() => SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    }
}

pub(super) fn bind_usp_udp_transport(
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

pub(super) fn connect_usp_relay_transport(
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

pub(super) fn attach_ubr3_relay_transport(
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

pub(super) fn shutdown_udp_in_background(udp: Arc<UdpMediaTransport>) {
    let _ = std::thread::Builder::new()
        .name("unbezel-usp-udp-close".to_owned())
        .spawn(move || {
            udp.shutdown();
        });
}

pub(super) fn shutdown_transport_in_background(transport: Arc<dyn MediaDatagramTransport>) {
    let _ = std::thread::Builder::new()
        .name("unbezel-usp-transport-close".to_owned())
        .spawn(move || {
            transport.shutdown();
        });
}

pub(super) fn shutdown_optional_transports(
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

pub(super) struct ResolvedOfferTransport {
    pub(super) udp: Option<Arc<UdpMediaTransport>>,
    pub(super) quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    pub(super) viewer_udp_port: u16,
    pub(super) initial_mtu: usize,
    pub(super) fell_back_from_udp: bool,
}

pub(super) fn resolve_offer_transport<F>(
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

pub(super) struct ResolvedSenderTransport {
    pub(super) transport: Arc<dyn MediaDatagramTransport>,
    pub(super) pacer: Option<Arc<MicrosecondPacer>>,
    pub(super) sender_udp_port: u16,
    pub(super) selected_transport: TransportMode,
    pub(super) effective_mtu: usize,
}

pub(super) fn resolve_sender_transport<F>(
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

/// Output of viewer-side media transport dialing for an outbound 0-RTT `StreamOffer`.
pub(super) struct DialedViewerTransport {
    pub(super) resolved: ResolvedOfferTransport,
    pub(super) quic_fallback_only: bool,
}

/// Parameters for unified sender-side media transport dialing (shared by standard and external
/// encoded sender lifecycles).
pub(super) struct SenderDialParams<'a> {
    pub(super) session_id: u64,
    pub(super) viewer_ip: IpAddr,
    pub(super) viewer_udp_port: u16,
    pub(super) creds: &'a SessionCredentials,
    pub(super) accept: &'a StreamAccept,
    pub(super) sender_cfg: &'a mut SenderConfig,
    pub(super) bind_policy: UdpBindPolicy,
    pub(super) prebound_ubr3: Option<PreboundUbr3Relay>,
    pub(super) quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
    pub(super) offered_initial_kbps: u32,
    pub(super) allow_late_wan_relay_fallback: bool,
}

type PreparedSenderFallback = (
    Option<Arc<dyn MediaDatagramTransport>>,
    Option<Arc<MicrosecondPacer>>,
);

/// Unified media transport dialer encapsulating Raw UDP, `UBR3` / `UBRL` Encrypted Relay, and
/// `QuicDatagramFallback` setup across viewer and sender lifecycles.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MediaTransportDialer {
    wan_stun_server: Option<SocketAddr>,
    wan_relay_server: Option<SocketAddr>,
}

impl MediaTransportDialer {
    pub(crate) const fn new(
        wan_stun_server: Option<SocketAddr>,
        wan_relay_server: Option<SocketAddr>,
    ) -> Self {
        Self {
            wan_stun_server,
            wan_relay_server,
        }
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

    pub(crate) const fn wan_relay_server(&self) -> Option<SocketAddr> {
        self.wan_relay_server
    }

    /// Resolves effective `UdpBindPolicy` given recent UDP-unreachable history and available
    /// fallback transports.
    pub(super) fn effective_offer_policy(
        &self,
        requested: UdpBindPolicy,
        prefer_quic_fallback: bool,
        has_quic_fallback: bool,
    ) -> UdpBindPolicy {
        if requested == UdpBindPolicy::PreferRawUdp && prefer_quic_fallback {
            if has_quic_fallback {
                UdpBindPolicy::QuicFallbackOnly
            } else if self.wan_relay_server.is_some() {
                UdpBindPolicy::EncryptedRelayOnly
            } else {
                requested
            }
        } else {
            requested
        }
    }

    /// Dials the viewer-side 0-RTT transport(s) for an outbound `StreamOffer`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dial_viewer_offer(
        &self,
        policy: UdpBindPolicy,
        remote_ip: IpAddr,
        creds: &SessionCredentials,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        quic_fallback: &mut Option<Arc<dyn MediaDatagramTransport>>,
        quic_backup: &mut Option<Arc<dyn MediaDatagramTransport>>,
    ) -> Result<DialedViewerTransport, String> {
        let bind_addr = bind_addr_for_peer_ip(remote_ip);
        let mut quic_fallback_only = false;
        let fallback_for_offer = if let Some(prebound) = prebound_ubr3 {
            match attach_ubr3_relay_transport(prebound, creds, SessionRole::Responder, None) {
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
        } else if policy == UdpBindPolicy::EncryptedRelayOnly {
            let relay_addr = self.wan_relay_server.ok_or_else(|| {
                "wan_relay_unavailable: EncryptedRelayOnly requested without wan_relay_server"
                    .to_owned()
            })?;
            if let Some(unused_quic) = quic_fallback.take() {
                shutdown_transport_in_background(unused_quic);
            }
            Some(connect_usp_relay_transport(
                creds,
                SessionRole::Responder,
                relay_addr,
                None,
            )?)
        } else {
            let fb = quic_fallback.take();
            if policy == UdpBindPolicy::QuicFallbackOnly
                && fb
                    .as_ref()
                    .is_some_and(|t| t.kind() == TransportKind::QuicDatagram)
            {
                quic_fallback_only = true;
            }
            fb
        };

        let resolved = match resolve_offer_transport(
            policy,
            || {
                bind_usp_udp_transport(
                    creds,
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
                if policy == UdpBindPolicy::PreferRawUdp && self.wan_relay_server.is_some() =>
            {
                let relay_addr = self.wan_relay_server.expect("checked wan_relay_server");
                let relay =
                    connect_usp_relay_transport(creds, SessionRole::Responder, relay_addr, None)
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

        Ok(DialedViewerTransport {
            resolved,
            quic_fallback_only,
        })
    }

    /// Dials the sender-side transport + pacer for an incoming `StreamOffer`, handling prebound
    /// `UBR3` relay (with ordered QUIC fallback announcement if UBR3 attach fails), configured
    /// `UBRL` encrypted relay, Raw UDP with LAN microsecond pacing, and `QuicDatagramFallback`.
    pub(super) fn dial_sender_transport(
        &self,
        params: SenderDialParams<'_>,
        configure_wan_sender: impl FnOnce(&mut SenderConfig, u64, Option<u32>),
        send_control: &(dyn Fn(ControlMessage) -> Result<(), String> + Send + Sync),
    ) -> Result<ResolvedSenderTransport, String> {
        let SenderDialParams {
            session_id,
            viewer_ip,
            viewer_udp_port,
            creds,
            accept,
            sender_cfg,
            bind_policy,
            prebound_ubr3,
            quic_fallback,
            offered_initial_kbps,
            allow_late_wan_relay_fallback,
        } = params;

        let (effective_fallback, fallback_pacer) = self.prepare_sender_fallback(
            session_id,
            creds,
            accept,
            sender_cfg,
            bind_policy,
            prebound_ubr3,
            quic_fallback,
            send_control,
        )?;

        let bind_addr = bind_addr_for_peer_ip(viewer_ip);
        let viewer_udp_addr = SocketAddr::new(viewer_ip, viewer_udp_port);

        match resolve_sender_transport(
            accept,
            bind_policy,
            || bind_sender_udp_with_pacer(creds, sender_cfg, bind_addr, viewer_udp_addr),
            effective_fallback,
            fallback_pacer,
        ) {
            Ok(tx) => Ok(tx),
            Err(reason)
                if allow_late_wan_relay_fallback
                    && bind_policy == UdpBindPolicy::PreferRawUdp
                    && self.wan_relay_server.is_some() =>
            {
                configure_wan_sender(sender_cfg, 0, Some(offered_initial_kbps));
                let relay_pacer = Arc::new(MicrosecondPacer::new(
                    (sender_cfg.cc.initial_bitrate_bps * 125) / 100,
                    WAN_RELAY_PACER_BURST_US,
                ));
                let pacer_hook = Arc::clone(&relay_pacer) as Arc<dyn PacerHook>;
                let relay_addr = self.wan_relay_server.expect("checked wan_relay_server");
                let relay = connect_usp_relay_transport(
                    creds,
                    SessionRole::Initiator,
                    relay_addr,
                    Some(pacer_hook),
                )
                .map_err(|relay_err| format!("{reason}; {relay_err}"))?;
                let mtu = usize::from(accept.negotiated_mtu)
                    .min(relay.active_mtu())
                    .clamp(512, SAFE_ETHERNET_MTU);
                Ok(ResolvedSenderTransport {
                    transport: relay,
                    pacer: Some(relay_pacer),
                    sender_udp_port: 0,
                    selected_transport: TransportMode::QuicDatagramFallback,
                    effective_mtu: mtu,
                })
            }
            Err(reason) => Err(reason),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_sender_fallback(
        &self,
        session_id: u64,
        creds: &SessionCredentials,
        accept: &StreamAccept,
        sender_cfg: &SenderConfig,
        bind_policy: UdpBindPolicy,
        prebound_ubr3: Option<PreboundUbr3Relay>,
        quic_fallback: Option<Arc<dyn MediaDatagramTransport>>,
        send_control: &(dyn Fn(ControlMessage) -> Result<(), String> + Send + Sync),
    ) -> Result<PreparedSenderFallback, String> {
        let need_relay_now = bind_policy == UdpBindPolicy::EncryptedRelayOnly
            || (accept.selected_transport == TransportMode::QuicDatagramFallback
                && quic_fallback.is_none()
                && self.wan_relay_server.is_some());

        if let Some(prebound) = prebound_ubr3 {
            let ubr3_pacer = sender_cfg.enable_pacer.then(|| {
                let initial_pace = (sender_cfg.cc.initial_bitrate_bps * 125) / 100;
                Arc::new(MicrosecondPacer::new(
                    initial_pace,
                    WAN_RELAY_PACER_BURST_US,
                ))
            });
            let pacer_hook = ubr3_pacer
                .as_ref()
                .map(|p| Arc::clone(p) as Arc<dyn PacerHook>);
            if let Ok(ubr3) =
                attach_ubr3_relay_transport(prebound, creds, SessionRole::Initiator, pacer_hook)
            {
                if let Some(unused_quic) = quic_fallback {
                    shutdown_transport_in_background(unused_quic);
                }
                return Ok((Some(ubr3), ubr3_pacer));
            }
            if let Some(backup) = &quic_fallback
                && let Err(err) = announce_quic_fallback(session_id, send_control)
            {
                backup.shutdown();
                return Err(format!("quic_fallback_announcement_failed: {err}"));
            }
            let quic_pacer =
                sync_quic_pacer(quic_fallback.as_ref(), sender_cfg.cc.initial_bitrate_bps);
            return Ok((quic_fallback, quic_pacer));
        }

        if need_relay_now {
            if let Some(unused_quic) = quic_fallback {
                shutdown_transport_in_background(unused_quic);
            }
            let Some(relay_addr) = self.wan_relay_server else {
                return Err(
                    "wan_relay_unavailable: EncryptedRelayOnly requested without wan_relay_server"
                        .to_owned(),
                );
            };
            let relay_pacer = Arc::new(MicrosecondPacer::new(
                (sender_cfg.cc.initial_bitrate_bps * 125) / 100,
                WAN_RELAY_PACER_BURST_US,
            ));
            let pacer_hook = Arc::clone(&relay_pacer) as Arc<dyn PacerHook>;
            let relay = connect_usp_relay_transport(
                creds,
                SessionRole::Initiator,
                relay_addr,
                Some(pacer_hook),
            )?;
            return Ok((Some(relay), Some(relay_pacer)));
        }

        let quic_pacer = sync_quic_pacer(quic_fallback.as_ref(), sender_cfg.cc.initial_bitrate_bps);
        Ok((quic_fallback, quic_pacer))
    }
}

fn sync_quic_pacer(
    quic_fallback: Option<&Arc<dyn MediaDatagramTransport>>,
    initial_bitrate_bps: u64,
) -> Option<Arc<MicrosecondPacer>> {
    let quic_pacer = quic_fallback.and_then(|t| t.pacing_controller());
    if let Some(ref p) = quic_pacer {
        p.set_target_bps((initial_bitrate_bps * 125) / 100);
    }
    quic_pacer
}

fn bind_sender_udp_with_pacer(
    creds: &SessionCredentials,
    sender_cfg: &SenderConfig,
    bind_addr: SocketAddr,
    viewer_udp_addr: SocketAddr,
) -> Result<(Arc<UdpMediaTransport>, Option<Arc<MicrosecondPacer>>), String> {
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
}
