use std::{
    collections::HashMap,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, MtuDiscoveryConfig, RecvStream, SendStream,
    ServerConfig, TransportConfig, VarInt,
    congestion::CubicConfig,
    crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig},
};
use rustls::{client::Resumption, pki_types::CertificateDer};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use unbezel_proto::{
    CapturedScreen, ControlMessage, DatagramFrame, DeviceInfo, PROTOCOL_VERSION, PayloadId,
    encode_frame,
};

use crate::{
    bulk::{
        IncomingBulkStream, ReceivedBulkPayload, SentBulkSummary, read_typed_bulk,
        write_clipboard_bulk, write_direct_file_bulk, write_screenshot_bulk, write_shelf_file_bulk,
    },
    error::TransportError,
    framing::{
        BulkStats, STREAM_TAG_CONTROL, decode_datagram_bytes, encode_datagram_bytes,
        read_bulk_stream, read_control_frame, write_bulk_stream, write_control_frame,
    },
    identity::{FingerprintVerifier, NodeIdentity, PeerFingerprint, TrustStore, ring_provider},
};

/// ALPN protocol identifier for primary interactive `unbezel` QUIC connections (Lane 1 + Lane 2).
pub const UNBEZEL_ALPN: &[u8] = b"unbezel/1";

/// ALPN protocol identifier for companion bulk `unbezel` QUIC connections (Lane 3).
pub const UNBEZEL_BULK_ALPN: &[u8] = b"unbezel-bulk/1";

/// Control stream tag sent by dual-connection peers: followed by 16-byte pairing token then `Hello`.
const STREAM_TAG_CONTROL_DUAL: u8 = 0x11;

/// Initial 17-byte uni-stream header on `unbezel-bulk/1` carrying `[0x10, token[0..16]]`.
const STREAM_TAG_BULK_BIND: u8 = 0x10;

/// LAN/loopback initial RTT estimate for fast QUIC handshake PTO and pacing warmup.
const LAN_INITIAL_RTT: Duration = Duration::from_millis(2);

/// Grace period to finish the companion bulk TLS handshake after the primary connection is ready.
const BULK_CONNECT_GRACE: Duration = Duration::from_millis(500);

/// Maximum time the server waits for a declared companion bulk connection to pair with primary.
const BULK_PAIR_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum time an incoming bulk connection has to send its 17-byte bind frame.
const BULK_BIND_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// TTL for orphaned unpaired entries in [`BulkPairingTable`].
const PAIRING_TTL: Duration = Duration::from_secs(10);

/// Hard cap on pending unpaired bulk connections to prevent unbounded memory growth.
const MAX_PENDING_PAIRINGS: usize = 64;

/// Bulk connection flow-control and congestion tuning constants.
const BULK_SEND_WINDOW_BYTES: u64 = 32 * 1024 * 1024;
const BULK_RECEIVE_WINDOW_BYTES: u32 = 32 * 1024 * 1024;
const BULK_STREAM_RECEIVE_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
const BULK_INITIAL_CWND_BYTES: u64 = 1024 * 1024;
const BULK_MAX_CONCURRENT_UNI_STREAMS: u32 = 64;
const BULK_MAX_UDP_PAYLOAD_BYTES: u16 = 8952;
const BULK_MTUD_UPPER_BOUND: u16 = 8952;
const BULK_MTUD_MIN_CHANGE: u16 = 512;

/// Preferred kernel UDP socket send/receive buffer sizes (fallback cascade if OS cap is lower).
const UDP_SOCKET_BUFFER_TARGETS: [usize; 5] = [
    7 * 1024 * 1024,
    6 * 1024 * 1024,
    4 * 1024 * 1024,
    2 * 1024 * 1024,
    1024 * 1024,
];

/// Interactive connection flow-control limits (lean, low-latency Lane 1 + Lane 2 only).
const INTERACTIVE_SEND_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
const INTERACTIVE_RECEIVE_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
const INTERACTIVE_STREAM_RECEIVE_WINDOW_BYTES: u32 = 2 * 1024 * 1024;

/// Priority boost applied to interactive bulk payloads (screenshots, clipboard fetches)
/// so they preempt large background file streams on the bulk connection.
const INTERACTIVE_BULK_PRIORITY_BOOST: i32 = 80;

/// TLS 1.3 client session resumption cache capacity.
const TLS_RESUMPTION_SESSIONS: usize = 32;

/// Transport tuning parameters implementing `unbezel`'s 3-lane isolation.
#[derive(Debug, Clone)]
pub struct QuicConfig {
    pub heartbeat_interval: Duration,
    pub idle_timeout: Duration,
    pub datagram_buffer_bytes: usize,
    pub control_stream_priority: i32,
    pub bulk_stream_priority: i32,
}

