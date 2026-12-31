use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use bytes::Bytes;
use quinn::Connection;
use tokio::runtime::Handle;

use crate::{
    crypto::{
        FLAG_ENCRYPTED, MediaCipher, USP_AEAD_TAG_LEN, USP_CRYPTO_OVERHEAD, USP_HEADER_LEN,
        USP_VERSION,
    },
    error::{CryptoError, TransportError},
    mtu::SAFE_MIN_MTU,
    pool::{LAN_JUMBO_MTU_BYTES, PacketBuf, PacketPool},
    udp::{
        BoundedRing, MicrosecondPacer, NoopPacer, PacerHook, PriorityTxQueue, ReceivedPacket,
        TelemetrySnapshot, TransportTelemetry, TxPriority, TxQueueWaitRing, UdpMediaTransport,
        classify_usp_packet_priority, usp_packet_bypasses_pacer,
    },
};

const QUIC_TX_IDLE_WAIT: Duration = Duration::from_millis(10);
const QUIC_TX_BACKPRESSURE_WAIT: Duration = Duration::from_micros(500);

/// Active transport backing a [`MediaDatagramTransport`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// Dedicated raw UDP media socket plane with 0-RTT AEAD encryption.
    RawUdp,
    /// Cross-WAN end-to-end encrypted UDP relay (`UBRL`, zero-trust stateless forwarder).
    EncryptedRelay,
    /// Fallback RFC 9221 QUIC unreliable datagram plane.
    QuicDatagram,
}

/// Unified synchronous datagram transport trait shared by [`UdpMediaTransport`] and
/// [`QuicDatagramFallback`] so upper streaming layers (FEC, reassembler, hybrid codec)
/// can switch between raw UDP and QUIC datagrams with zero code changes.
pub trait MediaDatagramTransport: Send + Sync + fmt::Debug {
    /// Identifies whether this transport uses raw UDP or QUIC datagrams.
    fn kind(&self) -> TransportKind;

    /// Returns the shared pre-allocated [`PacketPool`].
    fn pool(&self) -> &PacketPool;

    /// Maximum plaintext payload bytes fitting inside a single datagram.
    fn max_datagram_payload(&self) -> usize;

    /// Active wire MTU / maximum datagram size in bytes.
    fn active_mtu(&self) -> usize;

    /// Transmits a pooled packet `[16B USP header | plaintext payload]`.
    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError>;

    /// Current number of outbound packets queued for transmission (`0` if unqueued).
    #[inline]
    fn tx_queue_len(&self) -> usize {
        0
    }

    /// Configured outbound transmit queue capacity (`0` if unqueued or unknown).
    #[inline]
    fn tx_queue_capacity(&self) -> usize {
        0
    }

    /// Returns the live [`MicrosecondPacer`] attached to this transport, if any, so congestion
    /// control can continuously adjust its pacing rate across all fallback/relay paths.
    #[inline]
    fn pacing_controller(&self) -> Option<Arc<MicrosecondPacer>> {
        None
    }

    /// Measured transmit queue / pacing wait time in microseconds for `packet_seq` (`depart_ts -
    /// enqueue_ts`), if tracked by this transport.
    #[inline]
    fn tx_queue_wait_us(&self, _packet_seq: u16) -> Option<u32> {
        None
    }

    /// Monotonic generation counter incremented whenever TX AEAD key-epoch rotation is requested
    /// (`0` if this transport does not rotate TX key epochs).
    #[inline]
    fn tx_key_epoch_generation(&self) -> u64 {
        0
    }

    /// Feeds receiver SACK telemetry `(stream_id, highest_packet_seq, sack_bitmap)` into the
    /// transport's UDP GSO probe controller (no-op for non-GSO transports).
    #[inline]
    fn on_gso_sack_feedback(&self, _stream_id: u8, _highest_packet_seq: u16, _sack_bitmap: u64) {}

    /// Non-blocking receive of the next inbound packet.
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError>;

    /// Waits up to `timeout` for the next inbound packet.
    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError>;

    /// Drains up to `max` queued inbound packets into `out`.
    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError>;

    /// Returns live transport telemetry counters and RTT statistics.
    fn telemetry(&self) -> TelemetrySnapshot;

    /// Shuts down background transport resources cleanly.
    fn shutdown(&self);
}

impl MediaDatagramTransport for UdpMediaTransport {
    #[inline]
    fn kind(&self) -> TransportKind {
        TransportKind::RawUdp
    }

    #[inline]
    fn pool(&self) -> &PacketPool {
        Self::pool(self)
    }

    #[inline]
    fn max_datagram_payload(&self) -> usize {
        Self::max_datagram_payload(self)
    }

    #[inline]
    fn active_mtu(&self) -> usize {
        Self::active_mtu(self)
    }

    #[inline]
    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        Self::send_packet(self, packet)
    }

    #[inline]
    fn tx_queue_len(&self) -> usize {
        Self::tx_queue_len(self)
    }

    #[inline]
    fn tx_queue_capacity(&self) -> usize {
        Self::tx_queue_capacity(self)
    }

    #[inline]
    fn tx_queue_wait_us(&self, packet_seq: u16) -> Option<u32> {
        Self::tx_queue_wait_us(self, packet_seq)
    }

    #[inline]
    fn tx_key_epoch_generation(&self) -> u64 {
        Self::tx_key_epoch_generation(self)
    }

    #[inline]
    fn on_gso_sack_feedback(&self, stream_id: u8, highest_packet_seq: u16, sack_bitmap: u64) {
        Self::on_gso_sack_feedback(self, stream_id, highest_packet_seq, sack_bitmap);
    }

    #[inline]
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        Self::try_recv_packet(self)
    }

    #[inline]
    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        Self::recv_packet_timeout(self, timeout)
    }

    #[inline]
    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        Self::try_recv_batch(self, out, max)
    }

    #[inline]
    fn telemetry(&self) -> TelemetrySnapshot {
        Self::telemetry(self)
    }

    #[inline]
    fn shutdown(&self) {
        Self::shutdown(self);
    }
}

/// Trait abstracting an underlying QUIC unreliable datagram connection
/// (implemented directly for `quinn::Connection` via [`QuinnConnectionBackend`]).
pub trait QuicDatagramBackend: Send + Sync + fmt::Debug {
    /// Sends one unreliable QUIC datagram.
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError>;

    /// Non-blocking poll for one received QUIC datagram.
    fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError>;

    /// Waits up to `timeout` for one received QUIC datagram.
    fn recv_datagram_timeout(&self, timeout: Duration) -> Result<Option<Bytes>, TransportError>;

    /// Maximum datagram size supported by the QUIC connection right now.
    fn max_datagram_size(&self) -> usize;

