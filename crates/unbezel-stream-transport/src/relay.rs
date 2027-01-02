//! Zero-trust end-to-end encrypted UDP Relay (`UBRL`) for cross-WAN Unbezel Stream Protocol
//! (`USP`) fallback when symmetric NAT prevents direct P2P UDP hole-punching.
//!
//! Security & architecture:
//! - 100% safe Rust (`#![forbid(unsafe_code)]`).
//! - Relay nodes NEVER possess session encryption keys (`MediaCipher` keys stay strictly on the
//!   two mTLS-authenticated endpoints). The relay sees only a 128-bit unlinkable HKDF routing tag
//!   (`derive_relay_session_id`) and opaque AEAD ciphertext (`[16B USP hdr | ciphertext | 16B tag]`).
//! - [`RelayMediaTransport`] implements [`MediaDatagramTransport`], so `UspSender` / `UspReceiver`
//!   (hybrid lossless tiles, video slices, Cauchy RS FEC, LTR, 16B cursor, 5ms audio) run over
//!   WAN Relay with zero upper-layer protocol changes.

use std::{
    collections::HashMap,
    fmt,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ring::hkdf;

use crate::{
    crypto::{
        MediaCipher, SessionRole, USP_AEAD_TAG_LEN, USP_CRYPTO_OVERHEAD, USP_HEADER_LEN,
        USP_VERSION,
    },
    error::TransportError,
    fallback::{MediaDatagramTransport, TransportKind},
    mtu::SAFE_MIN_MTU,
    pool::{PacketBuf, PacketPool},
    recv_wait::recv_from,
    udp::{
        BoundedRing, NoopPacer, PacerHook, PriorityTxQueue, RX_BURST_MAX, ReceivedPacket,
        TelemetrySnapshot, TransportTelemetry, TxQueueWaitRing, bind_tuned_udp_socket,
        classify_usp_packet_priority, usp_packet_bypasses_pacer,
    },
};

/// Wire magic identifying Unbezel E2E-encrypted UDP relay frames (`UBRL`).
pub const RELAY_MAGIC: [u8; 4] = *b"UBRL";
/// Relay opcode: register / keepalive this endpoint's NAT mapping for `(session_id, role_slot)`.
pub const RELAY_OP_REGISTER: u8 = 1;
/// Relay opcode: registration acknowledged (`[22B header | 1B peer_online]`).
pub const RELAY_OP_REGISTER_ACK: u8 = 2;
/// Relay opcode: opaque E2E-encrypted USP datagram forwarded to the paired peer slot.
pub const RELAY_OP_DATA: u8 = 3;
/// Fixed wire header size for `UBRL` relay frames (`4B magic + 1B op + 1B role + 16B session_id`).
pub const RELAY_HEADER_LEN: usize = 22;

const RELAY_HKDF_INFO: &[u8] = b"unbezel-usp-v1-relay-id";
const RELAY_REGISTER_INTERVAL: Duration = Duration::from_millis(800);
const MAX_RELAY_PACKET_BYTES: usize = 2048;

/// Derives an unlinkable 128-bit relay routing session ID from the mTLS QUIC exporter secret.
///
/// The relay server uses this opaque ID solely to pair Initiator (`slot 0`) and Responder
/// (`slot 1`); it cannot derive AEAD encryption keys from this identifier.
pub fn derive_relay_session_id(exporter_secret: &[u8; 32], session_id: &[u8]) -> [u8; 16] {
    struct IdLen;
    impl hkdf::KeyType for IdLen {
        fn len(&self) -> usize {
            16
        }
    }

    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, session_id);
    let prk = salt.extract(exporter_secret);
    let info = [RELAY_HKDF_INFO];
    let mut out = [0u8; 16];
    if let Ok(okm) = prk.expand(&info, IdLen) {
        let _ = okm.fill(&mut out);
    }
    out
}

#[inline]
const fn role_to_slot(role: SessionRole) -> u8 {
    match role {
        SessionRole::Initiator => 0,
        SessionRole::Responder => 1,
    }
}

#[inline]
fn write_relay_header(dst: &mut [u8], op: u8, role_slot: u8, session_id: [u8; 16]) {
    dst[0..4].copy_from_slice(&RELAY_MAGIC);
    dst[4] = op;
    dst[5] = role_slot;
    dst[6..22].copy_from_slice(&session_id);
}