impl Default for QuicConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_millis(250),
            idle_timeout: Duration::from_millis(6_000),
            datagram_buffer_bytes: 64 * 1024,
            control_stream_priority: 100,
            bulk_stream_priority: -100,
        }
    }
}

type PairKey = (PeerFingerprint, [u8; 16]);
type ActiveErrSlot = Arc<StdMutex<Option<oneshot::Sender<TransportError>>>>;

#[derive(Debug)]
enum PairingSlot {
    Ready {
        conn: Connection,
        arrived_at: Instant,
    },
    Waiting {
        tx: oneshot::Sender<Connection>,
        registered_at: Instant,
    },
}

#[derive(Debug, Default)]
struct BulkPairingTable {
    slots: StdMutex<HashMap<PairKey, PairingSlot>>,
}

impl BulkPairingTable {
    fn prune_locked(map: &mut HashMap<PairKey, PairingSlot>, now: Instant) {
        map.retain(|_, slot| match slot {
            PairingSlot::Ready { conn, arrived_at } => {
                let keep = now.saturating_duration_since(*arrived_at) < PAIRING_TTL;
                if !keep {
                    conn.close(VarInt::from_u32(0), b"bulk pairing expired");
                }
                keep
            }
            PairingSlot::Waiting {
                tx, registered_at, ..
            } => !tx.is_closed() && now.saturating_duration_since(*registered_at) < PAIRING_TTL,
        });
    }

    fn insert_ready(&self, key: PairKey, conn: Connection) {
        let Ok(mut map) = self.slots.lock() else {
            conn.close(VarInt::from_u32(0), b"pairing lock poisoned");
            return;
        };
        let now = Instant::now();
        Self::prune_locked(&mut map, now);

        match map.remove(&key) {
            Some(PairingSlot::Waiting { tx, .. }) => {
                if let Err(unclaimed) = tx.send(conn) {
                    unclaimed.close(VarInt::from_u32(0), b"primary pairing cancelled");
                }
            }
            Some(PairingSlot::Ready { conn: old, .. }) => {
                old.close(VarInt::from_u32(0), b"duplicate bulk pairing token");
                map.insert(
                    key,
                    PairingSlot::Ready {
                        conn,
                        arrived_at: now,
                    },
                );
            }
            None => {
                if map.len() >= MAX_PENDING_PAIRINGS {
                    // Evict the oldest ready entry (if any) to enforce bounded memory.
                    if let Some(oldest_key) = map
                        .iter()
                        .filter_map(|(k, v)| match v {
                            PairingSlot::Ready { arrived_at, .. } => Some((*k, *arrived_at)),
                            PairingSlot::Waiting { .. } => None,
                        })
                        .min_by_key(|(_, ts)| *ts)
                        .map(|(k, _)| k)
                        && let Some(PairingSlot::Ready { conn: evicted, .. }) =
                            map.remove(&oldest_key)
                    {
                        evicted.close(VarInt::from_u32(0), b"bulk pairing table full");
                    }
                }
                map.insert(
                    key,
                    PairingSlot::Ready {
                        conn,
                        arrived_at: now,
                    },
                );
            }
        }
    }

    async fn take_or_wait(&self, key: PairKey, wait_limit: Duration) -> Option<Connection> {
        let rx = {
            let Ok(mut map) = self.slots.lock() else {
                return None;
            };
            let now = Instant::now();
            Self::prune_locked(&mut map, now);
            if let Some(PairingSlot::Ready { conn, .. }) = map.remove(&key) {
                return Some(conn);
            }
            let (tx, rx) = oneshot::channel();
            map.insert(
                key,
                PairingSlot::Waiting {
                    tx,
                    registered_at: now,
                },
            );
            rx
        };

        if let Ok(Ok(conn)) = timeout(wait_limit, rx).await {
            Some(conn)
        } else {
            if let Ok(mut map) = self.slots.lock()
                && matches!(map.get(&key), Some(PairingSlot::Waiting { .. }))
            {
                map.remove(&key);
            }
            None
        }
    }
}

struct ClearErrSlotOnDrop {
    slot: ActiveErrSlot,
}