    /// Remaining byte headroom in the underlying QUIC send buffer before older unsent datagrams
    /// would be silently evicted (`None` when the backend does not expose buffer headroom).
    #[inline]
    fn send_buffer_space(&self) -> Option<usize> {
        None
    }

    /// Remote peer socket address associated with this QUIC connection.
    fn peer_addr(&self) -> SocketAddr;

    /// Stops receiving and releases any background reader resources.
    fn close(&self);
}

/// Production [`QuicDatagramBackend`] bridging directly into `quinn::Connection::send_datagram`
/// and `quinn::Connection::read_datagram` while keeping upper media layers 100% synchronous.
pub struct QuinnConnectionBackend {
    conn: Connection,
    rx_ring: Arc<BoundedRing<Bytes>>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    closed: Arc<AtomicBool>,
}

impl fmt::Debug for QuinnConnectionBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuinnConnectionBackend")
            .field("remote_addr", &self.conn.remote_address())
            .field("max_datagram_size", &self.conn.max_datagram_size())
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl QuinnConnectionBackend {
    /// Attaches to an established `quinn::Connection` using `runtime` to drive
    /// `Connection::read_datagram` into a bounded pre-allocated ring queue.
    pub fn new(conn: Connection, runtime: &Handle, rx_queue_capacity: usize) -> Self {
        let rx_ring = Arc::new(BoundedRing::with_capacity(rx_queue_capacity));
        let closed = Arc::new(AtomicBool::new(false));
        let task_conn = conn.clone();
        let task_ring = Arc::clone(&rx_ring);
        let task_closed = Arc::clone(&closed);

        let handle = runtime.spawn(async move {
            while !task_closed.load(Ordering::Acquire) {
                match task_conn.read_datagram().await {
                    Ok(datagram) => {
                        let _ = task_ring.try_push(datagram);
                    }
                    Err(_) => break,
                }
            }
            task_closed.store(true, Ordering::Release);
            task_ring.close();
        });

        Self {
            conn,
            rx_ring,
            reader_task: Mutex::new(Some(handle)),
            closed,
        }
    }
}

impl QuicDatagramBackend for QuinnConnectionBackend {
    #[inline]
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        self.conn
            .send_datagram(data)
            .map_err(|err| TransportError::QuicDatagram(err.to_string()))
    }

    #[inline]
    fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
        if let Some(dgram) = self.rx_ring.try_pop() {
            return Ok(Some(dgram));
        }
        if self.closed.load(Ordering::Acquire) || self.rx_ring.is_closed() {
            return Err(TransportError::Closed);
        }
        Ok(None)
    }

    #[inline]
    fn recv_datagram_timeout(&self, timeout: Duration) -> Result<Option<Bytes>, TransportError> {
        if let Some(dgram) = self.rx_ring.pop_timeout(timeout) {
            return Ok(Some(dgram));
        }
        if self.closed.load(Ordering::Acquire) || self.rx_ring.is_closed() {
            return Err(TransportError::Closed);
        }
        Ok(None)
    }

    #[inline]
    fn max_datagram_size(&self) -> usize {
        self.conn.max_datagram_size().unwrap_or(SAFE_MIN_MTU)
    }

    #[inline]
    fn send_buffer_space(&self) -> Option<usize> {
        Some(self.conn.datagram_send_buffer_space())
    }

    #[inline]
    fn peer_addr(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.rx_ring.close();
        if let Ok(mut guard) = self.reader_task.lock()
            && let Some(task) = guard.take()
        {
            task.abort();
        }
    }
}

impl Drop for QuinnConnectionBackend {
    fn drop(&mut self) {
        self.close();
    }
}

/// Configuration for [`QuicDatagramFallback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuicDatagramConfig {
    /// Pre-allocated buffer pool capacity.
    pub pool_capacity: usize,
    /// Per-buffer byte capacity (default `LAN_JUMBO_MTU_BYTES`).
    pub pool_buf_size: usize,
}

impl Default for QuicDatagramConfig {
    fn default() -> Self {
        Self {
            pool_capacity: 256,
            pool_buf_size: LAN_JUMBO_MTU_BYTES,
        }
    }
}

/// Paced priority-queue transmit configuration for [`QuicDatagramFallback::new_paced`].
#[derive(Debug, Clone)]
pub struct QuicPacedTxConfig {
    /// Bounded outbound priority TX queue capacity in packets (`tx_queue_capacity`).
    pub tx_queue_capacity: usize,
    /// Transmit pacer smoothing WAN/P2P bursts (e.g. [`MicrosecondPacer`]).
    pub pacer: Arc<dyn PacerHook>,
    /// Optional live [`MicrosecondPacer`] handle surfaced via
    /// [`MediaDatagramTransport::pacing_controller`] so sender CC updates the pacing rate.
    pub pacer_controller: Option<Arc<MicrosecondPacer>>,
    /// Minimum QUIC send-buffer headroom reserved for urgent/KVM datagrams when sending
    /// non-urgent media packets (prevents video bursts from silently evicting input or ACKs).
    pub headroom_reserve_bytes: usize,
    /// Optional upper cap on bytes allowed to accumulate inside the underlying QUIC send buffer
    /// for non-urgent media packets (`0` = disabled, limited only by `headroom_reserve_bytes`).
    ///
    /// Keeping Quinn's internal unsent datagram backlog bounded (e.g. `64 KiB` on a `2 MiB` QUIC
    /// buffer) prevents bulk video/tile bursts from disappearing into an unmeasured 2 MiB sinkhole
    /// where `tx_queue_len()` looks empty, pacing waits are hidden from TWCC calibration, and
    /// urgent audio/ACK/KVM packets queue behind megabytes of bulk frames.
    pub max_quinn_buffered_bytes: usize,
    /// Whether to spawn the background paced TX worker thread (`false` for deterministic
    /// step-by-step formal-verification replays driven via
    /// [`QuicDatagramFallback::try_pump_one_tx_packet`]).
    pub spawn_tx_thread: bool,
}

impl Default for QuicPacedTxConfig {
    fn default() -> Self {
        Self {
            tx_queue_capacity: 2048,
            pacer: Arc::new(NoopPacer),
            pacer_controller: None,
            headroom_reserve_bytes: 0,
            max_quinn_buffered_bytes: 0,
            spawn_tx_thread: true,
        }
    }
}

impl QuicPacedTxConfig {
    /// Creates a paced TX configuration attached to a live [`MicrosecondPacer`] controller.
    pub fn with_microsecond_pacer(
        tx_queue_capacity: usize,
        pacer: Arc<MicrosecondPacer>,
        headroom_reserve_bytes: usize,
    ) -> Self {
        let hook: Arc<dyn PacerHook> = Arc::clone(&pacer) as Arc<dyn PacerHook>;
        Self {
            tx_queue_capacity,
            pacer: hook,
            pacer_controller: Some(pacer),
            headroom_reserve_bytes,
            max_quinn_buffered_bytes: 0,
            spawn_tx_thread: true,
        }
    }