/// Configuration for a self-hosted or in-process [`UdpRelayServer`].
#[derive(Debug, Clone)]
pub struct RelayServerConfig {
    /// Local UDP address to bind (e.g. `0.0.0.0:44780`).
    pub bind_addr: SocketAddr,
    /// Maximum concurrent paired relay sessions (bounds memory usage under WAN traffic).
    pub max_sessions: usize,
    /// Idle expiry TTL after which an inactive relay session slot is reclaimed.
    pub session_ttl: Duration,
}

impl Default for RelayServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 44_780)),
            max_sessions: 4_096,
            session_ttl: Duration::from_secs(60),
        }
    }
}

/// Live operational telemetry for [`UdpRelayServer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RelayServerStats {
    pub packets_forwarded: u64,
    pub bytes_forwarded: u64,
    pub registrations: u64,
    pub packets_dropped_unpaired: u64,
    pub packets_rejected_malformed: u64,
    pub active_sessions: u64,
}

#[derive(Debug, Default)]
struct RelayServerCounters {
    packets_forwarded: AtomicU64,
    bytes_forwarded: AtomicU64,
    registrations: AtomicU64,
    packets_dropped_unpaired: AtomicU64,
    packets_rejected_malformed: AtomicU64,
    active_sessions: AtomicU64,
}