impl Drop for ClearErrSlotOnDrop {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

#[derive(Debug)]
struct QuicNodeInner {
    endpoint: Endpoint,
    bulk_endpoint: Endpoint,
    local_device: DeviceInfo,
    identity: NodeIdentity,
    trust: TrustStore,
    config: QuicConfig,
    accepted_rx: Mutex<mpsc::UnboundedReceiver<PeerSession>>,
    active_err_tx: ActiveErrSlot,
    acceptor_task: JoinHandle<()>,
}

impl Drop for QuicNodeInner {
    fn drop(&mut self) {
        // Stop accepting new incoming connections when the last `QuicNode` handle is dropped,
        // without tearing down existing `PeerSession`s that may outlive the `QuicNode`.
        self.acceptor_task.abort();
    }
}

/// Bound QUIC node capable of both accepting and initiating dual-connection isolated peer sessions.
#[derive(Debug, Clone)]
pub struct QuicNode {
    inner: Arc<QuicNodeInner>,
}

impl QuicNode {
    pub fn bind(
        bind_addr: SocketAddr,
        local_device: DeviceInfo,
        identity: NodeIdentity,
        trust: TrustStore,
        config: QuicConfig,
    ) -> Result<Self, TransportError> {
        let server_cfg = build_server_config(&identity, trust.clone(), &config)?;
        let interactive_client_cfg =
            build_interactive_client_config(&identity, trust.clone(), &config)?;
        let bulk_client_cfg = build_bulk_client_config(&identity, trust.clone(), &config)?;

        let runtime = quinn::default_runtime().ok_or_else(|| {
            TransportError::Tls("no Tokio runtime available for QUIC endpoint".to_owned())
        })?;

        let mut endpoint_cfg = EndpointConfig::default();
        endpoint_cfg
            .max_udp_payload_size(BULK_MAX_UDP_PAYLOAD_BYTES)
            .map_err(|e| TransportError::Tls(format!("invalid max_udp_payload_size: {e}")))?;

        let primary_socket = bind_tuned_udp_socket(bind_addr)?;
        let mut endpoint = Endpoint::new(
            endpoint_cfg.clone(),
            Some(server_cfg),
            primary_socket,
            Arc::clone(&runtime),
        )?;
        endpoint.set_default_client_config(interactive_client_cfg);

        // Dedicated secondary OS UDP socket (ephemeral port on the same IP family) so outbound
        // bulk floods never share a kernel UDP queue or QUIC pacing state with interactive traffic.
        let bulk_bind_addr = SocketAddr::new(bind_addr.ip(), 0);
        let bulk_socket = bind_tuned_udp_socket(bulk_bind_addr)?;
        let mut bulk_endpoint =
            Endpoint::new(endpoint_cfg, None, bulk_socket, runtime)?;
        bulk_endpoint.set_default_client_config(bulk_client_cfg);

        let (sessions_tx, sessions_rx) = mpsc::unbounded_channel();
        let active_err_tx: ActiveErrSlot = Arc::new(StdMutex::new(None));
        let pairing = Arc::new(BulkPairingTable::default());

        let acceptor_task = tokio::spawn(run_acceptor(
            endpoint.clone(),
            local_device.clone(),
            trust.clone(),
            config.clone(),
            pairing,
            sessions_tx,
            Arc::clone(&active_err_tx),
        ));

        Ok(Self {
            inner: Arc::new(QuicNodeInner {
                endpoint,
                bulk_endpoint,
                local_device,
                identity,
                trust,
                config,
                accepted_rx: Mutex::new(sessions_rx),
                active_err_tx,
                acceptor_task,
            }),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.inner.endpoint.local_addr()?)
    }

    pub fn local_device(&self) -> &DeviceInfo {
        &self.inner.local_device
    }

    pub fn fingerprint(&self) -> PeerFingerprint {
        self.inner.identity.fingerprint()
    }

    /// Accepts the next incoming primary peer connection and completes the symmetric `Hello`
    /// handshake (transparently pairing any companion `unbezel-bulk/1` connection).
    pub async fn accept(&self) -> Result<Option<PeerSession>, TransportError> {
        let mut rx = self.inner.accepted_rx.lock().await;
        if let Ok(session) = rx.try_recv() {
            return Ok(Some(session));
        }

        let (err_tx, err_rx) = oneshot::channel();
        if let Ok(mut guard) = self.inner.active_err_tx.lock() {
            *guard = Some(err_tx);
        }
        let _clear = ClearErrSlotOnDrop {
            slot: Arc::clone(&self.inner.active_err_tx),
        };

        tokio::select! {
            biased;
            maybe_session = rx.recv() => Ok(maybe_session),
            Ok(err) = err_rx => Err(err),
        }
    }

    /// Initiates an outbound mutual-TLS QUIC session (opening both the interactive primary
    /// connection and the dedicated secondary-socket bulk connection concurrently) and completes
    /// the `Hello` handshake. Falls back seamlessly to primary-only for legacy peers.
    pub async fn connect(&self, addr: SocketAddr) -> Result<PeerSession, TransportError> {
        let server_name = "unbezel.local";
        let primary_connecting = self.inner.endpoint.connect(addr, server_name)?;
        let bulk_connecting = self.inner.bulk_endpoint.connect(addr, server_name).ok();

        let (connection, mut bulk_conn) = match bulk_connecting {
            Some(mut bulk_fut) => {
                let mut primary_fut = std::pin::pin!(primary_connecting);
                let mut bulk_result: Option<Result<Connection, quinn::ConnectionError>> = None;
                let primary_conn = loop {
                    tokio::select! {
                        res = &mut primary_fut => break res?,
                        res = &mut bulk_fut, if bulk_result.is_none() => {
                            bulk_result = Some(res);
                        }
                    }
                };
                let bulk = match bulk_result {
                    Some(Ok(c)) => Some(c),
                    Some(Err(_)) => None,
                    None => match timeout(BULK_CONNECT_GRACE, bulk_fut).await {
                        Ok(Ok(c)) => Some(c),
                        _ => None,
                    },
                };
                (primary_conn, bulk)
            }
            None => (primary_connecting.await?, None),
        };

        let remote_fp = extract_peer_fingerprint(&connection)?;
        if !self.inner.trust.verify_or_record(remote_fp) {
            connection.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
            if let Some(bc) = bulk_conn {
                bc.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
            }
            return Err(TransportError::Handshake(format!(
                "untrusted peer certificate fingerprint {remote_fp}"
            )));
        }

        // Ensure companion bulk connection authenticated the exact same peer certificate.
        if let Some(ref bc) = bulk_conn {
            let bulk_fp_matches = extract_peer_fingerprint(bc).is_ok_and(|fp| fp == remote_fp);
            if !bulk_fp_matches {
                bc.close(VarInt::from_u32(0), b"bulk fingerprint mismatch");
                bulk_conn = None;
            }
        }

        let (mut ctrl_tx, mut ctrl_rx) = connection.open_bi().await?;
        let _ = ctrl_tx.set_priority(self.inner.config.control_stream_priority);

        let hello = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device: self.inner.local_device.clone(),
        };

        // If the companion bulk connection succeeded, send the 17-byte pairing frame on it and
        // declare the matching token in the primary control stream header; on error, gracefully
        // fall back to legacy single-connection mode.
        let mut pair_token: Option<[u8; 16]> = None;
        if let Some(ref bc) = bulk_conn {
            let token = generate_pair_token()?;
            if send_bulk_bind_frame(bc, &token, self.inner.config.control_stream_priority)
                .await
                .is_ok()
            {
                pair_token = Some(token);
            } else {
                bc.close(VarInt::from_u32(0), b"bulk bind write failed");
                bulk_conn = None;
            }
        }

        if let Some(token) = pair_token {
            let mut prefix = [0u8; 17];
            prefix[0] = STREAM_TAG_CONTROL_DUAL;
            prefix[1..17].copy_from_slice(&token);
            write_prefixed_control_frame(&mut ctrl_tx, &prefix, &hello).await?;
        } else {
            write_prefixed_control_frame(&mut ctrl_tx, &[STREAM_TAG_CONTROL], &hello).await?;
        }

        let peer_hello = read_control_frame(&mut ctrl_rx)
            .await?
            .ok_or_else(|| TransportError::Handshake("server closed before Hello".to_owned()))?;
        let remote_device = validate_hello(peer_hello)?;

        Ok(PeerSession::new(
            connection,
            bulk_conn,
            remote_device,
            remote_fp,
            ctrl_tx,
            ctrl_rx,
            self.inner.config.clone(),
        ))
    }