    /// Sets [`Self::max_quinn_buffered_bytes`], capping how many bytes of non-urgent media may
    /// accumulate inside the underlying QUIC datagram buffer before backpressuring into the
    /// paced priority TX queue.
    #[must_use]
    pub const fn with_max_quinn_buffered_bytes(mut self, bytes: usize) -> Self {
        self.max_quinn_buffered_bytes = bytes;
        self
    }
}

/// Outcome of one deterministic step of [`QuicDatagramFallback::try_pump_one_tx_packet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuicTxPumpOutcome {
    /// Queue was empty; nothing transmitted.
    Idle,
    /// One packet was dequeued and handed to `QuicDatagramBackend::send_datagram`.
    Sent,
    /// Next packet is waiting on the transmit pacer for `delay` (left in queue).
    PacingWait { priority: TxPriority, delay: Duration },
    /// Underlying QUIC send buffer lacked headroom for the next packet (left in queue to avoid
    /// silent oldest-first datagram eviction).
    Backpressured(TxPriority),
    /// Transport is closed.
    Closed,
}

struct PacedTxState {
    queue: Arc<PriorityTxQueue<PacketBuf>>,
    tx_wait_ring: Arc<TxQueueWaitRing>,
    pacer: Arc<dyn PacerHook>,
    pacer_controller: Option<Arc<MicrosecondPacer>>,
    headroom_reserve_bytes: usize,
    max_quinn_buffered_bytes: usize,
    max_observed_space: Arc<AtomicUsize>,
    tx_thread: Mutex<Option<JoinHandle<()>>>,
}

/// Fallback [`MediaDatagramTransport`] running USP frames over RFC 9221 QUIC datagrams.
///
/// By default (`cipher: None`), relies on QUIC's native TLS 1.3 AEAD encryption (16-byte USP
/// header only, avoiding double encryption). Pass `Some(MediaCipher)` if end-to-end inner USP
/// AEAD authentication and anti-replay are also desired.
pub struct QuicDatagramFallback<B: QuicDatagramBackend> {
    backend: Arc<B>,
    pool: PacketPool,
    cipher: Option<Arc<Mutex<MediaCipher>>>,
    telemetry: Arc<TransportTelemetry>,
    closed: Arc<AtomicBool>,
    paced: Option<PacedTxState>,
}

impl<B: QuicDatagramBackend> fmt::Debug for QuicDatagramFallback<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicDatagramFallback")
            .field("backend", &self.backend)
            .field("inner_cipher_enabled", &self.cipher.is_some())
            .field("paced_tx_enabled", &self.paced.is_some())
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<B: QuicDatagramBackend> QuicDatagramFallback<B> {
    /// Wraps any [`QuicDatagramBackend`] with a pre-allocated [`PacketPool`] and optional
    /// inner [`MediaCipher`] using synchronous direct datagram sends.
    pub fn new(backend: B, config: QuicDatagramConfig, cipher: Option<MediaCipher>) -> Self {
        Self {
            backend: Arc::new(backend),
            pool: PacketPool::new(config.pool_capacity, config.pool_buf_size),
            cipher: cipher.map(|c| Arc::new(Mutex::new(c))),
            telemetry: Arc::new(TransportTelemetry::new()),
            closed: Arc::new(AtomicBool::new(false)),
            paced: None,
        }
    }

    /// Wraps any `'static` [`QuicDatagramBackend`] with a bounded priority TX queue, transmit
    /// pacing, and QUIC send-buffer headroom backpressure to prevent silent oldest-first datagram
    /// eviction on large bursts.
    pub fn new_paced(
        backend: B,
        config: QuicDatagramConfig,
        cipher: Option<MediaCipher>,
        tx_config: QuicPacedTxConfig,
    ) -> Self
    where
        B: 'static,
    {
        let backend = Arc::new(backend);
        let pool = PacketPool::new(config.pool_capacity, config.pool_buf_size);
        let cipher = cipher.map(|c| Arc::new(Mutex::new(c)));
        let telemetry = Arc::new(TransportTelemetry::new());
        let closed = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(if cipher.is_some() {
            PriorityTxQueue::with_exact_capacity_replay_guarded(tx_config.tx_queue_capacity)
        } else {
            PriorityTxQueue::with_exact_capacity(tx_config.tx_queue_capacity)
        });
        let tx_wait_ring = Arc::new(TxQueueWaitRing::new());
        let max_observed_space = Arc::new(AtomicUsize::new(0));
        let tx_thread = if tx_config.spawn_tx_thread {
            let t_backend = Arc::clone(&backend);
            let t_queue = Arc::clone(&queue);
            let t_wait_ring = Arc::clone(&tx_wait_ring);
            let t_cipher = cipher.clone();
            let t_pacer = Arc::clone(&tx_config.pacer);
            let t_pacer_ctrl = tx_config.pacer_controller.clone();
            let t_telemetry = Arc::clone(&telemetry);
            let t_closed = Arc::clone(&closed);
            let t_max_space = Arc::clone(&max_observed_space);
            let reserve = tx_config.headroom_reserve_bytes;
            let max_buffered = tx_config.max_quinn_buffered_bytes;
            thread::Builder::new()
                .name("usp-quic-tx".to_owned())
                .spawn(move || {
                    run_quic_tx_loop(
                        &*t_backend,
                        &t_queue,
                        &t_wait_ring,
                        t_cipher.as_deref(),
                        t_pacer.as_ref(),
                        t_pacer_ctrl.as_deref(),
                        reserve,
                        max_buffered,
                        &t_max_space,
                        &t_telemetry,
                        &t_closed,
                    );
                })
                .ok()
        } else {
            None
        };
        Self {
            backend,
            pool,
            cipher,
            telemetry,
            closed,
            paced: Some(PacedTxState {
                queue,
                tx_wait_ring,
                pacer: tx_config.pacer,
                pacer_controller: tx_config.pacer_controller,
                headroom_reserve_bytes: tx_config.headroom_reserve_bytes,
                max_quinn_buffered_bytes: tx_config.max_quinn_buffered_bytes,
                max_observed_space,
                tx_thread: Mutex::new(tx_thread),
            }),
        }
    }

    /// Executes one non-blocking transmit pump step when configured via [`Self::new_paced`].
    ///
    /// Used both by the internal paced TX worker thread and by deterministic formal-verification
    /// replays (`spawn_tx_thread: false`).
    pub fn try_pump_one_tx_packet(&self) -> QuicTxPumpOutcome {
        let Some(ref paced) = self.paced else {
            return QuicTxPumpOutcome::Idle;
        };
        pump_one_tx_packet_inner(
            &*self.backend,
            &paced.queue,
            &paced.tx_wait_ring,
            self.cipher.as_deref(),
            paced.pacer.as_ref(),
            paced.pacer_controller.as_deref(),
            paced.headroom_reserve_bytes,
            paced.max_quinn_buffered_bytes,
            &paced.max_observed_space,
            &self.telemetry,
            &self.closed,
        )
    }

    /// Borrows the underlying QUIC datagram backend.
    #[inline]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns the shared telemetry handle.
    #[inline]
    pub fn telemetry_handle(&self) -> &Arc<TransportTelemetry> {
        &self.telemetry
    }

    fn decode_inbound(&self, raw: &[u8]) -> Result<ReceivedPacket, TransportError> {
        let recv_at = Instant::now();
        let Some(mut pkt) = self.pool.try_acquire() else {
            self.telemetry
                .rx_queue_drops
                .fetch_add(1, Ordering::Relaxed);
            return Err(TransportError::PoolExhausted);
        };
        if raw.len() > pkt.capacity() {
            self.telemetry
                .rx_decrypt_failures
                .fetch_add(1, Ordering::Relaxed);
            return Err(TransportError::PacketTooLarge {
                len: raw.len(),
                max: pkt.capacity(),
            });
        }

        pkt.as_full_mut()[..raw.len()].copy_from_slice(raw);

        if let Some(ref cipher_mutex) = self.cipher {
            let Ok(mut cipher) = cipher_mutex.lock() else {
                return Err(TransportError::Closed);
            };
            match cipher.open_in_place(&mut pkt.as_full_mut()[..raw.len()]) {
                Ok(payload_len) => {
                    pkt.set_len(USP_HEADER_LEN + payload_len);
                    self.telemetry.rx_packets.fetch_add(1, Ordering::Relaxed);
                    self.telemetry
                        .rx_bytes
                        .fetch_add(raw.len() as u64, Ordering::Relaxed);
                    self.telemetry
                        .rx_plaintext_bytes
                        .fetch_add(payload_len as u64, Ordering::Relaxed);
                    Ok(ReceivedPacket {
                        buf: pkt,
                        from: self.backend.peer_addr(),
                        recv_at,
                    })
                }
                Err(err @ CryptoError::ReplayDetected { .. }) => {
                    self.telemetry
                        .rx_replay_drops
                        .fetch_add(1, Ordering::Relaxed);
                    Err(TransportError::Crypto(err))
                }
                Err(err) => {
                    self.telemetry
                        .rx_decrypt_failures
                        .fetch_add(1, Ordering::Relaxed);
                    Err(TransportError::Crypto(err))
                }
            }
        } else {
            if raw.len() < USP_HEADER_LEN {
                self.telemetry
                    .rx_decrypt_failures
                    .fetch_add(1, Ordering::Relaxed);
                return Err(TransportError::Crypto(CryptoError::PacketTooShort {
                    actual: raw.len(),
                    minimum: USP_HEADER_LEN,
                }));
            }
            let version = raw[0] >> 4;
            if version != USP_VERSION {
                self.telemetry
                    .rx_decrypt_failures
                    .fetch_add(1, Ordering::Relaxed);
                return Err(TransportError::Crypto(CryptoError::UnsupportedVersion(
                    version,
                )));
            }
            pkt.set_len(raw.len());
            let payload_len = raw.len() - USP_HEADER_LEN;
            self.telemetry.rx_packets.fetch_add(1, Ordering::Relaxed);
            self.telemetry
                .rx_bytes
                .fetch_add(raw.len() as u64, Ordering::Relaxed);
            self.telemetry
                .rx_plaintext_bytes
                .fetch_add(payload_len as u64, Ordering::Relaxed);
            Ok(ReceivedPacket {
                buf: pkt,
                from: self.backend.peer_addr(),
                recv_at,
            })
        }
    }
}