impl RelayServerCounters {
    fn snapshot(&self) -> RelayServerStats {
        RelayServerStats {
            packets_forwarded: self.packets_forwarded.load(Ordering::Acquire),
            bytes_forwarded: self.bytes_forwarded.load(Ordering::Acquire),
            registrations: self.registrations.load(Ordering::Acquire),
            packets_dropped_unpaired: self.packets_dropped_unpaired.load(Ordering::Acquire),
            packets_rejected_malformed: self.packets_rejected_malformed.load(Ordering::Acquire),
            active_sessions: self.active_sessions.load(Ordering::Acquire),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PeerSlot {
    addr: SocketAddr,
    last_seen: Instant,
}

/// Zero-trust UDP relay forwarder pairing two opaque E2E-encrypted USP endpoints per session ID.
pub struct UdpRelayServer {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    counters: Arc<RelayServerCounters>,
    thread: Option<thread::JoinHandle<()>>,
}

impl fmt::Debug for UdpRelayServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpRelayServer")
            .field("local_addr", &self.local_addr)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl UdpRelayServer {
    /// Binds and starts the stateless E2E-encrypted UDP relay server.
    pub fn bind(config: RelayServerConfig) -> Result<Self, TransportError> {
        let (socket, _, _) = bind_tuned_udp_socket(config.bind_addr)?;
        let local_addr = socket.local_addr()?;
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;

        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(RelayServerCounters::default());
        let stop_bg = Arc::clone(&stop);
        let counters_bg = Arc::clone(&counters);

        let thread = thread::Builder::new()
            .name("unbezel-relay".to_owned())
            .spawn(move || {
                run_relay_server_loop(&socket, &config, &stop_bg, &counters_bg);
            })?;

        Ok(Self {
            local_addr,
            stop,
            counters,
            thread: Some(thread),
        })
    }

    /// Bound local UDP socket address of the relay server.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Live relay server forwarding and session statistics.
    pub fn stats(&self) -> RelayServerStats {
        self.counters.snapshot()
    }

    /// Gracefully stops the relay server background thread.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for UdpRelayServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_relay_server_loop(
    socket: &UdpSocket,
    config: &RelayServerConfig,
    stop: &AtomicBool,
    counters: &RelayServerCounters,
) {
    let mut sessions: HashMap<[u8; 16], [Option<PeerSlot>; 2]> =
        HashMap::with_capacity(config.max_sessions.min(1024));
    let mut buf = vec![0u8; MAX_RELAY_PACKET_BYTES];
    let mut ack_buf = [0u8; RELAY_HEADER_LEN + 1];
    let mut last_gc = Instant::now();

    while !stop.load(Ordering::Acquire) {
        if last_gc.elapsed() >= Duration::from_secs(5) {
            let now = Instant::now();
            sessions.retain(|_, slots| {
                for slot in slots.iter_mut() {
                    if slot.is_some_and(|s| now.saturating_duration_since(s.last_seen) > config.session_ttl) {
                        *slot = None;
                    }
                }
                slots[0].is_some() || slots[1].is_some()
            });
            counters
                .active_sessions
                .store(sessions.len() as u64, Ordering::Relaxed);
            last_gc = now;
        }

        let (n, src) = match recv_from(socket, &mut buf) {
            Ok(pair) => pair,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        };

        if n < RELAY_HEADER_LEN || buf[0..4] != RELAY_MAGIC {
            counters
                .packets_rejected_malformed
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let op = buf[4];
        let role_slot = buf[5] as usize;
        if role_slot > 1 {
            counters
                .packets_rejected_malformed
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let mut session_id = [0u8; 16];
        session_id.copy_from_slice(&buf[6..22]);
        let now = Instant::now();

        if !sessions.contains_key(&session_id) && sessions.len() >= config.max_sessions {
            counters
                .packets_rejected_malformed
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let slots = sessions.entry(session_id).or_insert([None, None]);
        slots[role_slot] = Some(PeerSlot {
            addr: src,
            last_seen: now,
        });
        let peer_slot = slots[1 - role_slot];
        counters
            .active_sessions
            .store(sessions.len() as u64, Ordering::Relaxed);

        match op {
            RELAY_OP_REGISTER => {
                counters.registrations.fetch_add(1, Ordering::Release);
                write_relay_header(
                    &mut ack_buf[..RELAY_HEADER_LEN],
                    RELAY_OP_REGISTER_ACK,
                    role_slot as u8,
                    session_id,
                );
                ack_buf[RELAY_HEADER_LEN] = u8::from(peer_slot.is_some());
                let _ = socket.send_to(&ack_buf, src);
            }
            RELAY_OP_DATA => {
                let Some(peer) = peer_slot else {
                    counters
                        .packets_dropped_unpaired
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                counters.packets_forwarded.fetch_add(1, Ordering::Release);
                counters.bytes_forwarded.fetch_add(n as u64, Ordering::Release);
                if socket.send_to(&buf[..n], peer.addr).is_err() {
                    counters.packets_forwarded.fetch_sub(1, Ordering::Release);
                    counters.bytes_forwarded.fetch_sub(n as u64, Ordering::Release);
                }
            }
            _ => {
                counters
                    .packets_rejected_malformed
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Configuration for [`RelayMediaTransport`].
#[derive(Clone)]
pub struct RelayTransportConfig {
    /// Local UDP bind address (typically `0.0.0.0:0`).
    pub local_bind: SocketAddr,
    /// Public/LAN address of the [`UdpRelayServer`].
    pub relay_addr: SocketAddr,
    /// Unlinkable 128-bit relay routing tag from [`derive_relay_session_id`].
    pub relay_session_id: [u8; 16],
    /// Endpoint slot role (`Initiator` = 0, `Responder` = 1).
    pub role: SessionRole,
    /// Pre-allocated packet pool size.
    pub pool_capacity: usize,
    /// Outbound TX ring capacity.
    pub tx_queue_capacity: usize,
    /// Inbound RX ring capacity.
    pub rx_queue_capacity: usize,
    /// Optional transmit pacer smoothing bursts across high-RTT WAN relay links.
    pub pacer: Arc<dyn PacerHook>,
}

impl fmt::Debug for RelayTransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayTransportConfig")
            .field("local_bind", &self.local_bind)
            .field("relay_addr", &self.relay_addr)
            .field("role", &self.role)
            .field("pool_capacity", &self.pool_capacity)
            .field("tx_queue_capacity", &self.tx_queue_capacity)
            .field("rx_queue_capacity", &self.rx_queue_capacity)
            .finish_non_exhaustive()
    }
}

impl RelayTransportConfig {
    /// Creates a WAN-safe default configuration (`1200 B` MTU, zero IP fragmentation).
    pub fn new(relay_addr: SocketAddr, relay_session_id: [u8; 16], role: SessionRole) -> Self {
        Self {
            local_bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            relay_addr,
            relay_session_id,
            role,
            pool_capacity: 512,
            tx_queue_capacity: 256,
            rx_queue_capacity: 256,
            pacer: Arc::new(NoopPacer),
        }
    }

    /// Attaches a lock-free transmit pacer (e.g. [`crate::udp::MicrosecondPacer`]).
    #[must_use]
    pub fn with_pacer(mut self, pacer: Arc<dyn PacerHook>) -> Self {
        self.pacer = pacer;
        self
    }
}

/// End-to-end encrypted [`MediaDatagramTransport`] running over a zero-trust [`UdpRelayServer`].
///
/// Every USP datagram is AEAD-sealed with [`MediaCipher`] BEFORE the 22-byte `UBRL` routing
/// envelope is prepended and verified/opened immediately upon receipt.
pub struct RelayMediaTransport {
    relay_addr: SocketAddr,
    local_addr: SocketAddr,
    pool: PacketPool,
    tx_queue: Arc<PriorityTxQueue<PacketBuf>>,
    rx_queue: Arc<BoundedRing<ReceivedPacket>>,
    tx_wait_ring: Arc<TxQueueWaitRing>,
    telemetry: Arc<TransportTelemetry>,
    shutdown: Arc<AtomicBool>,
    tx_thread: std::sync::Mutex<Option<thread::JoinHandle<()>>>,
    rx_thread: std::sync::Mutex<Option<thread::JoinHandle<()>>>,
}

impl fmt::Debug for RelayMediaTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayMediaTransport")
            .field("local_addr", &self.local_addr)
            .field("relay_addr", &self.relay_addr)
            .field("active_mtu", &self.active_mtu())
            .finish_non_exhaustive()
    }
}

impl RelayMediaTransport {
    /// Connects to `config.relay_addr`, registers the session slot, and spawns dedicated
    /// E2E-encrypted TX/RX threads.
    pub fn connect(
        config: RelayTransportConfig,
        cipher: MediaCipher,
    ) -> Result<Self, TransportError> {
        let (socket, _, _) = bind_tuned_udp_socket(config.local_bind)?;
        let local_addr = socket.local_addr()?;
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_millis(25)))?;

        let tx_socket = socket.try_clone()?;
        let rx_socket = socket;

        let role_slot = role_to_slot(config.role);
        let mut reg_pkt = [0u8; RELAY_HEADER_LEN];
        write_relay_header(
            &mut reg_pkt,
            RELAY_OP_REGISTER,
            role_slot,
            config.relay_session_id,
        );
        // Send initial registration burst immediately so the relay pairs both slots with 0-RTT.
        let _ = tx_socket.send_to(&reg_pkt, config.relay_addr);
        let _ = tx_socket.send_to(&reg_pkt, config.relay_addr);

        let pool = PacketPool::new(config.pool_capacity.max(32), SAFE_MIN_MTU + 64);
        let tx_queue = Arc::new(PriorityTxQueue::<PacketBuf>::with_capacity_replay_guarded(
            config.tx_queue_capacity.max(16),
        ));
        let rx_queue = Arc::new(BoundedRing::<ReceivedPacket>::with_capacity(
            config.rx_queue_capacity.max(16),
        ));
        let tx_wait_ring = Arc::new(TxQueueWaitRing::new());
        let telemetry = Arc::new(TransportTelemetry::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (tx_cipher, rx_cipher) = cipher.split();

        let tx_thread = spawn_relay_tx_thread(
            tx_socket,
            Arc::clone(&tx_queue),
            Arc::clone(&tx_wait_ring),
            Arc::clone(&telemetry),
            Arc::clone(&shutdown),
            tx_cipher,
            config.relay_addr,
            config.relay_session_id,
            role_slot,
            config.pacer,
        )?;

        let rx_thread = spawn_relay_rx_thread(
            rx_socket,
            Arc::clone(&rx_queue),
            pool.clone(),
            Arc::clone(&telemetry),
            Arc::clone(&shutdown),
            rx_cipher,
            config.relay_addr,
            config.relay_session_id,
        )?;

        Ok(Self {
            relay_addr: config.relay_addr,
            local_addr,
            pool,
            tx_queue,
            rx_queue,
            tx_wait_ring,
            telemetry,
            shutdown,
            tx_thread: std::sync::Mutex::new(Some(tx_thread)),
            rx_thread: std::sync::Mutex::new(Some(rx_thread)),
        })
    }

    /// Local bound UDP address of this relay client.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Remote relay server address.
    pub const fn relay_addr(&self) -> SocketAddr {
        self.relay_addr
    }
}

#[allow(clippy::too_many_arguments)]
fn send_relay_packet_now(
    tx_socket: &UdpSocket,
    relay_addr: SocketAddr,
    role_slot: u8,
    session_id: [u8; 16],
    tx_cipher: &mut crate::crypto::MediaTxCipher,
    mut pkt: PacketBuf,
    wire: &mut [u8],
    tx_wait_ring: &TxQueueWaitRing,
    tel: &TransportTelemetry,
) {
    let plain_len = pkt.len();
    if plain_len < USP_HEADER_LEN || plain_len + USP_AEAD_TAG_LEN + RELAY_HEADER_LEN > wire.len() {
        tel.tx_errors.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let payload_len = plain_len - USP_HEADER_LEN;
    match tx_cipher.seal_in_place(pkt.as_full_mut(), payload_len) {
        Ok(sealed_len) => {
            tx_wait_ring.record_depart(&pkt.as_full_slice()[..sealed_len]);
            write_relay_header(
                &mut wire[..RELAY_HEADER_LEN],
                RELAY_OP_DATA,
                role_slot,
                session_id,
            );
            let total = RELAY_HEADER_LEN + sealed_len;
            wire[RELAY_HEADER_LEN..total].copy_from_slice(&pkt.as_full_slice()[..sealed_len]);
            match tx_socket.send_to(&wire[..total], relay_addr) {
                Ok(_) => {
                    tel.tx_packets.fetch_add(1, Ordering::Relaxed);
                    tel.tx_bytes.fetch_add(total as u64, Ordering::Relaxed);
                    tel.tx_plaintext_bytes
                        .fetch_add(payload_len as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    tel.tx_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Err(_) => {
            tel.tx_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_relay_tx_thread(
    tx_socket: UdpSocket,
    tx_q: Arc<PriorityTxQueue<PacketBuf>>,
    tx_wait_ring: Arc<TxQueueWaitRing>,
    tel: Arc<TransportTelemetry>,
    stop: Arc<AtomicBool>,
    mut tx_cipher: crate::crypto::MediaTxCipher,
    relay_addr: SocketAddr,
    session_id: [u8; 16],
    role_slot: u8,
    pacer: Arc<dyn PacerHook>,
) -> Result<thread::JoinHandle<()>, std::io::Error> {
    thread::Builder::new()
        .name("usp-relay-tx".to_owned())
        .spawn(move || {
            let mut wire = vec![0u8; MAX_RELAY_PACKET_BYTES];
            let mut last_reg = Instant::now();
            while !stop.load(Ordering::Acquire) {
                if last_reg.elapsed() >= RELAY_REGISTER_INTERVAL {
                    write_relay_header(
                        &mut wire[..RELAY_HEADER_LEN],
                        RELAY_OP_REGISTER,
                        role_slot,
                        session_id,
                    );
                    let _ = tx_socket.send_to(&wire[..RELAY_HEADER_LEN], relay_addr);
                    last_reg = Instant::now();
                }
                let Some(pkt) = tx_q.pop_timeout(Duration::from_millis(10)) else {
                    continue;
                };
                let plain_len = pkt.len();
                if plain_len < USP_HEADER_LEN
                    || plain_len + USP_AEAD_TAG_LEN + RELAY_HEADER_LEN > wire.len()
                {
                    tel.tx_errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let bypass_pacer = usp_packet_bypasses_pacer(pkt.as_slice());
                let projected_wire_len = plain_len + USP_AEAD_TAG_LEN + RELAY_HEADER_LEN;
                // Only preempt with later urgent packets when the popped packet is bulk traffic;
                // already-popped urgent packets must preserve strict FIFO order (e.g. multi-rect
                // ROI updates starting with `reset_regions`).
                if !bypass_pacer {
                    while let Some(urgent) = tx_q.try_pop_urgent_for_pkt(Some(pkt.as_slice())) {
                        send_relay_packet_now(
                            &tx_socket,
                            relay_addr,
                            role_slot,
                            session_id,
                            &mut tx_cipher,
                            urgent,
                            &mut wire,
                            &tx_wait_ring,
                            &tel,
                        );
                    }
                    let delay = pacer.pace_delay(projected_wire_len, Instant::now());
                    if !delay.is_zero() {
                        let deadline = Instant::now() + delay;
                        while let Some(urgent) = tx_q.wait_urgent_or_deadline_for_pkt(
                            deadline,
                            &stop,
                            Some(pkt.as_slice()),
                        ) {
                            send_relay_packet_now(
                                &tx_socket,
                                relay_addr,
                                role_slot,
                                session_id,
                                &mut tx_cipher,
                                urgent,
                                &mut wire,
                                &tx_wait_ring,
                                &tel,
                            );
                        }
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
                send_relay_packet_now(
                    &tx_socket,
                    relay_addr,
                    role_slot,
                    session_id,
                    &mut tx_cipher,
                    pkt,
                    &mut wire,
                    &tx_wait_ring,
                    &tel,
                );
            }
        })
}

#[allow(clippy::too_many_arguments)]
fn spawn_relay_rx_thread(
    rx_socket: UdpSocket,
    rx_q: Arc<BoundedRing<ReceivedPacket>>,
    pool_rx: PacketPool,
    tel: Arc<TransportTelemetry>,
    stop: Arc<AtomicBool>,
    mut rx_cipher: crate::crypto::MediaRxCipher,
    relay_addr: SocketAddr,
    session_id: [u8; 16],
) -> Result<thread::JoinHandle<()>, std::io::Error> {
    thread::Builder::new()
        .name("usp-relay-rx".to_owned())
        .spawn(move || {
            let mut raw = vec![0u8; MAX_RELAY_PACKET_BYTES];
            while !stop.load(Ordering::Acquire) {
                let (n, src) = match recv_from(&rx_socket, &mut raw) {
                    Ok(pair) => pair,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                };
                if src != relay_addr || n < RELAY_HEADER_LEN || raw[0..4] != RELAY_MAGIC {
                    continue;
                }
                if raw[4] != RELAY_OP_DATA || raw[6..22] != session_id {
                    continue;
                }
                let inner_len = n - RELAY_HEADER_LEN;
                if inner_len < USP_CRYPTO_OVERHEAD {
                    tel.rx_decrypt_failures.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let Some(mut pkt) = pool_rx.try_acquire() else {
                    tel.rx_queue_drops.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                if inner_len > pkt.capacity() {
                    tel.rx_decrypt_failures.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                pkt.as_full_mut()[..inner_len].copy_from_slice(&raw[RELAY_HEADER_LEN..n]);
                match rx_cipher.open_in_place(&mut pkt.as_full_mut()[..inner_len]) {
                    Ok(plain_payload_len) => {
                        pkt.set_len(USP_HEADER_LEN + plain_payload_len);
                        tel.rx_packets.fetch_add(1, Ordering::Relaxed);
                        tel.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                        tel.rx_plaintext_bytes
                            .fetch_add(plain_payload_len as u64, Ordering::Relaxed);
                        tel.rx_batches.fetch_add(1, Ordering::Relaxed);
                        tel.rx_max_batch_size.fetch_max(1, Ordering::Relaxed);
                        let received = ReceivedPacket {
                            buf: pkt,
                            from: relay_addr,
                            recv_at: Instant::now(),
                        };
                        if rx_q.try_push(received).is_err() {
                            tel.rx_queue_drops.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(crate::error::CryptoError::ReplayDetected { .. }) => {
                        tel.rx_replay_drops.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        tel.rx_decrypt_failures.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        })
}

impl MediaDatagramTransport for RelayMediaTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::EncryptedRelay
    }

    fn pool(&self) -> &PacketPool {
        &self.pool
    }

    fn max_datagram_payload(&self) -> usize {
        SAFE_MIN_MTU.saturating_sub(USP_CRYPTO_OVERHEAD + RELAY_HEADER_LEN)
    }

    fn active_mtu(&self) -> usize {
        SAFE_MIN_MTU.saturating_sub(RELAY_HEADER_LEN)
    }

    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if packet.len() < USP_HEADER_LEN || (packet.as_slice()[0] >> 4) != USP_VERSION {
            return Err(TransportError::InvalidConfig(
                "packet missing valid 16-byte USP v1 header".to_owned(),
            ));
        }
        let priority = classify_usp_packet_priority(packet.as_slice());
        self.tx_wait_ring.record_enqueue(packet.as_slice());
        if self.tx_queue.try_push(priority, packet).is_err() {
            self.telemetry
                .tx_queue_drops
                .fetch_add(1, Ordering::Relaxed);
            return Err(TransportError::QueueFull);
        }
        Ok(())
    }

    #[inline]
    fn tx_queue_len(&self) -> usize {
        self.tx_queue.len()
    }

    #[inline]
    fn tx_queue_capacity(&self) -> usize {
        self.tx_queue.capacity()
    }

    #[inline]
    fn tx_queue_wait_us(&self, packet_seq: u16) -> Option<u32> {
        self.tx_wait_ring.lookup_wait_us(packet_seq)
    }

    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(self.rx_queue.try_pop())
    }

    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(self.rx_queue.pop_timeout(timeout))
    }

    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(self.rx_queue.try_pop_batch(out, max.min(RX_BURST_MAX)))
    }

    fn telemetry(&self) -> TelemetrySnapshot {
        self.telemetry.snapshot()
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.tx_queue.close();
        self.rx_queue.close();
        if let Ok(mut g) = self.tx_thread.lock()
            && let Some(h) = g.take()
        {
            let _ = h.join();
        }
        if let Ok(mut g) = self.rx_thread.lock()
            && let Some(h) = g.take()
        {
            let _ = h.join();
        }
    }
}

impl Drop for RelayMediaTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{CipherSuite, WireHeader};

    #[test]
    fn e2e_encrypted_relay_forwards_opaque_ciphertext_and_rejects_tampering() {
        let mut server = UdpRelayServer::bind(RelayServerConfig {
            bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_sessions: 32,
            session_ttl: Duration::from_secs(30),
        })
        .unwrap();

        let exporter = [0x9Au8; 32];
        let session_label = b"usp-wan-relay-e2e-v1";
        let relay_id = derive_relay_session_id(&exporter, session_label);

        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_label,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let s_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_label,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        let mut c_cfg =
            RelayTransportConfig::new(server.local_addr(), relay_id, SessionRole::Initiator);
        c_cfg.local_bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let mut s_cfg =
            RelayTransportConfig::new(server.local_addr(), relay_id, SessionRole::Responder);
        s_cfg.local_bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));

        let client = RelayMediaTransport::connect(c_cfg, c_cipher).unwrap();
        let host = RelayMediaTransport::connect(s_cfg, s_cipher).unwrap();
        assert_eq!(client.kind(), TransportKind::EncryptedRelay);
        assert_eq!(host.kind(), TransportKind::EncryptedRelay);

        // Wait deterministically for both endpoints' initial 0-RTT registrations instead of
        // assuming a fixed sleep completes on loaded CI runners.
        let reg_deadline = Instant::now() + Duration::from_secs(2);
        while server.stats().registrations < 2 && Instant::now() < reg_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            server.stats().registrations >= 2,
            "both relay slots must register before sending media"
        );

        let secret_plaintext = b"TOP-SECRET-SCREEN-PIXEL-PAYLOAD-NEVER-VISIBLE-TO-RELAY";
        for seq in 1u16..=8 {
            let mut pkt = host.pool().try_acquire().unwrap();
            WireHeader {
                packet_type: 0,
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + secret_plaintext.len()]
                .copy_from_slice(secret_plaintext);
            pkt.set_len(USP_HEADER_LEN + secret_plaintext.len());
            host.send_packet(pkt).unwrap();

            let rx = client
                .recv_packet_timeout(Duration::from_secs(2))
                .unwrap()
                .expect("relayed encrypted packet must arrive");
            assert_eq!(rx.payload(), secret_plaintext);
            assert_eq!(rx.from, server.local_addr());
        }

        // Inject a tampered UBRL OP_DATA frame directly to client from a spoofed address —
        // must be dropped and never accepted.
        let rogue = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let mut forged = vec![0u8; RELAY_HEADER_LEN + USP_CRYPTO_OVERHEAD + 16];
        write_relay_header(&mut forged[..RELAY_HEADER_LEN], RELAY_OP_DATA, 1, relay_id);
        let _ = rogue.send_to(&forged, client.local_addr());
        thread::sleep(Duration::from_millis(20));
        assert!(client.try_recv_packet().unwrap().is_none());

        let stats = server.stats();
        assert!(stats.packets_forwarded >= 8);
        assert!(stats.registrations >= 2);
        assert_eq!(client.telemetry().rx_decrypt_failures, 0);

        client.shutdown();
        host.shutdown();
        server.shutdown();
    }

    #[test]
    fn relay_transport_invokes_pacer_hook_on_bulk_and_bypasses_urgent() {
        use std::sync::atomic::AtomicUsize;

        #[derive(Debug)]
        struct TimedPacer {
            calls: AtomicUsize,
            total_bytes: AtomicU64,
            per_packet_delay: Duration,
        }

        impl PacerHook for TimedPacer {
            fn pace_delay(&self, wire_bytes: usize, _now: Instant) -> Duration {
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.total_bytes
                    .fetch_add(wire_bytes as u64, Ordering::Relaxed);
                self.per_packet_delay
            }
        }

        let mut server = UdpRelayServer::bind(RelayServerConfig {
            bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            ..RelayServerConfig::default()
        })
        .unwrap();
        let exporter = [0x42u8; 32];
        let session_label = b"relay-pacer-unit-test";
        let relay_id = derive_relay_session_id(&exporter, session_label);
        let cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_label,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let pacer = Arc::new(TimedPacer {
            calls: AtomicUsize::new(0),
            total_bytes: AtomicU64::new(0),
            per_packet_delay: Duration::from_millis(6),
        });
        let mut cfg =
            RelayTransportConfig::new(server.local_addr(), relay_id, SessionRole::Initiator)
                .with_pacer(Arc::clone(&pacer) as Arc<dyn PacerHook>);
        cfg.local_bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));

        let tx = RelayMediaTransport::connect(cfg, cipher).unwrap();
        let start = Instant::now();
        for seq in 0u16..4 {
            let mut pkt = tx.pool().try_acquire().unwrap();
            WireHeader {
                packet_type: 0, // VideoSlice (bulk -> paced)
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 32].fill(0xAB);
            pkt.set_len(USP_HEADER_LEN + 32);
            tx.send_packet(pkt).unwrap();
        }
        // Urgent ControlSync packet (packet_type 6 -> must bypass pacer)
        let mut urgent = tx.pool().try_acquire().unwrap();
        WireHeader {
            packet_type: 6,
            packet_seq: 99,
            frame_id: 99,
            ..WireHeader::default()
        }
        .encode_into(urgent.as_full_mut())
        .unwrap();
        urgent.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 16].fill(0x11);
        urgent.set_len(USP_HEADER_LEN + 16);
        tx.send_packet(urgent).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while tx.telemetry().tx_packets < 5 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        let elapsed = start.elapsed();
        assert_eq!(tx.telemetry().tx_packets, 5);
        assert_eq!(pacer.calls.load(Ordering::Relaxed), 4);
        assert!(
            elapsed >= Duration::from_millis(18),
            "expected actual paced departure timing >= 18 ms for 4 bulk packets, got {elapsed:?}"
        );
        assert!(
            pacer.total_bytes.load(Ordering::Relaxed)
                >= 4 * (RELAY_HEADER_LEN + USP_HEADER_LEN + USP_AEAD_TAG_LEN + 32) as u64
        );
        tx.shutdown();
        server.shutdown();
    }

    #[test]
    fn relay_transport_preserves_urgent_fifo_order() {
        let mut server = UdpRelayServer::bind(RelayServerConfig {
            bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            ..RelayServerConfig::default()
        })
        .unwrap();
        let exporter = [0x99u8; 32];
        let session_label = b"relay-urgent-fifo-test";
        let relay_id = derive_relay_session_id(&exporter, session_label);
        let init_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_label,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let resp_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_label,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        let mut tx_cfg =
            RelayTransportConfig::new(server.local_addr(), relay_id, SessionRole::Initiator);
        tx_cfg.local_bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let mut rx_cfg =
            RelayTransportConfig::new(server.local_addr(), relay_id, SessionRole::Responder);
        rx_cfg.local_bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));

        let tx = RelayMediaTransport::connect(tx_cfg, init_cipher).unwrap();
        let rx = RelayMediaTransport::connect(rx_cfg, resp_cipher).unwrap();

        // Wait briefly for relay registration of both peers.
        thread::sleep(Duration::from_millis(25));

        // Enqueue 6 consecutive urgent ControlSync packets back-to-back.
        for seq in 0u16..6 {
            let mut pkt = tx.pool().try_acquire().unwrap();
            WireHeader {
                packet_type: 6, // ControlSync -> urgent
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 8].fill(seq as u8);
            pkt.set_len(USP_HEADER_LEN + 8);
            tx.send_packet(pkt).unwrap();
        }

        let mut received_seqs = Vec::with_capacity(6);
        for _ in 0..6 {
            let pkt = rx
                .recv_packet_timeout(Duration::from_secs(2))
                .unwrap()
                .expect("urgent packet delivered");
            let hdr = WireHeader::decode(&pkt.buf.as_slice()[..USP_HEADER_LEN]).unwrap();
            received_seqs.push(hdr.packet_seq);
        }
        assert_eq!(
            received_seqs,
            vec![0, 1, 2, 3, 4, 5],
            "urgent relay packets must be transmitted strictly in FIFO order"
        );

        tx.shutdown();
        rx.shutdown();
        server.shutdown();
    }
}