    /// Closes both the primary and companion bulk endpoints and notifies all connected peers immediately.
    pub fn close(&self, reason: &str) {
        let bytes = reason.as_bytes();
        self.inner.endpoint.close(VarInt::from_u32(0), bytes);
        self.inner.bulk_endpoint.close(VarInt::from_u32(0), bytes);
    }

    /// Waits for all connections and both underlying UDP socket drivers to finish shutting down.
    pub async fn wait_idle(&self) {
        tokio::join!(
            self.inner.endpoint.wait_idle(),
            self.inner.bulk_endpoint.wait_idle(),
        );
    }
}

async fn run_acceptor(
    endpoint: Endpoint,
    local_device: DeviceInfo,
    trust: TrustStore,
    config: QuicConfig,
    pairing: Arc<BulkPairingTable>,
    sessions_tx: mpsc::UnboundedSender<PeerSession>,
    active_err_tx: ActiveErrSlot,
) {
    while let Some(incoming) = endpoint.accept().await {
        let local_device = local_device.clone();
        let trust = trust.clone();
        let config = config.clone();
        let pairing = Arc::clone(&pairing);
        let sessions_tx = sessions_tx.clone();
        let active_err_tx = Arc::clone(&active_err_tx);

        tokio::spawn(async move {
            let connection = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    notify_accept_error(&active_err_tx, TransportError::Connection(e));
                    return;
                }
            };

            if negotiated_alpn(&connection).as_deref() == Some(UNBEZEL_BULK_ALPN) {
                handle_incoming_bulk(connection, &trust, &pairing).await;
                return;
            }

            match handle_incoming_primary(connection, &local_device, &trust, &config, &pairing)
                .await
            {
                Ok(session) => {
                    let _ = sessions_tx.send(session);
                }
                Err(e) => {
                    notify_accept_error(&active_err_tx, e);
                }
            }
        });
    }
}

