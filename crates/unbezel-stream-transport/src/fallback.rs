use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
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
    udp::{BoundedRing, ReceivedPacket, TelemetrySnapshot, TransportTelemetry, UdpMediaTransport},
};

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

/// Fallback [`MediaDatagramTransport`] running USP frames over RFC 9221 QUIC datagrams.
///
/// By default (`cipher: None`), relies on QUIC's native TLS 1.3 AEAD encryption (16-byte USP
/// header only, avoiding double encryption). Pass `Some(MediaCipher)` if end-to-end inner USP
/// AEAD authentication and anti-replay are also desired.
pub struct QuicDatagramFallback<B: QuicDatagramBackend> {
    backend: B,
    pool: PacketPool,
    cipher: Option<Mutex<MediaCipher>>,
    telemetry: Arc<TransportTelemetry>,
    closed: AtomicBool,
}

impl<B: QuicDatagramBackend> fmt::Debug for QuicDatagramFallback<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicDatagramFallback")
            .field("backend", &self.backend)
            .field("inner_cipher_enabled", &self.cipher.is_some())
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<B: QuicDatagramBackend> QuicDatagramFallback<B> {
    /// Wraps any [`QuicDatagramBackend`] with a pre-allocated [`PacketPool`] and optional
    /// inner [`MediaCipher`].
    pub fn new(backend: B, config: QuicDatagramConfig, cipher: Option<MediaCipher>) -> Self {
        Self {
            backend,
            pool: PacketPool::new(config.pool_capacity, config.pool_buf_size),
            cipher: cipher.map(Mutex::new),
            telemetry: Arc::new(TransportTelemetry::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// Borrows the underlying QUIC datagram backend.
    #[inline]
    pub const fn backend(&self) -> &B {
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

    fn send_packet(&self, mut packet: PacketBuf) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let plain_frame_len = packet.len();
        if plain_frame_len < USP_HEADER_LEN {
            return Err(TransportError::Crypto(CryptoError::PacketTooShort {
                actual: plain_frame_len,
                minimum: USP_HEADER_LEN,
            }));
        }
        let payload_len = plain_frame_len - USP_HEADER_LEN;

        let wire_len = if let Some(ref cipher_mutex) = self.cipher {
            let max_wire = self.backend.max_datagram_size();
            let needed = plain_frame_len + USP_AEAD_TAG_LEN;
            if needed > max_wire {
                return Err(TransportError::PacketTooLarge {
                    len: needed,
                    max: max_wire,
                });
            }
            let Ok(cipher) = cipher_mutex.lock() else {
                return Err(TransportError::Closed);
            };
            let sealed = cipher.seal_in_place(packet.as_full_mut(), payload_len)?;
            packet.set_len(sealed);
            sealed
        } else {
            let max_wire = self.backend.max_datagram_size();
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
            // Clear inner ENCRYPTED bit because QUIC TLS 1.3 provides wire encryption.
            packet.as_mut_slice()[1] &= !FLAG_ENCRYPTED;
            plain_frame_len
        };

        let bytes = Bytes::copy_from_slice(packet.as_slice());
        match self.backend.send_datagram(bytes) {
            Ok(()) => {
                self.telemetry.tx_packets.fetch_add(1, Ordering::Relaxed);
                self.telemetry
                    .tx_bytes
                    .fetch_add(wire_len as u64, Ordering::Relaxed);
                self.telemetry
                    .tx_plaintext_bytes
                    .fetch_add(payload_len as u64, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => {
                self.telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                Err(err)
            }
        }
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
        self.backend.close();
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
}
