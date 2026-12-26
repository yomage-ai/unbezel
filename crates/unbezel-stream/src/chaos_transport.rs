//! Deterministic in-process packet impairment / chaos wrapper implementing
//! [`MediaDatagramTransport`] over any live transport (including real AES-128-GCM UDP).

use std::fmt;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use unbezel_stream_core::XorShift64Star;
use unbezel_stream_proto::{PacketType, decode_header};
use unbezel_stream_transport::{
    MediaDatagramTransport, PacketBuf, PacketPool, ReceivedPacket, TelemetrySnapshot,
    TransportError, TransportKind,
};

/// Deterministic packet-drop profile for [`ChaosTransport`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChaosDropConfig {
    /// Deterministic PRNG seed for reproducible packet drops.
    pub seed: u64,
    /// Independent random drop probability (`0.0..=1.0`) applied to media packets.
    pub random_loss_rate: f64,
    /// Drop a deterministic burst of `burst_drop_len` consecutive media packets every
    /// `burst_period_packets` packets (`0` disables periodic bursts).
    pub burst_period_packets: u64,
    /// Number of consecutive packets dropped per periodic burst.
    pub burst_drop_len: u64,
    /// If `true`, never drop `FeedbackAck` or `ControlSync` packets so control loops stay observable.
    pub protect_control: bool,
}

impl Default for ChaosDropConfig {
    fn default() -> Self {
        Self {
            seed: 0x5553_505F_4348_414F,
            random_loss_rate: 0.0,
            burst_period_packets: 0,
            burst_drop_len: 0,
            protect_control: true,
        }
    }
}

/// Snapshot of packets inspected, dropped, and forwarded by [`ChaosTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChaosTransportStats {
    /// Total outbound packets submitted to `send_packet`.
    pub total_submitted: u64,
    /// Total outbound packets intentionally dropped by the impairment policy.
    pub total_dropped: u64,
    /// Total outbound packets forwarded to the underlying encrypted transport.
    pub total_forwarded: u64,
}

#[derive(Debug)]
struct ChaosState {
    config: ChaosDropConfig,
    rng: XorShift64Star,
    media_counter: u64,
}

impl ChaosState {
    fn should_drop(&mut self, is_control: bool) -> bool {
        if is_control && self.config.protect_control {
            return false;
        }
        let idx = self.media_counter;
        self.media_counter = self.media_counter.wrapping_add(1);

        if self.config.burst_period_packets > 0 && self.config.burst_drop_len > 0 {
            let phase = idx % self.config.burst_period_packets;
            if phase > 0 && phase <= self.config.burst_drop_len {
                return true;
            }
        }
        self.config.random_loss_rate > 0.0 && self.rng.next_f64() < self.config.random_loss_rate
    }
}

/// Wraps any [`MediaDatagramTransport`] (such as live encrypted [`unbezel_stream_transport::UdpMediaTransport`])
/// and injects deterministic packet drops on the outbound media stream while preserving real AEAD
/// encryption, OS UDP sockets, sequence numbers, and bidirectional feedback.
pub struct ChaosTransport {
    inner: Arc<dyn MediaDatagramTransport>,
    state: Mutex<ChaosState>,
    submitted: AtomicU64,
    dropped: AtomicU64,
    forwarded: AtomicU64,
}

impl fmt::Debug for ChaosTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChaosTransport")
            .field("inner_kind", &self.inner.kind())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl ChaosTransport {
    /// Wraps `inner` with the given deterministic impairment configuration.
    pub fn new(inner: Arc<dyn MediaDatagramTransport>, config: ChaosDropConfig) -> Self {
        Self {
            inner,
            state: Mutex::new(ChaosState {
                rng: XorShift64Star::new(config.seed),
                config,
                media_counter: 0,
            }),
            submitted: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            forwarded: AtomicU64::new(0),
        }
    }

    /// Updates the impairment profile dynamically mid-stream (e.g. toggling loss on/off).
    pub fn set_config(&self, config: ChaosDropConfig) {
        if let Ok(mut guard) = self.state.lock() {
            guard.config = config;
        }
    }

    /// Returns cumulative packet drop/forward statistics.
    pub fn stats(&self) -> ChaosTransportStats {
        ChaosTransportStats {
            total_submitted: self.submitted.load(Ordering::Relaxed),
            total_dropped: self.dropped.load(Ordering::Relaxed),
            total_forwarded: self.forwarded.load(Ordering::Relaxed),
        }
    }
}

impl MediaDatagramTransport for ChaosTransport {
    fn kind(&self) -> TransportKind {
        self.inner.kind()
    }

    fn pool(&self) -> &PacketPool {
        self.inner.pool()
    }

    fn max_datagram_payload(&self) -> usize {
        self.inner.max_datagram_payload()
    }

    fn active_mtu(&self) -> usize {
        self.inner.active_mtu()
    }

    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        self.submitted.fetch_add(1, Ordering::Relaxed);
        let is_control = decode_header(packet.as_slice()).is_ok_and(|hdr| {
            matches!(
                hdr.packet_type,
                PacketType::FeedbackAck | PacketType::ControlSync
            )
        });
        let drop_it = self
            .state
            .lock()
            .is_ok_and(|mut st| st.should_drop(is_control));
        if drop_it {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            // Returning `Ok(())` drops `packet` back into the shared `PacketPool` seamlessly.
            return Ok(());
        }
        self.forwarded.fetch_add(1, Ordering::Relaxed);
        self.inner.send_packet(packet)
    }

    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.try_recv_packet()
    }

    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.recv_packet_timeout(timeout)
    }

    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        self.inner.try_recv_batch(out, max)
    }

    fn telemetry(&self) -> TelemetrySnapshot {
        self.inner.telemetry()
    }

    fn shutdown(&self) {
        self.inner.shutdown();
    }
}