fn notify_accept_error(slot: &ActiveErrSlot, err: TransportError) {
    if let Ok(mut guard) = slot.lock()
        && let Some(tx) = guard.take()
    {
        let _ = tx.send(err);
    }
}

async fn handle_incoming_bulk(
    connection: Connection,
    trust: &TrustStore,
    pairing: &BulkPairingTable,
) {
    let Ok(remote_fp) = extract_peer_fingerprint(&connection) else {
        connection.close(VarInt::from_u32(0), b"missing peer cert");
        return;
    };
    if !trust.verify_or_record(remote_fp) {
        connection.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
        return;
    }

    let bind_result = timeout(BULK_BIND_READ_TIMEOUT, async {
        let mut rx = connection.accept_uni().await?;
        let mut frame = [0u8; 17];
        rx.read_exact(&mut frame).await?;
        if frame[0] != STREAM_TAG_BULK_BIND {
            return Err(TransportError::Handshake(format!(
                "expected bulk bind tag {STREAM_TAG_BULK_BIND:#x}, got {:#x}",
                frame[0]
            )));
        }
        let mut token = [0u8; 16];
        token.copy_from_slice(&frame[1..17]);
        Ok::<[u8; 16], TransportError>(token)
    })
    .await;

    match bind_result {
        Ok(Ok(token)) => pairing.insert_ready((remote_fp, token), connection),
        _ => connection.close(VarInt::from_u32(0), b"invalid bulk bind handshake"),
    }
}

async fn handle_incoming_primary(
    connection: Connection,
    local_device: &DeviceInfo,
    trust: &TrustStore,
    config: &QuicConfig,
    pairing: &BulkPairingTable,
) -> Result<PeerSession, TransportError> {
    let remote_fp = extract_peer_fingerprint(&connection)?;
    if !trust.verify_or_record(remote_fp) {
        connection.close(VarInt::from_u32(0), b"peer fingerprint not trusted");
        return Err(TransportError::Handshake(format!(
            "untrusted client certificate fingerprint {remote_fp}"
        )));
    }

    let (mut ctrl_tx, mut ctrl_rx) = connection.accept_bi().await?;
    let mut tag = [0u8; 1];
    ctrl_rx.read_exact(&mut tag).await?;

    let pair_token = match tag[0] {
        STREAM_TAG_CONTROL => None,
        STREAM_TAG_CONTROL_DUAL => {
            let mut token = [0u8; 16];
            ctrl_rx.read_exact(&mut token).await?;
            Some(token)
        }
        other => {
            return Err(TransportError::Handshake(format!(
                "expected control stream tag {STREAM_TAG_CONTROL:#x} or {STREAM_TAG_CONTROL_DUAL:#x}, got {other:#x}"
            )));
        }
    };
    let _ = ctrl_tx.set_priority(config.control_stream_priority);

    let peer_hello = read_control_frame(&mut ctrl_rx)
        .await?
        .ok_or_else(|| TransportError::Handshake("peer closed before Hello".to_owned()))?;
    let remote_device = validate_hello(peer_hello)?;

    // Wait for companion bulk pairing BEFORE replying `Hello`, so both ends have their bulk
    // connection ready immediately when `connect()` and `accept()` return.
    let bulk_conn = if let Some(token) = pair_token {
        pairing
            .take_or_wait((remote_fp, token), BULK_PAIR_TIMEOUT)
            .await
    } else {
        None
    };

    write_control_frame(
        &mut ctrl_tx,
        &ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device: local_device.clone(),
        },
    )
    .await?;

    Ok(PeerSession::new(
        connection,
        bulk_conn,
        remote_device,
        remote_fp,
        ctrl_tx,
        ctrl_rx,
        config.clone(),
    ))
}

async fn send_bulk_bind_frame(
    bulk_conn: &Connection,
    token: &[u8; 16],
    priority: i32,
) -> Result<(), TransportError> {
    let mut tx = bulk_conn.open_uni().await?;
    let _ = tx.set_priority(priority);
    let mut frame = [0u8; 17];
    frame[0] = STREAM_TAG_BULK_BIND;
    frame[1..17].copy_from_slice(token);
    tx.write_all(&frame).await?;
    tx.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;
    Ok(())
}

async fn write_prefixed_control_frame(
    send: &mut SendStream,
    prefix: &[u8],
    msg: &ControlMessage,
) -> Result<(), TransportError> {
    let payload = encode_frame(msg)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| TransportError::Handshake("control frame exceeds u32 length".to_owned()))?;
    let mut buf = Vec::with_capacity(prefix.len() + 4 + payload.len());
    buf.extend_from_slice(prefix);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&payload);
    send.write_all(&buf).await?;
    Ok(())
}