impl QuicDatagramFallback<QuinnConnectionBackend> {
    /// Convenience constructor plugging directly into a `quinn::Connection`.
    pub fn from_quinn_connection(
        conn: Connection,
        runtime: &Handle,
        config: QuicDatagramConfig,
        cipher: Option<MediaCipher>,
    ) -> Self {
        let backend = QuinnConnectionBackend::new(conn, runtime, config.pool_capacity);
        Self::new(backend, config, cipher)
    }

    /// Convenience constructor plugging directly into a `quinn::Connection` with a paced priority TX
    /// queue and send-buffer headroom backpressure.
    pub fn from_quinn_connection_paced(
        conn: Connection,
        runtime: &Handle,
        config: QuicDatagramConfig,
        cipher: Option<MediaCipher>,
        tx_config: QuicPacedTxConfig,
    ) -> Self {
        let backend = QuinnConnectionBackend::new(conn, runtime, config.pool_capacity);
        Self::new_paced(backend, config, cipher, tx_config)
    }
}

fn validate_outbound_packet<B: QuicDatagramBackend>(
    backend: &B,
    has_cipher: bool,
    packet: &PacketBuf,
) -> Result<usize, TransportError> {
    let plain_frame_len = packet.len();
    if plain_frame_len < USP_HEADER_LEN {
        return Err(TransportError::Crypto(CryptoError::PacketTooShort {
            actual: plain_frame_len,
            minimum: USP_HEADER_LEN,
        }));
    }
    let max_wire = backend.max_datagram_size();
    if has_cipher {
        let needed = plain_frame_len + USP_AEAD_TAG_LEN;
        if needed > max_wire {
            return Err(TransportError::PacketTooLarge {
                len: needed,
                max: max_wire,
            });
        }
        Ok(needed)
    } else {
        if plain_frame_len > max_wire {
            return Err(TransportError::PacketTooLarge {
                len: plain_frame_len,
                max: max_wire,
            });
        }
        let version = packet.as_slice()[0] >> 4;
        if version != USP_VERSION {
            return Err(TransportError::Crypto(CryptoError::UnsupportedVersion(
                version,
            )));
        }
        Ok(plain_frame_len)
    }
}

fn send_packet_direct<B: QuicDatagramBackend>(
    backend: &B,
    cipher: Option<&Mutex<MediaCipher>>,
    telemetry: &TransportTelemetry,
    mut packet: PacketBuf,
) -> Result<(), TransportError> {
    let plain_frame_len = packet.len();
    let payload_len = plain_frame_len - USP_HEADER_LEN;
    let wire_len = if let Some(cipher_mutex) = cipher {
        let Ok(cipher) = cipher_mutex.lock() else {
            return Err(TransportError::Closed);
        };
        let sealed = cipher.seal_in_place(packet.as_full_mut(), payload_len)?;
        packet.set_len(sealed);
        sealed
    } else {
        // Clear inner ENCRYPTED bit because QUIC TLS 1.3 provides wire encryption.
        packet.as_mut_slice()[1] &= !FLAG_ENCRYPTED;
        plain_frame_len
    };

    let bytes = Bytes::copy_from_slice(packet.as_slice());
    match backend.send_datagram(bytes) {
        Ok(()) => {
            telemetry.tx_packets.fetch_add(1, Ordering::Relaxed);
            telemetry
                .tx_bytes
                .fetch_add(wire_len as u64, Ordering::Relaxed);
            telemetry
                .tx_plaintext_bytes
                .fetch_add(payload_len as u64, Ordering::Relaxed);
            Ok(())
        }
        Err(err) => {
            telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
            Err(err)
        }
    }
}

