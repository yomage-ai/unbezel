//! Authenticated `UBR3` UDP relay media transport for cross-WAN Unbezel Stream Protocol (`USP v1`)
//! streaming over production `unbezel-relay node` circuits.
//!
//! Security & performance properties:
//! - 100% safe Rust (`#![forbid(unsafe_code)]`).
//! - Wraps an already `UBRC` return-routability validated `std::net::UdpSocket` without changing
//!   its NAT-mapped local port.
//! - End-to-end USP `MediaCipher` AEAD encryption stays strictly between the two mTLS-authenticated
//!   endpoints; the relay only authenticates the outer `UBR3` direction envelope (`HMAC-SHA256-128`),
//!   strips it, and forwards the opaque inner USP ciphertext to the paired peer's bound address.
//! - Zero heap allocations on the steady-state TX/RX packet hot path (fixed stack wire buffers +
//!   pre-allocated `PacketPool` and bounded rings).
//! - Emits periodic authenticated `UBRC` `Keepalive` frames so NAT mappings stay warm during
//!   static desktop idle periods, and silently ignores inbound 60-byte `UBRC` control replies.

use std::{
    fmt,
    io::IoSliceMut,
    net::{SocketAddr, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use quinn::udp::{RecvMeta, UdpSockRef, UdpSocketState};
use unbezel_relay_proto::{
    CONTROL_PACKET, Circuit, ControlFrame, ControlOp, ControlPacket, MAX_PACKET, MTU as UBR3_MTU,
    OVERHEAD as UBR3_OVERHEAD, TAG as UBR3_TAG, Ticket,
};

use crate::{
    crypto::{
        MediaCipher, MediaRxCipher, MediaTxCipher, USP_AEAD_TAG_LEN, USP_CRYPTO_OVERHEAD,
        USP_HEADER_LEN, USP_VERSION,
    },
    error::TransportError,
    fallback::{MediaDatagramTransport, TransportKind},
    pool::{PacketBuf, PacketPool},
    recv_wait::{recv_from, wait_readable},
    udp::{
        BoundedRing, NoopPacer, PacerHook, PriorityTxQueue, RX_BURST_MAX, ReceivedPacket,
        TelemetrySnapshot, TransportTelemetry, TxQueueWaitRing, UDP_SOCKET_BUFFER_TARGETS,
        classify_usp_packet_priority, usp_packet_bypasses_pacer,
    },
};

/// Conservative inner USP MTU over `UBR3` (`1200 - 40 = 1160 B`), keeping outer UDP datagrams
/// `<= 1200 B` for fragmentation-free IPv4/IPv6/WAN traversal.
pub const UBR3_SAFE_INNER_MTU: usize = UBR3_MTU - UBR3_OVERHEAD;

/// Default periodic `UBRC` NAT keepalive interval during static/idle streaming.
pub const UBR3_DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Starting `UBRC` control sequence number for post-handshake keepalives.
///
/// Placed well above the `1..N` sequences used during initial `validate_relay_path` so the first
/// keepalive is guaranteed to advance the relay's 128-bit control anti-replay window.
const UBR3_KEEPALIVE_INITIAL_SEQ: u64 = 1_u64 << 32;

const TX_BATCH_MAX: usize = 64;
const TX_IDLE_WAIT: Duration = Duration::from_millis(10);
const SOCKET_READ_TIMEOUT: Duration = Duration::from_millis(25);
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_millis(50);
const RX_SCRATCH_BYTES: usize = MAX_PACKET + 256;
/// Maximum UDP GRO super-packet size on Linux/Android when `UdpSocketState::new` enables `UDP_GRO`.
const MAX_GRO_RX_BYTES: usize = 65_536;

/// Configuration for [`Ubr3MediaTransport`].
#[derive(Debug, Clone)]
pub struct Ubr3TransportConfig {
    /// Authenticated relay worker UDP address.
    pub relay_addr: SocketAddr,
    /// Circuit direction side (`0` or `1`) provisioned by the relay control plane.
    pub side: u8,
    /// Pre-allocated packet pool size.
    pub pool_capacity: usize,
    /// Outbound TX ring capacity.
    pub tx_queue_capacity: usize,
    /// Inbound RX ring capacity.
    pub rx_queue_capacity: usize,
    /// Periodic `UBRC` `Keepalive` interval (`Duration::ZERO` disables keepalives).
    pub keepalive_interval: Duration,
    /// Optional transmit pacer smoothing bursts across high-RTT WAN/proxy links.
    pub pacer: Arc<dyn PacerHook>,
}

impl Ubr3TransportConfig {
    /// Creates a WAN-safe default `UBR3` media configuration for `relay_addr` and `side`.
    pub fn new(relay_addr: SocketAddr, side: u8) -> Self {
        Self {
            relay_addr,
            side,
            pool_capacity: 4096,
            tx_queue_capacity: 2048,
            rx_queue_capacity: 2048,
            keepalive_interval: UBR3_DEFAULT_KEEPALIVE_INTERVAL,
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

/// Production [`MediaDatagramTransport`] encapsulating E2E-encrypted `USP v1` packets over an
/// authenticated `unbezel-relay node` (`UBR3`) UDP circuit.
pub struct Ubr3MediaTransport {
    relay_addr: SocketAddr,
    local_addr: SocketAddr,
    circuit: Circuit,
    side: u8,
    pool: PacketPool,
    tx_queue: Arc<PriorityTxQueue<PacketBuf>>,
    rx_queue: Arc<BoundedRing<ReceivedPacket>>,
    tx_wait_ring: Arc<TxQueueWaitRing>,
    telemetry: Arc<TransportTelemetry>,
    keepalives_sent: Arc<AtomicU64>,
    control_frames_ignored: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    tx_thread: Mutex<Option<JoinHandle<()>>>,
    rx_thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for Ubr3MediaTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ubr3MediaTransport")
            .field("local_addr", &self.local_addr)
            .field("relay_addr", &self.relay_addr)
            .field("circuit", &self.circuit)
            .field("side", &self.side)
            .field("active_mtu", &self.active_mtu())
            .finish_non_exhaustive()
    }
}

impl Ubr3MediaTransport {
    /// Wraps an already `UBRC`-validated `std::net::UdpSocket` with a `UBR3` direction `ticket`
    /// and USP `cipher`, tuning kernel socket buffers and spawning dedicated zero-allocation TX/RX
    /// threads.
    pub fn from_validated_socket(
        socket: UdpSocket,
        config: Ubr3TransportConfig,
        ticket: Ticket,
        cipher: MediaCipher,
    ) -> Result<Self, TransportError> {
        if config.side > 1 {
            return Err(TransportError::InvalidConfig(
                "UBR3 relay side must be 0 or 1".to_owned(),
            ));
        }
        let local_addr = socket.local_addr()?;
        let udp_state = tune_existing_udp_socket(&socket);
        // Reset non-blocking state explicitly: `validate_relay_path` clones the fd into Tokio and
        // `UdpSocketState::new` sets `O_NONBLOCK` on the shared open file description.
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(SOCKET_READ_TIMEOUT))?;
        let _ = socket.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT));

        let tx_socket = socket.try_clone()?;
        let rx_socket = socket;

        let circuit = ticket.circuit();
        let pool = PacketPool::new(config.pool_capacity.max(32), MAX_PACKET.max(1280));
        let tx_queue = Arc::new(PriorityTxQueue::<PacketBuf>::with_capacity_replay_guarded(
            config.tx_queue_capacity.max(16),
        ));
        let rx_queue = Arc::new(BoundedRing::<ReceivedPacket>::with_capacity(
            config.rx_queue_capacity.max(16),
        ));
        let tx_wait_ring = Arc::new(TxQueueWaitRing::new());
        let telemetry = Arc::new(TransportTelemetry::new());
        let keepalives_sent = Arc::new(AtomicU64::new(0));
        let control_frames_ignored = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (tx_cipher, rx_cipher) = cipher.split();

        let tx_thread = spawn_ubr3_tx_thread(TxThreadArgs {
            socket: tx_socket,
            tx_queue: Arc::clone(&tx_queue),
            tx_wait_ring: Arc::clone(&tx_wait_ring),
            telemetry: Arc::clone(&telemetry),
            keepalives_sent: Arc::clone(&keepalives_sent),
            shutdown: Arc::clone(&shutdown),
            tx_cipher,
            ticket,
            relay_addr: config.relay_addr,
            side: config.side,
            keepalive_interval: config.keepalive_interval,
            pacer: config.pacer,
        })?;

        let rx_thread = spawn_ubr3_rx_thread(RxThreadArgs {
            socket: rx_socket,
            udp_state,
            rx_queue: Arc::clone(&rx_queue),
            pool: pool.clone(),
            telemetry: Arc::clone(&telemetry),
            control_frames_ignored: Arc::clone(&control_frames_ignored),
            shutdown: Arc::clone(&shutdown),
            rx_cipher,
            relay_addr: config.relay_addr,
        })?;

        Ok(Self {
            relay_addr: config.relay_addr,
            local_addr,
            circuit,
            side: config.side,
            pool,
            tx_queue,
            rx_queue,
            tx_wait_ring,
            telemetry,
            keepalives_sent,
            control_frames_ignored,
            shutdown,
            tx_thread: Mutex::new(Some(tx_thread)),
            rx_thread: Mutex::new(Some(rx_thread)),
        })
    }

    /// Local bound UDP socket address retained from the `UBRC` path validation handshake.
    #[inline]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Authenticated relay worker UDP address.
    #[inline]
    pub const fn relay_addr(&self) -> SocketAddr {
        self.relay_addr
    }

    /// Provisioned relay circuit identifier and generation.
    #[inline]
    pub const fn circuit(&self) -> Circuit {
        self.circuit
    }

    /// Circuit direction side (`0` or `1`).
    #[inline]
    pub const fn side(&self) -> u8 {
        self.side
    }

    /// Total periodic `UBRC` `Keepalive` packets transmitted on this circuit.
    #[inline]
    pub fn keepalives_sent(&self) -> u64 {
        self.keepalives_sent.load(Ordering::Relaxed)
    }

    /// Total inbound 60-byte `UBRC` control frames silently filtered on RX.
    #[inline]
    pub fn control_frames_ignored(&self) -> u64 {
        self.control_frames_ignored.load(Ordering::Relaxed)
    }

    /// Returns the shared telemetry counter handle.
    #[inline]
    pub fn telemetry_handle(&self) -> &Arc<TransportTelemetry> {
        &self.telemetry
    }
}

fn tune_existing_udp_socket(socket: &UdpSocket) -> Option<UdpSocketState> {
    let state = UdpSocketState::new(UdpSockRef::from(socket)).ok()?;
    for target in UDP_SOCKET_BUFFER_TARGETS {
        if state
            .set_recv_buffer_size(UdpSockRef::from(socket), target)
            .is_ok()
        {
            break;
        }
    }
    for target in UDP_SOCKET_BUFFER_TARGETS {
        if state
            .set_send_buffer_size(UdpSockRef::from(socket), target)
            .is_ok()
        {
            break;
        }
    }
    Some(state)
}

struct TxThreadArgs {
    socket: UdpSocket,
    tx_queue: Arc<PriorityTxQueue<PacketBuf>>,
    tx_wait_ring: Arc<TxQueueWaitRing>,
    telemetry: Arc<TransportTelemetry>,
    keepalives_sent: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    tx_cipher: MediaTxCipher,
    ticket: Ticket,
    relay_addr: SocketAddr,
    side: u8,
    keepalive_interval: Duration,
    pacer: Arc<dyn PacerHook>,
}

fn send_keepalive(
    socket: &UdpSocket,
    relay_addr: SocketAddr,
    ticket: &Ticket,
    side: u8,
    ctrl_seq: &mut u64,
    ctrl_wire: &mut [u8; CONTROL_PACKET],
    keepalives_sent: &AtomicU64,
) {
    let seq = *ctrl_seq;
    *ctrl_seq = ctrl_seq.wrapping_add(1);
    let frame = ControlFrame {
        op: ControlOp::Keepalive,
        side,
        flags: 0,
        circuit: ticket.circuit(),
        seq,
        token: [0; UBR3_TAG],
    };
    if let Some(wire) = frame.encode(ticket, ctrl_wire)
        && socket.send_to(wire, relay_addr).is_ok()
    {
        keepalives_sent.fetch_add(1, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_lines)]
fn spawn_ubr3_tx_thread(args: TxThreadArgs) -> Result<JoinHandle<()>, std::io::Error> {
    // Pre-allocate before spawning so steady-state callers never race with thread-startup heap allocs.
    let mut batch: Vec<PacketBuf> = Vec::with_capacity(TX_BATCH_MAX);
    thread::Builder::new()
        .name("usp-ubr3-tx".to_owned())
        .spawn(move || {
            let TxThreadArgs {
                socket,
                tx_queue,
                tx_wait_ring,
                telemetry,
                keepalives_sent,
                shutdown,
                tx_cipher,
                ticket,
                relay_addr,
                side,
                keepalive_interval,
                pacer,
            } = args;

            let mut wire = [0u8; MAX_PACKET];
            let mut ctrl_wire = [0u8; CONTROL_PACKET];
            let mut data_seq: u64 = 1;
            let mut ctrl_seq: u64 = UBR3_KEEPALIVE_INITIAL_SEQ;
            let mut last_keepalive = Instant::now();

            while !shutdown.load(Ordering::Acquire) {
                let wait_timeout = if keepalive_interval.is_zero() {
                    TX_IDLE_WAIT
                } else {
                    let elapsed = last_keepalive.elapsed();
                    if elapsed >= keepalive_interval {
                        send_keepalive(
                            &socket,
                            relay_addr,
                            &ticket,
                            side,
                            &mut ctrl_seq,
                            &mut ctrl_wire,
                            &keepalives_sent,
                        );
                        last_keepalive = Instant::now();
                        TX_IDLE_WAIT.min(keepalive_interval)
                    } else {
                        TX_IDLE_WAIT.min(
                            keepalive_interval
                                .saturating_sub(elapsed)
                                .max(Duration::from_millis(1)),
                        )
                    }
                };

                batch.clear();
                // Pop the batch atomically under a single queue lock so every queued urgent
                // packet precedes any bulk packet in strict FIFO order and can never be overtaken
                // by a later urgent preemption while sitting behind a bulk packet in `batch`.
                let count = tx_queue.pop_batch_wait(&mut batch, TX_BATCH_MAX, 0, wait_timeout);
                if count == 0 {
                    continue;
                }

                for mut pkt in batch.drain(..) {
                    let plain_len = pkt.len();
                    if plain_len < USP_HEADER_LEN || plain_len + USP_AEAD_TAG_LEN > UBR3_MTU {
                        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let bypass_pacer = usp_packet_bypasses_pacer(pkt.as_slice());
                    // Only preempt bulk traffic if urgent packets arrived while draining and stay
                    // within the encrypted 64-packet ReplayWindow span; preserve strict FIFO
                    // ordering across consecutive urgent packets.
                    if !bypass_pacer {
                        while let Some(urgent) =
                            tx_queue.try_pop_urgent_for_pkt(Some(pkt.as_slice()))
                        {
                            send_ubr3_packet_now(
                                &socket,
                                relay_addr,
                                &ticket,
                                &tx_cipher,
                                urgent,
                                &mut data_seq,
                                &mut wire,
                                &tx_wait_ring,
                                &telemetry,
                            );
                        }
                    }

                    let payload_len = plain_len - USP_HEADER_LEN;
                    match tx_cipher.seal_in_place(pkt.as_full_mut(), payload_len) {
                        Ok(sealed_len) => {
                            let projected_wire_len = sealed_len + UBR3_OVERHEAD;
                            if !bypass_pacer {
                                let delay = pacer.pace_delay(projected_wire_len, Instant::now());
                                if !delay.is_zero() {
                                    let deadline = Instant::now() + delay;
                                    while let Some(urgent) = tx_queue
                                        .wait_urgent_or_deadline_for_pkt(
                                            deadline,
                                            &shutdown,
                                            Some(&pkt.as_full_slice()[..USP_HEADER_LEN]),
                                        )
                                    {
                                        send_ubr3_packet_now(
                                            &socket,
                                            relay_addr,
                                            &ticket,
                                            &tx_cipher,
                                            urgent,
                                            &mut data_seq,
                                            &mut wire,
                                            &tx_wait_ring,
                                            &telemetry,
                                        );
                                    }
                                    if shutdown.load(Ordering::Acquire) {
                                        break;
                                    }
                                }
                            }
                            let Some(next_seq) = data_seq.checked_add(1) else {
                                telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                                continue;
                            };
                            let Some(encoded) = ticket.encode_into(
                                data_seq,
                                &pkt.as_full_slice()[..sealed_len],
                                &mut wire,
                            ) else {
                                telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                                continue;
                            };
                            data_seq = next_seq;
                            tx_wait_ring.record_depart(&pkt.as_full_slice()[..sealed_len]);
                            match socket.send_to(encoded, relay_addr) {
                                Ok(_) => {
                                    telemetry.tx_packets.fetch_add(1, Ordering::Relaxed);
                                    telemetry
                                        .tx_bytes
                                        .fetch_add(encoded.len() as u64, Ordering::Relaxed);
                                    telemetry
                                        .tx_plaintext_bytes
                                        .fetch_add(payload_len as u64, Ordering::Relaxed);
                                }
                                Err(_) => {
                                    telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(_) => {
                            telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        })
}

#[allow(clippy::too_many_arguments)]
fn send_ubr3_packet_now(
    socket: &UdpSocket,
    relay_addr: SocketAddr,
    ticket: &Ticket,
    tx_cipher: &MediaTxCipher,
    mut pkt: PacketBuf,
    data_seq: &mut u64,
    wire: &mut [u8],
    tx_wait_ring: &TxQueueWaitRing,
    telemetry: &TransportTelemetry,
) {
    let plain_len = pkt.len();
    if plain_len < USP_HEADER_LEN || plain_len + USP_AEAD_TAG_LEN > UBR3_MTU {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let Some(next_seq) = data_seq.checked_add(1) else {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let payload_len = plain_len - USP_HEADER_LEN;
    let Ok(sealed_len) = tx_cipher.seal_in_place(pkt.as_full_mut(), payload_len) else {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let Some(encoded) = ticket.encode_into(*data_seq, &pkt.as_full_slice()[..sealed_len], wire)
    else {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return;
    };
    *data_seq = next_seq;
    tx_wait_ring.record_depart(&pkt.as_full_slice()[..sealed_len]);
    match socket.send_to(encoded, relay_addr) {
        Ok(_) => {
            telemetry.tx_packets.fetch_add(1, Ordering::Relaxed);
            telemetry
                .tx_bytes
                .fetch_add(encoded.len() as u64, Ordering::Relaxed);
            telemetry
                .tx_plaintext_bytes
                .fetch_add(payload_len as u64, Ordering::Relaxed);
        }
        Err(_) => {
            telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct RxThreadArgs {
    socket: UdpSocket,
    udp_state: Option<UdpSocketState>,
    rx_queue: Arc<BoundedRing<ReceivedPacket>>,
    pool: PacketPool,
    telemetry: Arc<TransportTelemetry>,
    control_frames_ignored: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    rx_cipher: MediaRxCipher,
    relay_addr: SocketAddr,
}

#[inline]
fn is_transient_rx_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
    )
}

#[allow(clippy::too_many_arguments)]
fn process_ubr3_rx_segments(
    buf: &[u8],
    stride: usize,
    src: SocketAddr,
    relay_addr: SocketAddr,
    rx_cipher: &mut MediaRxCipher,
    pool: &PacketPool,
    rx_queue: &BoundedRing<ReceivedPacket>,
    telemetry: &TransportTelemetry,
    control_frames_ignored: &AtomicU64,
) {
    if src != relay_addr || buf.is_empty() {
        return;
    }
    let step = if stride == 0 { buf.len() } else { stride };
    let mut offset = 0usize;
    let mut valid_in_wake = 0u64;

    while offset < buf.len() {
        let seg_end = (offset + step).min(buf.len());
        let datagram = &buf[offset..seg_end];
        offset = seg_end;

        // Silently drop 60-byte `UBRC` control frames (e.g. `BindAck` keepalive replies).
        if ControlPacket::is_control(datagram) {
            control_frames_ignored.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let n = datagram.len();
        if !(USP_CRYPTO_OVERHEAD..=UBR3_MTU).contains(&n) || (datagram[0] >> 4) != USP_VERSION {
            telemetry
                .rx_decrypt_failures
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let Some(mut pkt) = pool.try_acquire() else {
            telemetry.rx_queue_drops.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if n > pkt.capacity() {
            telemetry
                .rx_decrypt_failures
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        pkt.as_full_mut()[..n].copy_from_slice(datagram);
        match rx_cipher.open_in_place(&mut pkt.as_full_mut()[..n]) {
            Ok(plain_payload_len) => {
                pkt.set_len(USP_HEADER_LEN + plain_payload_len);
                telemetry.rx_packets.fetch_add(1, Ordering::Relaxed);
                telemetry.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                telemetry
                    .rx_plaintext_bytes
                    .fetch_add(plain_payload_len as u64, Ordering::Relaxed);
                valid_in_wake += 1;
                let received = ReceivedPacket {
                    buf: pkt,
                    from: relay_addr,
                    recv_at: Instant::now(),
                };
                if rx_queue.try_push(received).is_err() {
                    telemetry.rx_queue_drops.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(crate::error::CryptoError::ReplayDetected { .. }) => {
                telemetry.rx_replay_drops.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                telemetry
                    .rx_decrypt_failures
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    if valid_in_wake > 0 {
        telemetry.rx_batches.fetch_add(1, Ordering::Relaxed);
        telemetry
            .rx_max_batch_size
            .fetch_max(valid_in_wake, Ordering::Relaxed);
    }
}

fn spawn_ubr3_rx_thread(args: RxThreadArgs) -> Result<JoinHandle<()>, std::io::Error> {
    // `UdpSocketState::new` enables `UDP_GRO` on Linux/Android so a single wake can
    // deliver up to 64 coalesced datagrams (e.g. from `unbezel-relay`'s GSO forwarder).
    // Pre-allocate synchronously before spawning to keep steady-state RX zero-alloc.
    let rx_cap = if args
        .udp_state
        .as_ref()
        .is_some_and(|st| st.gro_segments() > 1)
    {
        MAX_GRO_RX_BYTES
    } else {
        RX_SCRATCH_BYTES
    };
    let mut raw = vec![0u8; rx_cap];
    thread::Builder::new()
        .name("usp-ubr3-rx".to_owned())
        .spawn(move || {
            let RxThreadArgs {
                socket,
                udp_state,
                rx_queue,
                pool,
                telemetry,
                control_frames_ignored,
                shutdown,
                mut rx_cipher,
                relay_addr,
            } = args;

            let mut metas = [RecvMeta::default(); 1];

            while !shutdown.load(Ordering::Acquire) {
                let (n, stride, src) = if let Some(ref state) = udp_state {
                    let mut io_slices = [IoSliceMut::new(&mut raw)];
                    let received = wait_readable(&socket).and_then(|()| {
                        state.recv(UdpSockRef::from(&socket), &mut io_slices, &mut metas)
                    });
                    match received {
                        Ok(0) => continue,
                        Ok(_) => {
                            let meta = metas[0];
                            let total = meta.len.min(raw.len());
                            (total, meta.stride, meta.addr)
                        }
                        Err(e) if is_transient_rx_error(&e) => continue,
                        Err(_) => break,
                    }
                } else {
                    match recv_from(&socket, &mut raw) {
                        Ok((n, src)) => (n, n, src),
                        Err(e) if is_transient_rx_error(&e) => continue,
                        Err(_) => break,
                    }
                };
                process_ubr3_rx_segments(
                    &raw[..n],
                    stride,
                    src,
                    relay_addr,
                    &mut rx_cipher,
                    &pool,
                    &rx_queue,
                    &telemetry,
                    &control_frames_ignored,
                );
            }
        })
}

impl MediaDatagramTransport for Ubr3MediaTransport {
    #[inline]
    fn kind(&self) -> TransportKind {
        TransportKind::EncryptedRelay
    }

    #[inline]
    fn pool(&self) -> &PacketPool {
        &self.pool
    }

    #[inline]
    fn max_datagram_payload(&self) -> usize {
        UBR3_SAFE_INNER_MTU.saturating_sub(USP_CRYPTO_OVERHEAD)
    }

    #[inline]
    fn active_mtu(&self) -> usize {
        UBR3_SAFE_INNER_MTU
    }

    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let plain_len = packet.len();
        if plain_len < USP_HEADER_LEN || (packet.as_slice()[0] >> 4) != USP_VERSION {
            return Err(TransportError::InvalidConfig(
                "packet missing valid 16-byte USP v1 header".to_owned(),
            ));
        }
        let sealed_len = plain_len + USP_AEAD_TAG_LEN;
        if sealed_len > UBR3_MTU {
            return Err(TransportError::PacketTooLarge {
                len: sealed_len,
                max: UBR3_MTU,
            });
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

    #[inline]
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(self.rx_queue.try_pop())
    }

    #[inline]
    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(self.rx_queue.pop_timeout(timeout))
    }

    #[inline]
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

    #[inline]
    fn telemetry(&self) -> TelemetrySnapshot {
        self.telemetry.snapshot()
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.tx_queue.close();
        self.rx_queue.close();
        if let Ok(mut guard) = self.tx_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
        if let Ok(mut guard) = self.rx_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for Ubr3MediaTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use unbezel_relay_proto::{CONTROL_FLAG_PEER_BOUND, Packet};

    use super::*;
    use crate::crypto::{CipherSuite, SessionRole, WireHeader};

    struct MockUbr3Relay {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        keepalives_received: Arc<AtomicU64>,
        forwarded_packets: Arc<AtomicU64>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockUbr3Relay {
        fn spawn(
            circuit: Circuit,
            secret_a: [u8; 32],
            addr_a: SocketAddr,
            secret_b: [u8; 32],
            addr_b: SocketAddr,
        ) -> Self {
            let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let addr = sock.local_addr().unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();

            let stop = Arc::new(AtomicBool::new(false));
            let keepalives_received = Arc::new(AtomicU64::new(0));
            let forwarded_packets = Arc::new(AtomicU64::new(0));
            let stop_bg = Arc::clone(&stop);
            let ka_bg = Arc::clone(&keepalives_received);
            let fwd_bg = Arc::clone(&forwarded_packets);

            let handle = thread::spawn(move || {
                let ticket_a = Ticket::new(circuit, &secret_a);
                let ticket_b = Ticket::new(circuit, &secret_b);
                let mut buf = [0u8; MAX_PACKET + 64];
                let mut reply_buf = [0u8; CONTROL_PACKET];
                while !stop_bg.load(Ordering::Acquire) {
                    let (n, src) = match sock.recv_from(&mut buf) {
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
                    let data = &buf[..n];
                    let (ticket, side, peer_addr) = if src == addr_a {
                        (&ticket_a, 0_u8, addr_b)
                    } else if src == addr_b {
                        (&ticket_b, 1_u8, addr_a)
                    } else {
                        continue;
                    };
                    if ControlPacket::is_control(data) {
                        if let Some(frame) =
                            ControlPacket::parse(data).and_then(|p| p.verify(ticket, side))
                            && frame.op == ControlOp::Keepalive
                        {
                            ka_bg.fetch_add(1, Ordering::Relaxed);
                            let ack = ControlFrame {
                                op: ControlOp::BindAck,
                                side,
                                flags: CONTROL_FLAG_PEER_BOUND,
                                circuit,
                                seq: frame.seq,
                                token: [0; UBR3_TAG],
                            };
                            if let Some(wire) = ack.encode(ticket, &mut reply_buf) {
                                let _ = sock.send_to(wire, src);
                            }
                        }
                        continue;
                    }
                    if let Some((_seq, inner)) = Packet::parse(data).and_then(|p| p.verify(ticket))
                    {
                        fwd_bg.fetch_add(1, Ordering::Release);
                        if sock.send_to(inner, peer_addr).is_err() {
                            fwd_bg.fetch_sub(1, Ordering::Release);
                        }
                    }
                }
            });

            Self {
                addr,
                stop,
                keepalives_received,
                forwarded_packets,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockUbr3Relay {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn make_usp_packet(pool: &PacketPool, seq: u16, payload: &[u8]) -> PacketBuf {
        let mut pkt = pool.try_acquire().expect("pool buffer");
        WireHeader {
            packet_type: 0,
            packet_seq: seq,
            frame_id: u32::from(seq),
            ..WireHeader::default()
        }
        .encode_into(pkt.as_full_mut())
        .unwrap();
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(payload);
        pkt.set_len(USP_HEADER_LEN + payload.len());
        pkt
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ubr3_roundtrip_keepalive_and_ubrc_filtering() {
        let circuit = Circuit {
            id: 0x1234_5678,
            generation: 3,
        };
        let secret_a = [0x11u8; 32];
        let secret_b = [0x22u8; 32];

        let sock_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sock_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // Simulate `validate_relay_path` leaving `O_NONBLOCK` set before handoff.
        sock_a.set_nonblocking(true).unwrap();
        sock_b.set_nonblocking(true).unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let relay = MockUbr3Relay::spawn(circuit, secret_a, addr_a, secret_b, addr_b);

        let exporter = [0xA5u8; 32];
        let sid = b"ubr3-media-unit-test";
        let sender_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let viewer_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        let mut cfg_a = Ubr3TransportConfig::new(relay.addr, 0);
        cfg_a.keepalive_interval = Duration::from_millis(35);
        let mut cfg_b = Ubr3TransportConfig::new(relay.addr, 1);
        cfg_b.keepalive_interval = Duration::from_millis(35);

        let sender = Ubr3MediaTransport::from_validated_socket(
            sock_a,
            cfg_a,
            Ticket::new(circuit, &secret_a),
            sender_cipher,
        )
        .unwrap();
        let viewer = Ubr3MediaTransport::from_validated_socket(
            sock_b,
            cfg_b,
            Ticket::new(circuit, &secret_b),
            viewer_cipher,
        )
        .unwrap();

        assert_eq!(sender.kind(), TransportKind::EncryptedRelay);
        assert_eq!(viewer.kind(), TransportKind::EncryptedRelay);
        assert_eq!(sender.active_mtu(), UBR3_SAFE_INNER_MTU);
        assert_eq!(
            sender.max_datagram_payload(),
            UBR3_SAFE_INNER_MTU - USP_CRYPTO_OVERHEAD
        );
        assert_eq!(sender.circuit(), circuit);
        assert_eq!(sender.side(), 0);
        assert_eq!(viewer.side(), 1);

        // Bidirectional encrypted USP packets roundtrip cleanly over authenticated UBR3 frames.
        let msg_s2v = b"ubr3-60fps-video-slice-payload";
        for seq in 1u16..=8 {
            sender
                .send_packet(make_usp_packet(sender.pool(), seq, msg_s2v))
                .unwrap();
            let got = viewer
                .recv_packet_timeout(Duration::from_secs(2))
                .unwrap()
                .expect("viewer must receive UBR3-relayed USP packet");
            assert_eq!(got.payload(), msg_s2v);
            assert_eq!(got.from, relay.addr);
        }

        let msg_v2s = b"ubr3-receiver-ack-feedback";
        viewer
            .send_packet(make_usp_packet(viewer.pool(), 1, msg_v2s))
            .unwrap();
        let got_ack = sender
            .recv_packet_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("sender must receive reverse UBR3 feedback");
        assert_eq!(got_ack.payload(), msg_v2s);

        // Wait long enough for periodic UBRC Keepalive -> BindAck roundtrips on both sides.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if sender.keepalives_sent() >= 1
                && viewer.keepalives_sent() >= 1
                && sender.control_frames_ignored() >= 1
                && viewer.control_frames_ignored() >= 1
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(sender.keepalives_sent() >= 1);
        assert!(viewer.keepalives_sent() >= 1);
        assert!(sender.control_frames_ignored() >= 1);
        assert!(viewer.control_frames_ignored() >= 1);
        assert!(relay.keepalives_received.load(Ordering::Acquire) >= 2);
        assert_eq!(relay.forwarded_packets.load(Ordering::Acquire), 9);

        // Spoofed packet from an unrelated source must be silently ignored.
        let rogue = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let _ = rogue.send_to(&[0x10; 64], viewer.local_addr());
        thread::sleep(Duration::from_millis(20));
        assert!(viewer.try_recv_packet().unwrap().is_none());
        assert_eq!(viewer.telemetry().rx_decrypt_failures, 0);
        assert_eq!(sender.telemetry().rx_decrypt_failures, 0);

        // Invalid side is rejected cleanly.
        let bad_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bad_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let err = Ubr3MediaTransport::from_validated_socket(
            bad_sock,
            Ubr3TransportConfig::new(relay.addr, 2),
            Ticket::new(circuit, &secret_a),
            bad_cipher,
        )
        .unwrap_err();
        assert!(matches!(err, TransportError::InvalidConfig(_)));

        sender.shutdown();
        viewer.shutdown();
    }

    #[test]
    fn ubr3_mtu_bounds_and_zero_realloc_batch_drain() {
        let circuit = Circuit {
            id: 99,
            generation: 1,
        };
        let secret_a = [0x33u8; 32];
        let secret_b = [0x44u8; 32];
        let sock_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sock_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay = MockUbr3Relay::spawn(
            circuit,
            secret_a,
            sock_a.local_addr().unwrap(),
            secret_b,
            sock_b.local_addr().unwrap(),
        );

        let exporter = [0x5Au8; 32];
        let sid = b"ubr3-mtu-batch-test";
        let sender = Ubr3MediaTransport::from_validated_socket(
            sock_a,
            Ubr3TransportConfig::new(relay.addr, 0),
            Ticket::new(circuit, &secret_a),
            MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Initiator,
                CipherSuite::ChaCha20Poly1305,
            )
            .unwrap(),
        )
        .unwrap();
        let viewer = Ubr3MediaTransport::from_validated_socket(
            sock_b,
            Ubr3TransportConfig::new(relay.addr, 1),
            Ticket::new(circuit, &secret_b),
            MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Responder,
                CipherSuite::ChaCha20Poly1305,
            )
            .unwrap(),
        )
        .unwrap();

        // Exact safe inner MTU payload succeeds.
        let safe_payload = vec![0x7Bu8; sender.max_datagram_payload()];
        sender
            .send_packet(make_usp_packet(sender.pool(), 1, &safe_payload))
            .unwrap();
        let got_safe = viewer
            .recv_packet_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("safe MTU packet arrives");
        assert_eq!(got_safe.payload(), safe_payload.as_slice());

        // Exact protocol ceiling (`UBR3_MTU - USP_CRYPTO_OVERHEAD` = 1168 B payload) succeeds.
        let max_payload = vec![0x6Cu8; UBR3_MTU - USP_CRYPTO_OVERHEAD];
        sender
            .send_packet(make_usp_packet(sender.pool(), 2, &max_payload))
            .unwrap();
        let got_max = viewer
            .recv_packet_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("max MTU packet arrives");
        assert_eq!(got_max.payload(), max_payload.as_slice());

        // 1 byte over `UBR3_MTU` is rejected synchronously before entering TX queue.
        let too_big = vec![0xFFu8; UBR3_MTU - USP_CRYPTO_OVERHEAD + 1];
        let err = sender
            .send_packet(make_usp_packet(sender.pool(), 3, &too_big))
            .unwrap_err();
        assert!(matches!(err, TransportError::PacketTooLarge { .. }));

        // Pre-allocated batch drain receives a burst without reallocating `out`.
        for seq in 10u16..42 {
            sender
                .send_packet(make_usp_packet(sender.pool(), seq, b"burst-pkt"))
                .unwrap();
        }
        let mut batch = Vec::with_capacity(64);
        let initial_cap = batch.capacity();
        let mut total = 0usize;
        let deadline = Instant::now() + Duration::from_secs(2);
        while total < 32 && Instant::now() < deadline {
            let n = viewer.try_recv_batch(&mut batch, 64 - total).unwrap();
            total += n;
            batch.clear();
            if total < 32 {
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(total, 32);
        assert_eq!(batch.capacity(), initial_cap);

        sender.shutdown();
        viewer.shutdown();
    }

    #[test]
    fn ubr3_transport_invokes_pacer_hook_on_send() {
        #[derive(Debug)]
        struct TimedPacer {
            calls: AtomicU64,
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

        let circuit = Circuit {
            id: 101,
            generation: 1,
        };
        let secret_a = [0x55u8; 32];
        let secret_b = [0x66u8; 32];
        let sock_a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sock_b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay = MockUbr3Relay::spawn(
            circuit,
            secret_a,
            sock_a.local_addr().unwrap(),
            secret_b,
            sock_b.local_addr().unwrap(),
        );
        let pacer = Arc::new(TimedPacer {
            calls: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            per_packet_delay: Duration::from_millis(4),
        });

        let cfg_a = Ubr3TransportConfig::new(relay.addr, 0)
            .with_pacer(Arc::clone(&pacer) as Arc<dyn PacerHook>);
        let cfg_b = Ubr3TransportConfig::new(relay.addr, 1);

        let exporter = [0x41u8; 32];
        let sid = b"ubr3-pacer-test-sid";
        let sender = Ubr3MediaTransport::from_validated_socket(
            sock_a,
            cfg_a,
            Ticket::new(circuit, &secret_a),
            MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Initiator,
                CipherSuite::ChaCha20Poly1305,
            )
            .unwrap(),
        )
        .unwrap();
        let viewer = Ubr3MediaTransport::from_validated_socket(
            sock_b,
            cfg_b,
            Ticket::new(circuit, &secret_b),
            MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Responder,
                CipherSuite::ChaCha20Poly1305,
            )
            .unwrap(),
        )
        .unwrap();

        let start = Instant::now();
        for seq in 1u16..=6 {
            sender
                .send_packet(make_usp_packet(sender.pool(), seq, b"paced-payload"))
                .unwrap();
        }
        for _ in 0..6 {
            let pkt = viewer
                .recv_packet_timeout(Duration::from_secs(2))
                .unwrap()
                .expect("paced packet delivered");
            assert_eq!(pkt.payload(), b"paced-payload");
        }
        let elapsed = start.elapsed();
        assert_eq!(pacer.calls.load(Ordering::Relaxed), 6);
        assert!(
            elapsed >= Duration::from_millis(16),
            "expected actual UBR3 paced departure timing >= 16 ms for 6 packets, got {elapsed:?}"
        );
        assert!(pacer.total_bytes.load(Ordering::Relaxed) >= 6 * (UBR3_OVERHEAD as u64 + 13));

        sender.shutdown();
        viewer.shutdown();
    }

    #[test]
    fn ubr3_rx_splits_gro_coalesced_segments_and_short_tail() {
        let relay_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 4433));
        let exporter = [0x88u8; 32];
        let sid = b"ubr3-gro-split-unit";
        let (tx_cipher, _) = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap()
        .split();
        let (_, mut rx_cipher) = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap()
        .split();

        let pool = PacketPool::new(32, MAX_PACKET);
        let rx_queue = BoundedRing::<ReceivedPacket>::with_capacity(32);
        let telemetry = TransportTelemetry::new();
        let control_frames_ignored = AtomicU64::new(0);

        let full_payload_len = UBR3_SAFE_INNER_MTU - USP_CRYPTO_OVERHEAD;
        let tail_payload_len = 256usize;
        let stride = UBR3_SAFE_INNER_MTU;
        let mut gro_buf = Vec::new();
        let mut expected_payloads = Vec::new();

        for idx in 0..4u16 {
            let len = if idx < 3 {
                full_payload_len
            } else {
                tail_payload_len
            };
            let payload = vec![0x30u8.wrapping_add(idx as u8); len];
            let mut pkt = make_usp_packet(&pool, idx + 1, &payload);
            let sealed_len = tx_cipher.seal_in_place(pkt.as_full_mut(), len).unwrap();
            if idx < 3 {
                assert_eq!(sealed_len, stride);
            } else {
                assert!(sealed_len < stride);
            }
            gro_buf.extend_from_slice(&pkt.as_full_slice()[..sealed_len]);
            expected_payloads.push(payload);
        }

        assert!(gro_buf.len() > UBR3_MTU);
        process_ubr3_rx_segments(
            &gro_buf,
            stride,
            relay_addr,
            relay_addr,
            &mut rx_cipher,
            &pool,
            &rx_queue,
            &telemetry,
            &control_frames_ignored,
        );

        let snap = telemetry.snapshot();
        assert_eq!(snap.rx_packets, 4);
        assert_eq!(snap.rx_decrypt_failures, 0);
        assert_eq!(snap.rx_batches, 1);
        assert_eq!(snap.rx_max_batch_size, 4);
        for expected in expected_payloads {
            let got = rx_queue.try_pop().expect("coalesced segment decoded");
            assert_eq!(got.payload(), expected.as_slice());
            assert_eq!(got.from, relay_addr);
        }
        assert!(rx_queue.try_pop().is_none());
    }

    #[test]
    fn ubr3_live_gso_coalesced_burst_delivers_all_segments() {
        let circuit = Circuit {
            id: 0x9090,
            generation: 1,
        };
        let secret_b = [0x77u8; 32];
        let exporter = [0x5Cu8; 32];
        let sid = b"ubr3-live-gso-gro";

        let relay_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let relay_addr = relay_sock.local_addr().unwrap();
        let relay_udp = UdpSocketState::new(UdpSockRef::from(&relay_sock)).unwrap();

        let viewer_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let viewer_addr = viewer_sock.local_addr().unwrap();
        let viewer = Ubr3MediaTransport::from_validated_socket(
            viewer_sock,
            Ubr3TransportConfig::new(relay_addr, 1),
            Ticket::new(circuit, &secret_b),
            MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Responder,
                CipherSuite::Aes128Gcm,
            )
            .unwrap(),
        )
        .unwrap();

        let (tx_cipher, _) = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap()
        .split();
        let scratch_pool = PacketPool::new(16, MAX_PACKET);
        let payload_len = UBR3_SAFE_INNER_MTU - USP_CRYPTO_OVERHEAD;
        let seg_size = UBR3_SAFE_INNER_MTU;
        let burst_count = 8u16;
        let mut coalesced = Vec::with_capacity(seg_size * usize::from(burst_count));
        for seq in 1..=burst_count {
            let payload = vec![0xA0u8.wrapping_add(seq as u8); payload_len];
            let mut pkt = make_usp_packet(&scratch_pool, seq, &payload);
            let sealed_len = tx_cipher
                .seal_in_place(pkt.as_full_mut(), payload_len)
                .unwrap();
            assert_eq!(sealed_len, seg_size);
            coalesced.extend_from_slice(&pkt.as_full_slice()[..sealed_len]);
        }

        // Transmit via `quinn::udp::Transmit` GSO (`UDP_SEGMENT` on Linux), matching
        // `unbezel-relay`'s `send_coalesced_run`. Fall back to individual sends only if the host
        // OS/NIC rejects GSO.
        let transmit = quinn::udp::Transmit {
            destination: viewer_addr,
            ecn: None,
            contents: &coalesced,
            segment_size: Some(seg_size),
            src_ip: None,
        };
        if relay_udp
            .try_send(UdpSockRef::from(&relay_sock), &transmit)
            .is_err()
        {
            let _ = relay_sock.set_nonblocking(false);
            for chunk in coalesced.chunks(seg_size) {
                relay_sock.send_to(chunk, viewer_addr).unwrap();
            }
        }

        let mut received_tags = Vec::with_capacity(usize::from(burst_count));
        let deadline = Instant::now() + Duration::from_secs(2);
        while received_tags.len() < usize::from(burst_count) && Instant::now() < deadline {
            if let Some(pkt) = viewer
                .recv_packet_timeout(Duration::from_millis(50))
                .unwrap()
            {
                let payload = pkt.payload();
                assert_eq!(payload.len(), payload_len);
                let tag = payload[0];
                assert!(payload.iter().all(|&b| b == tag));
                received_tags.push(tag);
            }
        }
        assert_eq!(received_tags.len(), usize::from(burst_count));
        assert_eq!(viewer.telemetry().rx_decrypt_failures, 0);
        received_tags.sort_unstable();
        let expected_tags: Vec<u8> = (1..=burst_count)
            .map(|seq| 0xA0u8.wrapping_add(seq as u8))
            .collect();
        assert_eq!(received_tags, expected_tags);

        viewer.shutdown();
    }

    #[test]
    fn ubr3_atomic_batch_pop_preserves_urgent_fifo_before_bulk_preemption() {
        let pool = PacketPool::new(16, 128);
        let q = PriorityTxQueue::<PacketBuf>::with_capacity(16);

        let make_pkt = |pkt_type: u8, seq: u16| {
            let mut buf = pool.try_acquire().unwrap();
            let mut hdr = [0u8; USP_HEADER_LEN];
            hdr[0] = (USP_VERSION << 4) | (pkt_type & 0x0F);
            hdr[4..6].copy_from_slice(&seq.to_le_bytes());
            buf.as_full_mut()[..USP_HEADER_LEN].copy_from_slice(&hdr);
            buf.set_len(USP_HEADER_LEN + 8);
            buf
        };

        // Enqueue Bulk B1 first, then Urgent U1, then Urgent U2.
        let b1 = make_pkt(0, 100);
        let u1 = make_pkt(7, 101);
        let u2 = make_pkt(7, 102);
        q.try_push(classify_usp_packet_priority(b1.as_slice()), b1)
            .unwrap();
        q.try_push(classify_usp_packet_priority(u1.as_slice()), u1)
            .unwrap();
        q.try_push(classify_usp_packet_priority(u2.as_slice()), u2)
            .unwrap();

        // Atomic `pop_batch_wait` must yield `[U1, U2, B1]` so U1 and U2 always transmit in
        // strict FIFO order before B1 ever runs a preemption check for a newly arrived U3.
        let mut batch = Vec::with_capacity(8);
        let n = q.pop_batch_wait(&mut batch, 8, 0, Duration::from_millis(5));
        assert_eq!(n, 3);
        let seqs: Vec<u16> = batch
            .iter()
            .map(|p| u16::from_le_bytes([p.as_slice()[4], p.as_slice()[5]]))
            .collect();
        assert_eq!(seqs, vec![101, 102, 100]);

        // Even if U3 arrives now while B1 is next in `batch`, draining `batch` transmits U1, U2,
        // then B1's preemption loop pops U3, then B1 -> strict urgent FIFO `[U1, U2, U3, B1]`.
        let u3 = make_pkt(7, 103);
        q.try_push(classify_usp_packet_priority(u3.as_slice()), u3)
            .unwrap();
        let mut sent = Vec::new();
        for pkt in batch.drain(..) {
            if !usp_packet_bypasses_pacer(pkt.as_slice()) {
                while let Some(urgent) = q.try_pop_urgent() {
                    sent.push(u16::from_le_bytes([
                        urgent.as_slice()[4],
                        urgent.as_slice()[5],
                    ]));
                }
            }
            sent.push(u16::from_le_bytes([pkt.as_slice()[4], pkt.as_slice()[5]]));
        }
        assert_eq!(sent, vec![101, 102, 103, 100]);
    }
}