fn generate_pair_token() -> Result<[u8; 16], TransportError> {
    let mut token = [0u8; 16];
    ring_provider()
        .secure_random
        .fill(&mut token)
        .map_err(|_| TransportError::Tls("failed to generate random pairing token".to_owned()))?;
    Ok(token)
}

fn negotiated_alpn(conn: &Connection) -> Option<Vec<u8>> {
    let data = conn.handshake_data()?;
    let tls_data = data.downcast::<HandshakeData>().ok()?;
    tls_data.protocol
}

/// Active authenticated QUIC session with isolated Datagram, High-Priority Control, and Bulk lanes.
///
/// When connected to a dual-connection peer, Lane 3 bulk streams run on a dedicated companion QUIC
/// connection (`unbezel-bulk/1`) backed by a separate OS UDP socket so multi-megabyte transfers never
/// contend with interactive pointer datagrams or keystroke control frames.
#[derive(Debug, Clone)]
pub struct PeerSession {
    connection: Connection,
    bulk_connection: Option<Connection>,
    remote_device: DeviceInfo,
    remote_fingerprint: PeerFingerprint,
    control_tx: Arc<Mutex<SendStream>>,
    control_rx: Arc<Mutex<RecvStream>>,
    config: QuicConfig,
}

impl PeerSession {
    fn new(
        connection: Connection,
        bulk_connection: Option<Connection>,
        remote_device: DeviceInfo,
        remote_fingerprint: PeerFingerprint,
        control_tx: SendStream,
        control_rx: RecvStream,
        config: QuicConfig,
    ) -> Self {
        Self {
            connection,
            bulk_connection,
            remote_device,
            remote_fingerprint,
            control_tx: Arc::new(Mutex::new(control_tx)),
            control_rx: Arc::new(Mutex::new(control_rx)),
            config,
        }
    }

    pub fn remote_device(&self) -> &DeviceInfo {
        &self.remote_device
    }

    pub fn remote_fingerprint(&self) -> PeerFingerprint {
        self.remote_fingerprint
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    /// Returns `true` when Lane 3 bulk transfers are isolated on a dedicated companion QUIC connection.
    pub fn has_dedicated_bulk_connection(&self) -> bool {
        self.bulk_connection.is_some()
    }

    fn bulk_conn(&self) -> &Connection {
        self.bulk_connection.as_ref().unwrap_or(&self.connection)
    }

    fn interactive_bulk_priority(&self) -> i32 {
        self.config
            .bulk_stream_priority
            .saturating_add(INTERACTIVE_BULK_PRIORITY_BOOST)
    }

    async fn accept_uni_stream(&self) -> Result<RecvStream, TransportError> {
        if let Some(bulk_conn) = &self.bulk_connection {
            tokio::select! {
                res = bulk_conn.accept_uni() => Ok(res?),
                res = self.connection.accept_uni() => Ok(res?),
            }
        } else {
            Ok(self.connection.accept_uni().await?)
        }
    }

    /// Lane 1: Sends an unreliable, zero-HOL-blocking QUIC datagram on the interactive connection.
    pub fn send_datagram(&self, frame: &DatagramFrame) -> Result<(), TransportError> {
        let bytes = encode_datagram_bytes(frame)?;
        self.connection.send_datagram(bytes)?;
        Ok(())
    }

    /// Lane 1: Receives the next unreliable QUIC datagram from the interactive connection.
    pub async fn recv_datagram(&self) -> Result<DatagramFrame, TransportError> {
        let raw = self.connection.read_datagram().await?;
        decode_datagram_bytes(&raw)
    }

    /// Lane 2: Sends a high-priority reliable control message on the interactive connection.
    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), TransportError> {
        let mut guard = self.control_tx.lock().await;
        write_control_frame(&mut guard, msg).await
    }

    /// Lane 2: Receives the next high-priority reliable control message from the interactive connection.
    pub async fn recv_control(&self) -> Result<Option<ControlMessage>, TransportError> {
        let mut guard = self.control_rx.lock().await;
        read_control_frame(&mut guard).await
    }

    /// Lane 3: Opens a low-priority bulk unidirectional stream and transmits `total_bytes`.
    pub async fn send_bulk_stream(
        &self,
        payload_id: u64,
        total_bytes: u64,
        chunk_size: usize,
    ) -> Result<BulkStats, TransportError> {
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_bulk_stream(&mut send, payload_id, total_bytes, chunk_size).await
    }

    /// Lane 3: Accepts and drains the next incoming synthetic benchmark bulk stream.
    pub async fn accept_bulk_stream(&self) -> Result<BulkStats, TransportError> {
        let mut recv = self.accept_uni_stream().await?;
        read_bulk_stream(&mut recv).await
    }