/// Computes the effective per-packet QUIC send-buffer cap for non-urgent media.
///
/// When a live [`MicrosecondPacer`] is attached, scales the cap to ~10 ms of the active pacing
/// rate (clamped to `[min(4 KiB, max_quinn_buffered_bytes), max_quinn_buffered_bytes]`) so low
/// WAN bitrates (e.g. 2 Mbps) never accumulate tens of kilobytes (~200 ms) of unmeasured backlog
/// inside Quinn after `TxQueueWaitRing::record_depart()`.
#[inline]
fn effective_max_quinn_buffered_bytes(
    max_quinn_buffered_bytes: usize,
    pacer_controller: Option<&MicrosecondPacer>,
) -> usize {
    if max_quinn_buffered_bytes == 0 {
        return 0;
    }
    let Some(ctrl) = pacer_controller else {
        return max_quinn_buffered_bytes;
    };
    let target_10ms =
        usize::try_from((ctrl.target_bps() / 8) / 100).unwrap_or(max_quinn_buffered_bytes);
    let floor = (4 * 1024).min(max_quinn_buffered_bytes);
    target_10ms.clamp(floor, max_quinn_buffered_bytes)
}

#[allow(clippy::too_many_arguments)]
fn pump_one_tx_packet_inner<B: QuicDatagramBackend>(
    backend: &B,
    tx_queue: &PriorityTxQueue<PacketBuf>,
    tx_wait_ring: &TxQueueWaitRing,
    cipher: Option<&Mutex<MediaCipher>>,
    pacer: &dyn PacerHook,
    pacer_controller: Option<&MicrosecondPacer>,
    headroom_reserve_bytes: usize,
    max_quinn_buffered_bytes: usize,
    max_observed_space: &AtomicUsize,
    telemetry: &TransportTelemetry,
    closed: &AtomicBool,
) -> QuicTxPumpOutcome {
    if closed.load(Ordering::Acquire) {
        return QuicTxPumpOutcome::Closed;
    }
    let cipher_overhead = if cipher.is_some() {
        USP_AEAD_TAG_LEN
    } else {
        0
    };
    let effective_max_buffered =
        effective_max_quinn_buffered_bytes(max_quinn_buffered_bytes, pacer_controller);
    // Query QUIC send buffer space outside the TX queue lock to avoid lock nesting.
    let space = backend.send_buffer_space();
    let observed_max = space.map(|avail| {
        max_observed_space
            .fetch_max(avail, Ordering::AcqRel)
            .max(avail)
    });
    let now = Instant::now();
    let mut blocked = None;

    match tx_queue.try_pop_if(|priority, pkt| {
        let wire_len = pkt.len().saturating_add(cipher_overhead);
        let reserve = if priority == TxPriority::Urgent {
            0
        } else {
            headroom_reserve_bytes
        };
        if let Some(avail) = space {
            if avail < wire_len.saturating_add(reserve) {
                blocked = Some(QuicTxPumpOutcome::Backpressured(priority));
                return false;
            }
            if priority != TxPriority::Urgent
                && effective_max_buffered > 0
                && let Some(max_space) = observed_max
                && max_space > effective_max_buffered.saturating_add(reserve)
            {
                let quinn_queued = max_space.saturating_sub(avail);
                if quinn_queued > 0
                    && quinn_queued.saturating_add(wire_len) > effective_max_buffered
                {
                    blocked = Some(QuicTxPumpOutcome::Backpressured(priority));
                    return false;
                }
            }
        }
        if !usp_packet_bypasses_pacer(pkt.as_slice()) {
            let delay = pacer.peek_delay(wire_len, now).unwrap_or(Duration::ZERO);
            if !delay.is_zero() {
                blocked = Some(QuicTxPumpOutcome::PacingWait { priority, delay });
                return false;
            }
        }
        true
    }) {
        Ok(None) => QuicTxPumpOutcome::Idle,
        Err(_) => blocked.unwrap_or(QuicTxPumpOutcome::Idle),
        Ok(Some((_priority, pkt))) => {
            if !usp_packet_bypasses_pacer(pkt.as_slice()) {
                let wire_len = pkt.len().saturating_add(cipher_overhead);
                let _ = pacer.pace_delay(wire_len, Instant::now());
            }
            if validate_outbound_packet(backend, cipher.is_some(), &pkt).is_err() {
                telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                return QuicTxPumpOutcome::Sent;
            }
            tx_wait_ring.record_depart(pkt.as_slice());
            let _ = send_packet_direct(backend, cipher, telemetry, pkt);
            QuicTxPumpOutcome::Sent
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_quic_tx_loop<B: QuicDatagramBackend>(
    backend: &B,
    tx_queue: &PriorityTxQueue<PacketBuf>,
    tx_wait_ring: &TxQueueWaitRing,
    cipher: Option<&Mutex<MediaCipher>>,
    pacer: &dyn PacerHook,
    pacer_controller: Option<&MicrosecondPacer>,
    headroom_reserve_bytes: usize,
    max_quinn_buffered_bytes: usize,
    max_observed_space: &AtomicUsize,
    telemetry: &TransportTelemetry,
    closed: &AtomicBool,
) {
    while !closed.load(Ordering::Acquire) {
        match pump_one_tx_packet_inner(
            backend,
            tx_queue,
            tx_wait_ring,
            cipher,
            pacer,
            pacer_controller,
            headroom_reserve_bytes,
            max_quinn_buffered_bytes,
            max_observed_space,
            telemetry,
            closed,
        ) {
            QuicTxPumpOutcome::Sent => {}
            QuicTxPumpOutcome::Idle => {
                tx_queue.wait_until_non_empty(QUIC_TX_IDLE_WAIT, closed);
            }
            QuicTxPumpOutcome::PacingWait { priority, delay } => {
                tx_queue.wait_for_higher_priority_or_deadline(
                    priority,
                    Instant::now() + delay,
                    closed,
                );
            }
            QuicTxPumpOutcome::Backpressured(priority) => {
                tx_queue.wait_for_higher_priority_or_deadline(
                    priority,
                    Instant::now() + QUIC_TX_BACKPRESSURE_WAIT,
                    closed,
                );
            }
            QuicTxPumpOutcome::Closed => break,
        }
    }
}

impl<B: QuicDatagramBackend> Drop for QuicDatagramFallback<B> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl<B: QuicDatagramBackend> MediaDatagramTransport for QuicDatagramFallback<B> {
    #[inline]
    fn kind(&self) -> TransportKind {
        TransportKind::QuicDatagram
    }

    #[inline]
    fn pool(&self) -> &PacketPool {
        &self.pool
    }

    #[inline]
    fn max_datagram_payload(&self) -> usize {
        let overhead = if self.cipher.is_some() {
            USP_CRYPTO_OVERHEAD
        } else {
            USP_HEADER_LEN
        };
        self.backend.max_datagram_size().saturating_sub(overhead)
    }

    #[inline]
    fn active_mtu(&self) -> usize {
        self.backend.max_datagram_size()
    }

    #[inline]
    fn tx_queue_len(&self) -> usize {
        self.paced.as_ref().map_or(0, |p| p.queue.len())
    }

    #[inline]
    fn tx_queue_capacity(&self) -> usize {
        self.paced.as_ref().map_or(0, |p| p.queue.capacity())
    }

    #[inline]
    fn pacing_controller(&self) -> Option<Arc<MicrosecondPacer>> {
        self.paced
            .as_ref()
            .and_then(|p| p.pacer_controller.as_ref().map(Arc::clone))
    }

    #[inline]
    fn tx_queue_wait_us(&self, packet_seq: u16) -> Option<u32> {
        self.paced
            .as_ref()
            .and_then(|p| p.tx_wait_ring.lookup_wait_us(packet_seq))
    }

    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        validate_outbound_packet(&*self.backend, self.cipher.is_some(), &packet)?;
        if let Some(ref paced) = self.paced {
            let priority = classify_usp_packet_priority(packet.as_slice());
            paced.tx_wait_ring.record_enqueue(packet.as_slice());
            if paced.queue.try_push(priority, packet).is_err() {
                self.telemetry
                    .tx_queue_drops
                    .fetch_add(1, Ordering::Relaxed);
                return Err(if self.closed.load(Ordering::Acquire) {
                    TransportError::Closed
                } else {
                    TransportError::QueueFull
                });
            }
            return Ok(());
        }
        send_packet_direct(
            &*self.backend,
            self.cipher.as_deref(),
            &self.telemetry,
            packet,
        )
    }

    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let Some(raw) = self.backend.try_recv_datagram()? else {
            return Ok(None);
        };
        self.decode_inbound(&raw).map(Some)
    }

    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let Some(raw) = self.backend.recv_datagram_timeout(timeout)? else {
            return Ok(None);
        };
        self.decode_inbound(&raw).map(Some)
    }

    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        let mut received = 0;
        while received < max {
            let Some(pkt) = self.try_recv_packet()? else {
                break;
            };
            out.push(pkt);
            received += 1;
        }
        if received > 0 {
            self.telemetry.rx_batches.fetch_add(1, Ordering::Relaxed);
            self.telemetry
                .rx_max_batch_size
                .fetch_max(received as u64, Ordering::Relaxed);
        }
        Ok(received)
    }

    #[inline]
    fn telemetry(&self) -> TelemetrySnapshot {
        self.telemetry.snapshot()
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(ref paced) = self.paced {
            paced.queue.close();
        }
        self.backend.close();
        if let Some(ref paced) = self.paced
            && let Ok(mut guard) = paced.tx_thread.lock()
            && let Some(handle) = guard.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

/// Deterministic in-memory paired [`QuicDatagramBackend`] for zero-network tests and simulations.
#[derive(Debug)]
pub struct InMemoryQuicDatagramPair {
    tx: Arc<BoundedRing<Bytes>>,
    rx: Arc<BoundedRing<Bytes>>,
    max_datagram_size: usize,
    peer_addr: SocketAddr,
}

impl InMemoryQuicDatagramPair {
    /// Creates two connected endpoints simulating an RFC 9221 QUIC datagram link.
    pub fn connected(capacity: usize, max_datagram_size: usize) -> (Self, Self) {
        let a_to_b = Arc::new(BoundedRing::with_capacity(capacity));
        let b_to_a = Arc::new(BoundedRing::with_capacity(capacity));
        let addr_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10_001);
        let addr_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10_002);
        (
            Self {
                tx: Arc::clone(&a_to_b),
                rx: Arc::clone(&b_to_a),
                max_datagram_size,
                peer_addr: addr_b,
            },
            Self {
                tx: b_to_a,
                rx: a_to_b,
                max_datagram_size,
                peer_addr: addr_a,
            },
        )
    }
}