    /// Lane 3 (M3): Streams on-demand clipboard bytes with higher interactive priority and BLAKE3 verification.
    pub async fn send_clipboard_bulk(
        &self,
        offer_id: PayloadId,
        mime_type: String,
        bytes: &[u8],
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.interactive_bulk_priority());
        write_clipboard_bulk(&mut send, offer_id, mime_type, bytes).await
    }

    /// Lane 3 (M3): Streams a local file from disk with pipelined BLAKE3 integrity verification.
    pub async fn send_shelf_file_bulk(
        &self,
        payload_id: PayloadId,
        relative_path: String,
        source_path: &Path,
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_shelf_file_bulk(&mut send, payload_id, relative_path, source_path).await
    }

    /// Lane 3 (Agent): Streams a captured screen image with higher interactive priority so it
    /// preempts concurrent background file streams.
    pub async fn send_screenshot_bulk(
        &self,
        capture: &CapturedScreen,
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.interactive_bulk_priority());
        write_screenshot_bulk(&mut send, capture).await
    }

    /// Lane 3 (P1): Streams a file for bidirectional authorized path push or pull with BLAKE3 verification.
    pub async fn send_direct_file_bulk(
        &self,
        request_id: u64,
        target_path: String,
        overwrite: bool,
        is_pull_reply: bool,
        source_path: &Path,
    ) -> Result<SentBulkSummary, TransportError> {
        let mut send = self.bulk_conn().open_uni().await?;
        let _ = send.set_priority(self.config.bulk_stream_priority);
        write_direct_file_bulk(
            &mut send,
            request_id,
            target_path,
            overwrite,
            is_pull_reply,
            source_path,
        )
        .await
    }

    /// Lane 3: Accepts the next incoming unidirectional bulk stream from either the companion bulk
    /// connection or the primary connection without reading its body, allowing callers to spawn
    /// concurrent per-stream receivers.
    pub async fn accept_bulk_stream_handle(&self) -> Result<IncomingBulkStream, TransportError> {
        let recv = self.accept_uni_stream().await?;
        Ok(IncomingBulkStream::new(recv))
    }

    /// Lane 3 (M3): Accepts the next incoming typed clipboard, screenshot, or file bulk stream.
    pub async fn accept_typed_bulk(
        &self,
        inbox_dir: &Path,
    ) -> Result<ReceivedBulkPayload, TransportError> {
        let mut recv = self.accept_uni_stream().await?;
        read_typed_bulk(&mut recv, inbox_dir).await
    }

    /// Closes both the primary interactive connection and any companion bulk connection.
    pub fn close(&self, reason: &str) {
        let bytes = reason.as_bytes();
        self.connection.close(VarInt::from_u32(0), bytes);
        if let Some(bulk) = &self.bulk_connection {
            bulk.close(VarInt::from_u32(0), bytes);
        }
    }

    /// Runs a standard M1 responder loop: echoes Datagram `Ping -> Pong`, answers
    /// `ControlMessage::Heartbeat -> HeartbeatAck`, and drains concurrent Bulk streams.
    pub fn spawn_responder(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let dgram_session = self.clone();
            let dgram_task = tokio::spawn(async move {
                while let Ok(frame) = dgram_session.recv_datagram().await {
                    if let DatagramFrame::Ping { seq, sent_at_us } = frame {
                        let _ = dgram_session
                            .send_datagram(&DatagramFrame::Pong { seq, sent_at_us });
                    }
                }
            });

            let bulk_session = self.clone();
            let bulk_task = tokio::spawn(async move {
                while bulk_session.accept_bulk_stream().await.is_ok() {}
            });

            let ctrl_session = self;
            while let Ok(Some(msg)) = ctrl_session.recv_control().await {
                if let ControlMessage::Heartbeat { sent_at_ms } = msg {
                    let _ = ctrl_session
                        .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                        .await;
                }
            }

            dgram_task.abort();
            bulk_task.abort();
        })
    }
}

fn validate_hello(msg: ControlMessage) -> Result<DeviceInfo, TransportError> {
    match msg {
        ControlMessage::Hello {
            protocol_version,
            device,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(TransportError::Handshake(format!(
                    "protocol version mismatch: local={PROTOCOL_VERSION}, remote={protocol_version}"
                )));
            }
            Ok(device)
        }
        other => Err(TransportError::Handshake(format!(
            "expected Hello as first control frame, got {other:?}"
        ))),
    }
}

fn extract_peer_fingerprint(conn: &Connection) -> Result<PeerFingerprint, TransportError> {
    let identity = conn.peer_identity().ok_or_else(|| {
        TransportError::Handshake("peer presented no TLS certificate identity".to_owned())
    })?;
    let certs = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| TransportError::Handshake("unexpected peer identity type".to_owned()))?;
    let leaf = certs
        .first()
        .ok_or_else(|| TransportError::Handshake("empty peer certificate chain".to_owned()))?;
    Ok(PeerFingerprint::from_cert_der(leaf.as_ref()))
}

fn build_interactive_transport_config(
    cfg: &QuicConfig,
) -> Result<Arc<TransportConfig>, TransportError> {
    let mut transport = TransportConfig::default();
    let idle = cfg
        .idle_timeout
        .try_into()
        .map_err(|e| TransportError::Tls(format!("invalid idle timeout: {e}")))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(cfg.heartbeat_interval));
    transport.initial_rtt(LAN_INITIAL_RTT);
    transport.send_fairness(false);
    transport.send_window(INTERACTIVE_SEND_WINDOW_BYTES);
    transport.receive_window(VarInt::from_u32(INTERACTIVE_RECEIVE_WINDOW_BYTES));
    transport.stream_receive_window(VarInt::from_u32(INTERACTIVE_STREAM_RECEIVE_WINDOW_BYTES));
    transport.datagram_receive_buffer_size(Some(cfg.datagram_buffer_bytes));
    transport.datagram_send_buffer_size(cfg.datagram_buffer_bytes);
    Ok(Arc::new(transport))
}

fn build_bulk_transport_config(
    cfg: &QuicConfig,
    allow_datagrams: bool,
) -> Result<Arc<TransportConfig>, TransportError> {
    let mut transport = TransportConfig::default();
    let idle = cfg
        .idle_timeout
        .try_into()
        .map_err(|e| TransportError::Tls(format!("invalid idle timeout: {e}")))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(cfg.heartbeat_interval));
    transport.initial_rtt(LAN_INITIAL_RTT);
    transport.send_fairness(false);
    transport.max_concurrent_uni_streams(VarInt::from_u32(BULK_MAX_CONCURRENT_UNI_STREAMS));
    transport.send_window(BULK_SEND_WINDOW_BYTES);
    transport.receive_window(VarInt::from_u32(BULK_RECEIVE_WINDOW_BYTES));
    transport.stream_receive_window(VarInt::from_u32(BULK_STREAM_RECEIVE_WINDOW_BYTES));

    let mut cubic = CubicConfig::default();
    cubic.initial_window(BULK_INITIAL_CWND_BYTES);
    transport.congestion_controller_factory(Arc::new(cubic));

    let mut mtud = MtuDiscoveryConfig::default();
    mtud.upper_bound(BULK_MTUD_UPPER_BOUND);
    mtud.minimum_change(BULK_MTUD_MIN_CHANGE);
    transport.mtu_discovery_config(Some(mtud));

    if allow_datagrams {
        transport.datagram_receive_buffer_size(Some(cfg.datagram_buffer_bytes));
        transport.datagram_send_buffer_size(cfg.datagram_buffer_bytes);
    } else {
        transport.datagram_receive_buffer_size(None);
    }

    Ok(Arc::new(transport))
}

fn build_server_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
) -> Result<ServerConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust));
    let mut tls = rustls::ServerConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![UNBEZEL_ALPN.to_vec(), UNBEZEL_BULK_ALPN.to_vec()];

    let quic_crypto = QuicServerConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic server tls error: {e}")))?;
    let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic_crypto));
    server_cfg.transport_config(build_bulk_transport_config(cfg, true)?);
    Ok(server_cfg)
}

fn build_interactive_client_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
) -> Result<ClientConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust));
    let mut tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![UNBEZEL_ALPN.to_vec()];
    tls.resumption = Resumption::in_memory_sessions(TLS_RESUMPTION_SESSIONS);

    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic client tls error: {e}")))?;
    let mut client_cfg = ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(build_interactive_transport_config(cfg)?);
    Ok(client_cfg)
}

fn build_bulk_client_config(
    identity: &NodeIdentity,
    trust: TrustStore,
    cfg: &QuicConfig,
) -> Result<ClientConfig, TransportError> {
    let verifier = Arc::new(FingerprintVerifier::new(trust));
    let mut tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain(), identity.private_key())
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    tls.alpn_protocols = vec![UNBEZEL_BULK_ALPN.to_vec()];
    tls.resumption = Resumption::in_memory_sessions(TLS_RESUMPTION_SESSIONS);

    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(format!("quic bulk client tls error: {e}")))?;
    let mut client_cfg = ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(build_bulk_transport_config(cfg, false)?);
    Ok(client_cfg)
}

fn bind_tuned_udp_socket(addr: SocketAddr) -> Result<std::net::UdpSocket, TransportError> {
    let socket = std::net::UdpSocket::bind(addr)?;
    if let Ok(state) = quinn::udp::UdpSocketState::new(quinn::udp::UdpSockRef::from(&socket)) {
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if state
                .set_recv_buffer_size(quinn::udp::UdpSockRef::from(&socket), target)
                .is_ok()
            {
                break;
            }
        }
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if state
                .set_send_buffer_size(quinn::udp::UdpSockRef::from(&socket), target)
                .is_ok()
            {
                break;
            }
        }
    }
    Ok(socket)
}