impl QuicDatagramBackend for InMemoryQuicDatagramPair {
    fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        if data.len() > self.max_datagram_size {
            return Err(TransportError::PacketTooLarge {
                len: data.len(),
                max: self.max_datagram_size,
            });
        }
        if self.tx.is_closed() {
            return Err(TransportError::Closed);
        }
        self.tx
            .try_push(data)
            .map_err(|_| TransportError::QueueFull)
    }

    fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
        if let Some(d) = self.rx.try_pop() {
            return Ok(Some(d));
        }
        if self.rx.is_closed() {
            return Err(TransportError::Closed);
        }
        Ok(None)
    }

    fn recv_datagram_timeout(&self, timeout: Duration) -> Result<Option<Bytes>, TransportError> {
        if let Some(d) = self.rx.pop_timeout(timeout) {
            return Ok(Some(d));
        }
        if self.rx.is_closed() {
            return Err(TransportError::Closed);
        }
        Ok(None)
    }

    fn max_datagram_size(&self) -> usize {
        self.max_datagram_size
    }

    fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    fn close(&self) {
        self.tx.close();
        self.rx.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{CipherSuite, SessionRole, WireHeader};

    fn send_and_verify_via_trait(
        tx: &dyn MediaDatagramTransport,
        rx: &dyn MediaDatagramTransport,
        payload: &[u8],
        seq: u16,
    ) {
        let mut pkt = tx.pool().try_acquire().unwrap();
        let hdr = WireHeader {
            packet_type: 0,
            stream_id: 1,
            packet_seq: seq,
            frame_id: 7,
            ..WireHeader::default()
        };
        hdr.encode_into(pkt.as_full_mut()).unwrap();
        pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(payload);
        pkt.set_len(USP_HEADER_LEN + payload.len());
        tx.send_packet(pkt).unwrap();

        let got = rx
            .recv_packet_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("received datagram");
        assert_eq!(got.payload(), payload);
    }

    #[test]
    fn quic_fallback_works_both_plain_and_inner_encrypted() {
        // Plain mode (relies on QUIC TLS 1.3 encryption).
        let (ep_a, ep_b) = InMemoryQuicDatagramPair::connected(32, 1200);
        let a = QuicDatagramFallback::new(ep_a, QuicDatagramConfig::default(), None);
        let b = QuicDatagramFallback::new(ep_b, QuicDatagramConfig::default(), None);
        assert_eq!(a.kind(), TransportKind::QuicDatagram);
        assert_eq!(a.max_datagram_payload(), 1200 - USP_HEADER_LEN);
        send_and_verify_via_trait(&a, &b, b"quic-fallback-tls13-only", 1);

        // Inner AEAD mode (double-authenticated E2E).
        let (ep_c, ep_d) = InMemoryQuicDatagramPair::connected(32, 1200);
        let exporter = [0x33u8; 32];
        let sid = b"quic-inner-aead";
        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::ChaCha20Poly1305,
        )
        .unwrap();
        let d_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Responder,
            CipherSuite::ChaCha20Poly1305,
        )
        .unwrap();
        let c = QuicDatagramFallback::new(ep_c, QuicDatagramConfig::default(), Some(c_cipher));
        let d = QuicDatagramFallback::new(ep_d, QuicDatagramConfig::default(), Some(d_cipher));
        assert_eq!(c.max_datagram_payload(), 1200 - USP_CRYPTO_OVERHEAD);
        send_and_verify_via_trait(&c, &d, b"quic-fallback-inner-chacha", 1);
    }

    #[tokio::test]
    async fn real_quinn_connection_datagram_fallback_roundtrip() {
        use std::sync::Arc;

        use quinn::{
            ClientConfig, Endpoint, ServerConfig, TransportConfig,
            crypto::rustls::{QuicClientConfig, QuicServerConfig},
        };
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert_der = CertificateDer::from(cert.cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));

        let mut transport_cfg = TransportConfig::default();
        transport_cfg.datagram_receive_buffer_size(Some(64 * 1024));
        transport_cfg.datagram_send_buffer_size(64 * 1024);
        let transport_cfg = Arc::new(transport_cfg);

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        let mut server_cfg =
            ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server_tls).unwrap()));
        server_cfg.transport_config(Arc::clone(&transport_cfg));

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut client_cfg =
            ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_tls).unwrap()));
        client_cfg.transport_config(transport_cfg);

        let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_addr = server_ep.local_addr().unwrap();
        let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client_ep.set_default_client_config(client_cfg);

        let (client_conn, server_conn) = tokio::join!(
            async {
                client_ep
                    .connect(server_addr, "localhost")
                    .unwrap()
                    .await
                    .unwrap()
            },
            async { server_ep.accept().await.unwrap().await.unwrap() }
        );

        let handle = tokio::runtime::Handle::current();
        let tx_fallback = QuicDatagramFallback::from_quinn_connection(
            client_conn,
            &handle,
            QuicDatagramConfig::default(),
            None,
        );
        let rx_fallback = QuicDatagramFallback::from_quinn_connection(
            server_conn,
            &handle,
            QuicDatagramConfig::default(),
            None,
        );

        // Execute synchronous `MediaDatagramTransport` operations on a blocking thread!
        tokio::task::spawn_blocking(move || {
            send_and_verify_via_trait(&tx_fallback, &rx_fallback, b"real-quinn-dgram-ok", 42);
            tx_fallback.shutdown();
            rx_fallback.shutdown();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn real_quinn_paced_large_frames_never_self_evict() {
        use std::sync::Arc;

        use quinn::{
            ClientConfig, Endpoint, ServerConfig, TransportConfig,
            crypto::rustls::{QuicClientConfig, QuicServerConfig},
        };
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert_der = CertificateDer::from(cert.cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));

        // Mirror `QuicConfig::default().datagram_buffer_bytes` (2 MiB) so multi-hundred-KB
        // 2K/4K keyframes and 4:4:4 settle bursts flow cleanly without self-eviction.
        let mut transport_cfg = TransportConfig::default();
        transport_cfg.datagram_receive_buffer_size(Some(2 * 1024 * 1024));
        transport_cfg.datagram_send_buffer_size(2 * 1024 * 1024);
        let transport_cfg = Arc::new(transport_cfg);

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();
        let mut server_cfg =
            ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server_tls).unwrap()));
        server_cfg.transport_config(Arc::clone(&transport_cfg));

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut client_cfg =
            ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_tls).unwrap()));
        client_cfg.transport_config(transport_cfg);

        let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_addr = server_ep.local_addr().unwrap();
        let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client_ep.set_default_client_config(client_cfg);

        let (client_conn, server_conn) = tokio::join!(
            async {
                client_ep
                    .connect(server_addr, "localhost")
                    .unwrap()
                    .await
                    .unwrap()
            },
            async { server_ep.accept().await.unwrap().await.unwrap() }
        );

        let handle = tokio::runtime::Handle::current();
        let pacer = Arc::new(MicrosecondPacer::new(40_000_000, 20_000));
        let tx_cfg = QuicPacedTxConfig::with_microsecond_pacer(2048, pacer, 32 * 1024);
        let pool_cfg = QuicDatagramConfig {
            pool_capacity: 2048,
            pool_buf_size: 2048,
        };
        let tx_fallback = QuicDatagramFallback::from_quinn_connection_paced(
            client_conn,
            &handle,
            pool_cfg,
            None,
            tx_cfg,
        );
        let rx_fallback =
            QuicDatagramFallback::from_quinn_connection(server_conn, &handle, pool_cfg, None);

        assert_eq!(tx_fallback.tx_queue_capacity(), 2048);
        assert!(tx_fallback.pacing_controller().is_some());

        // Transmit 3 consecutive 200 KiB frames (3 x 170 = 510 MTU datagrams) over real Quinn
        // loopback; previously a 64 KiB buffer without pacing dropped >65% of every burst.
        tokio::task::spawn_blocking(move || {
            let total_pkts: u16 = 510;
            let payload_len = tx_fallback.max_datagram_payload().min(1100);
            for seq in 0..total_pkts {
                let mut pkt = tx_fallback.pool().try_acquire().unwrap();
                let hdr = WireHeader {
                    packet_type: 0, // VideoSlice (paced Bulk)
                    stream_id: 1,
                    packet_seq: seq,
                    frame_id: u32::from(seq / 170),
                    ..WireHeader::default()
                };
                hdr.encode_into(pkt.as_full_mut()).unwrap();
                pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload_len]
                    .fill((seq & 0xFF) as u8);
                pkt.set_len(USP_HEADER_LEN + payload_len);
                tx_fallback.send_packet(pkt).unwrap();
            }

            let mut received = 0u16;
            let deadline = Instant::now() + Duration::from_secs(5);
            while received < total_pkts && Instant::now() < deadline {
                if let Some(_pkt) = rx_fallback
                    .recv_packet_timeout(Duration::from_millis(50))
                    .unwrap()
                {
                    received += 1;
                }
            }
            assert_eq!(
                received, total_pkts,
                "paced 2 MiB QUIC fallback must deliver all 510 large-frame datagrams without self-eviction"
            );
            assert_eq!(tx_fallback.telemetry().tx_queue_drops, 0);
            tx_fallback.shutdown();
            rx_fallback.shutdown();
        })
        .await
        .unwrap();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn max_quinn_buffered_bytes_backpressures_bulk_while_preserving_urgent_bypass() {
        #[derive(Debug)]
        struct MeteredBufferBackend {
            capacity: usize,
            buffered: AtomicUsize,
            sent_types: Mutex<Vec<u8>>,
        }

        impl MeteredBufferBackend {
            fn new(capacity: usize) -> Self {
                Self {
                    capacity,
                    buffered: AtomicUsize::new(0),
                    sent_types: Mutex::new(Vec::new()),
                }
            }

            fn drain_bytes(&self, bytes: usize) {
                let cur = self.buffered.load(Ordering::Acquire);
                self.buffered
                    .store(cur.saturating_sub(bytes), Ordering::Release);
            }
        }

        impl QuicDatagramBackend for MeteredBufferBackend {
            fn send_datagram(&self, datagram: Bytes) -> Result<(), TransportError> {
                self.buffered.fetch_add(datagram.len(), Ordering::AcqRel);
                let pkt_type = datagram[0] & 0x0F;
                self.sent_types.lock().unwrap().push(pkt_type);
                Ok(())
            }

            fn try_recv_datagram(&self) -> Result<Option<Bytes>, TransportError> {
                Ok(None)
            }

            fn recv_datagram_timeout(
                &self,
                _timeout: Duration,
            ) -> Result<Option<Bytes>, TransportError> {
                Ok(None)
            }

            fn max_datagram_size(&self) -> usize {
                1200
            }

            fn send_buffer_space(&self) -> Option<usize> {
                Some(
                    self.capacity
                        .saturating_sub(self.buffered.load(Ordering::Acquire)),
                )
            }

            fn peer_addr(&self) -> SocketAddr {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9000)
            }

            fn close(&self) {}
        }

        // Simulate a 2 MiB QUIC send buffer with a 4 KiB bulk cap and 32 KiB urgent reserve.
        let backend = MeteredBufferBackend::new(2 * 1024 * 1024);
        let tx_cfg = QuicPacedTxConfig {
            tx_queue_capacity: 64,
            pacer: Arc::new(NoopPacer),
            pacer_controller: None,
            headroom_reserve_bytes: 32 * 1024,
            max_quinn_buffered_bytes: 4 * 1024,
            spawn_tx_thread: false,
        };
        let tx = QuicDatagramFallback::new_paced(
            backend,
            QuicDatagramConfig {
                pool_capacity: 64,
                pool_buf_size: 2048,
            },
            None,
            tx_cfg,
        );

        // Enqueue 6 x 1000-byte bulk VideoSlice datagrams (packet_type = 0).
        for seq in 0u16..6 {
            let mut pkt = tx.pool().try_acquire().unwrap();
            let hdr = WireHeader {
                packet_type: 0,
                stream_id: 1,
                packet_seq: seq,
                frame_id: 1,
                ..WireHeader::default()
            };
            hdr.encode_into(pkt.as_full_mut()).unwrap();
            pkt.set_len(1000);
            tx.send_packet(pkt).unwrap();
        }

        // First 4 bulk packets fit inside the 4 KiB cap; the 5th must backpressure into
        // `PriorityTxQueue` so `tx_queue_len()` stays visible instead of filling the 2 MiB buffer.
        for _ in 0..4 {
            assert_eq!(tx.try_pump_one_tx_packet(), QuicTxPumpOutcome::Sent);
        }
        assert_eq!(
            tx.try_pump_one_tx_packet(),
            QuicTxPumpOutcome::Backpressured(TxPriority::Bulk)
        );
        assert_eq!(tx.tx_queue_len(), 2);

        // Urgent AudioFrame (packet_type = 5) must STILL pump immediately despite bulk backpressure!
        let mut audio = tx.pool().try_acquire().unwrap();
        let audio_hdr = WireHeader {
            packet_type: 5,
            stream_id: 1,
            packet_seq: 6,
            frame_id: 2,
            ..WireHeader::default()
        };
        audio_hdr.encode_into(audio.as_full_mut()).unwrap();
        audio.set_len(200);
        tx.send_packet(audio).unwrap();
        assert_eq!(tx.try_pump_one_tx_packet(), QuicTxPumpOutcome::Sent);
        assert_eq!(*tx.backend().sent_types.lock().unwrap().last().unwrap(), 5);

        // Once Quinn drains 2 KiB onto UDP, remaining bulk packets resume immediately.
        tx.backend().drain_bytes(2200);
        assert_eq!(tx.try_pump_one_tx_packet(), QuicTxPumpOutcome::Sent);
        assert_eq!(tx.try_pump_one_tx_packet(), QuicTxPumpOutcome::Sent);
        assert_eq!(tx.tx_queue_len(), 0);
    }

    #[test]
    #[ignore = "scripts/verify-usp.py supplies the TLC table"]
    fn tlc_congestion_loop() {
        super::replay::check("CongestionLoop", |[path, rate, pacing, cap, _]| {
            let pacer = Arc::new(MicrosecondPacer::new(4_000_000, 4_000));
            pacer.set_target_bps(rate * 1250);
            assert_eq!(pacer.target_bps(), pacing * 1000);
            let bytes = effective_max_quinn_buffered_bytes(64 * 1024, Some(&pacer));
            assert_eq!(bytes as u64, cap, "Quinn backlog {path}");
            assert!(cap * 8 <= 14 * pacing);
        });
    }

    #[test]
    fn dynamic_max_quinn_buffered_bytes_scales_with_live_pacer_bitrate() {
        let pacer = Arc::new(MicrosecondPacer::new(2_000_000, 4_000));
        // 2 Mbps => 2500 B / 10ms, clamped to 4 KiB floor so low WAN bitrate never queues 64 KiB.
        assert_eq!(
            effective_max_quinn_buffered_bytes(64 * 1024, Some(&pacer)),
            4 * 1024
        );
        // 16 Mbps => 20_000 B / 10ms.
        pacer.set_target_bps(16_000_000);
        assert_eq!(
            effective_max_quinn_buffered_bytes(64 * 1024, Some(&pacer)),
            20_000
        );
        // 80 Mbps => capped at configured 64 KiB ceiling.
        pacer.set_target_bps(80_000_000);
        assert_eq!(
            effective_max_quinn_buffered_bytes(64 * 1024, Some(&pacer)),
            64 * 1024
        );
        // Configured ceiling smaller than 4 KiB never panics.
        pacer.set_target_bps(2_000_000);
        assert_eq!(effective_max_quinn_buffered_bytes(2048, Some(&pacer)), 2048);
        // Unbounded (0) remains 0.
        assert_eq!(effective_max_quinn_buffered_bytes(0, Some(&pacer)), 0);
    }
}

#[cfg(test)]
#[path = "../../../formal/usp/replay.rs"]
mod replay;
