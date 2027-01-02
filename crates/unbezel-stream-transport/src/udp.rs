use std::{
    collections::VecDeque,
    fmt,
    io::{self, IoSliceMut},
    net::{SocketAddr, UdpSocket},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use quinn::udp::{RecvMeta, Transmit, UdpSockRef, UdpSocketState};

use crate::{
    crypto::{
        MediaCipher, MediaRxCipher, MediaTxCipher, USP_CRYPTO_OVERHEAD, USP_HEADER_LEN, USP_VERSION,
    },
    error::{CryptoError, TransportError},
    mtu::{MtuConfig, MtuDiscovery},
    pool::{LAN_JUMBO_MTU_BYTES, PacketBuf, PacketPool},
    recv_wait::wait_readable,
};

/// Preferred OS UDP `SO_SNDBUF` / `SO_RCVBUF` sizes (cascading fallback mirroring `unbezel-transport/src/quic.rs`).
pub const UDP_SOCKET_BUFFER_TARGETS: [usize; 5] = [
    7 * 1024 * 1024,
    6 * 1024 * 1024,
    4 * 1024 * 1024,
    2 * 1024 * 1024,
    1024 * 1024,
];

/// Maximum number of UDP datagrams drained per RX thread wake cycle.
pub const RX_BURST_MAX: usize = 64;

/// Maximum number of packets popped per TX thread wake cycle.
const TX_BATCH_MAX: usize = 64;

/// Maximum coalesced payload per GSO transmit (stays under the 64 KiB IPv4/IPv6 UDP cap).
const MAX_GSO_PAYLOAD_BYTES: usize = 60 * 1024;

/// Maximum GSO probe attempts before permanently disabling GSO for the session.
const GSO_MAX_PROBE_ATTEMPTS: u8 = 2;

/// Maximum segments permitted in a single GSO probe batch (`2..=4` segments).
pub const GSO_PROBE_MAX_SEGMENTS: usize = 4;

/// Cooldown between failed GSO probe attempts (tolerates a single random packet drop).
pub const GSO_PROBE_RETRY_COOLDOWN: Duration = Duration::from_millis(250);

/// Active-feedback timeout: if receiver SACKs keep arriving without confirming the in-flight
/// probe after this duration, fail the probe attempt.
const GSO_PROBE_ACTIVE_TIMEOUT: Duration = Duration::from_millis(500);

/// Stale-probe timeout checked on the TX thread if no SACK feedback ever arrives, ensuring
/// an unconfirmed probe cannot remain stuck indefinitely.
const GSO_PROBE_STALE_TIMEOUT: Duration = Duration::from_secs(2);

/// Minimum number of later packets acknowledged past `max_probe_seq` without confirming the
/// probe before declaring the probe attempt silently blackholed.
const GSO_PROBE_BLACKHOLE_ADVANCE: i16 = 8;

/// Dedicated per-slot RX scratch buffer size (64 KiB) independent of [`PacketPool`],
/// preventing truncation of full IPv4/IPv6 datagrams and Linux/Windows GRO/URO aggregates.
const RX_GRO_BUFFER_BYTES: usize = 65_536;

/// Number of microsecond RTT samples retained in the fixed-size ring buffer.
const RTT_RING_CAPACITY: usize = 1024;

/// Spin threshold for microsecond pacing (sleep above this, spin below for ~1us accuracy).
const PACE_SPIN_THRESHOLD: Duration = Duration::from_micros(500);

/// Negotiated OS UDP socket buffer parameters reported by [`bind_tuned_udp_socket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketBufferReport {
    /// Actual negotiated kernel `SO_RCVBUF` size in bytes (if queryable).
    pub recv_bytes: Option<usize>,
    /// Actual negotiated kernel `SO_SNDBUF` size in bytes (if queryable).
    pub send_bytes: Option<usize>,
    /// Whether the OS socket allows IP-layer fragmentation (`false` when DF/PMTUD probe is active).
    pub may_fragment: bool,
}

/// Binds a `std::net::UdpSocket` and aggressively tunes `SO_RCVBUF` / `SO_SNDBUF`
/// (cascading `7 MiB -> 6 MiB -> 4 MiB -> 2 MiB -> 1 MiB`) and Don't-Fragment flags
/// via `quinn::udp::UdpSocketState` (100% safe Rust, zero `unsafe`).
pub fn bind_tuned_udp_socket(
    addr: SocketAddr,
) -> Result<(UdpSocket, Option<UdpSocketState>, SocketBufferReport), TransportError> {
    let socket = UdpSocket::bind(addr)?;
    let mut report = SocketBufferReport {
        recv_bytes: None,
        send_bytes: None,
        may_fragment: true,
    };

    let state = UdpSocketState::new(UdpSockRef::from(&socket)).ok();
    if let Some(ref st) = state {
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if st
                .set_recv_buffer_size(UdpSockRef::from(&socket), target)
                .is_ok()
            {
                break;
            }
        }
        for target in UDP_SOCKET_BUFFER_TARGETS {
            if st
                .set_send_buffer_size(UdpSockRef::from(&socket), target)
                .is_ok()
            {
                break;
            }
        }
        report.recv_bytes = st.recv_buffer_size(UdpSockRef::from(&socket)).ok();
        report.send_bytes = st.send_buffer_size(UdpSockRef::from(&socket)).ok();
        report.may_fragment = st.may_fragment();
    }

    Ok((socket, state, report))
}

/// Thread wake/polling strategy for dedicated OS UDP media threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollMode {
    /// Non-blocking socket with brief active spin + yield before idle sleep.
    ///
    /// Delivers the lowest possible wire RTT (tens of microseconds) while dropping to near-0%
    /// CPU when the media stream goes idle.
    SpinYield {
        /// Number of `spin_loop` iterations before yielding while waiting for the next packet.
        spin_iters: u32,
        /// Number of `thread::yield_now` iterations before sleeping on idle.
        yield_iters: u32,
        /// Brief sleep interval once the link is idle.
        idle_sleep: Duration,
    },
    /// Blocking kernel socket wait with periodic timeout for clean shutdown, followed by
    /// non-blocking burst draining up to `max_rx_burst` packets per wake.
    Blocking {
        /// Socket read timeout controlling maximum shutdown wake delay.
        poll_timeout: Duration,
    },
}

impl Default for PollMode {
    fn default() -> Self {
        Self::SpinYield {
            spin_iters: 256,
            yield_iters: 16,
            idle_sleep: Duration::from_micros(250),
        }
    }
}

/// Pluggable microsecond transmit pacing hook invoked on the dedicated TX OS thread.
pub trait PacerHook: Send + Sync + fmt::Debug {
    /// Computes how long the TX thread should wait before sending a datagram of `wire_bytes`
    /// and commits the packet's departure reservation to the pacer schedule.
    /// Returning [`Duration::ZERO`] transmits immediately.
    fn pace_delay(&self, wire_bytes: usize, now: Instant) -> Duration;

    /// Optionally peeks the wait before the next departure slot is ready **without**
    /// advancing the pacer schedule.
    ///
    /// Pacers that mutate internal departure timestamps in [`Self::pace_delay`] (such as
    /// [`MicrosecondPacer`]) should implement this so a lower-priority packet waiting for
    /// its slot does not prematurely consume a reservation needed by a preempting
    /// higher-priority packet. Returning `None` falls back to [`Self::pace_delay`].
    #[inline]
    fn peek_delay(&self, _wire_bytes: usize, _now: Instant) -> Option<Duration> {
        None
    }
}

/// Outbound transmission priority tier for USP media/control packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum TxPriority {
    /// Latency-critical control, feedback, cursor, and audio packets (`Pacer Bypass`).
    Urgent = 0,
    /// Interactive desktop scroll (`BlitOp`) and compact `DamageTile` updates.
    Interactive = 1,
    /// Bulk media frames (`VideoSlice`, `FecParity`, large `DamageTile` batches).
    Bulk = 2,
}

/// Plaintext byte threshold below which a `DamageTile` packet is prioritized as [`TxPriority::Interactive`].
const INTERACTIVE_TILE_MAX_PLAINTEXT_BYTES: usize = 1200;

/// Classifies a plaintext USP packet (`[16B header | payload]`) into a 3-tier [`TxPriority`].
///
/// - `Urgent`: `CursorShape` (4), `AudioFrame` (5), `FeedbackAck` (6), `ControlSync` (7).
/// - `Interactive`: `BlitOp` (2) and single-packet uncoded `DamageTile` (3, `data_k <= 1 && parity_m == 0`).
/// - `Bulk`: `VideoSlice` (0), `FecParity` (1), and multi-packet `DamageTile` blocks (so all symbols
///   of a multi-packet FEC block share one FIFO queue and full bulk capacity).
#[inline]
pub fn classify_usp_packet_priority(packet_bytes: &[u8]) -> TxPriority {
    let Some(&first) = packet_bytes.first() else {
        return TxPriority::Bulk;
    };
    match first & 0x0F {
        // CursorShape (4), AudioFrame (5), FeedbackAck (6), ControlSync (7)
        4..=7 => TxPriority::Urgent,
        // BlitOp (2) — always precedes DamageTile patches for the same desktop frame
        2 => TxPriority::Interactive,
        // Single-packet uncoded DamageTile (header byte 10 = data_k, byte 11 = parity_m)
        3 if packet_bytes.len() >= USP_HEADER_LEN
            && packet_bytes[10] <= 1
            && packet_bytes[11] == 0
            && packet_bytes.len() <= INTERACTIVE_TILE_MAX_PLAINTEXT_BYTES + USP_HEADER_LEN =>
        {
            TxPriority::Interactive
        }
        _ => TxPriority::Bulk,
    }
}

/// Returns `true` if the plaintext USP packet should bypass the transmit pacer.
///
/// Urgent packets (`CursorShape`, `AudioFrame`, `FeedbackAck`, `ControlSync`) and tiny
/// `BlitOp` scroll moves bypass pacing so interactive responsiveness and audio playout
/// never stall behind video IDR bursts.
#[inline]
pub fn usp_packet_bypasses_pacer(packet_bytes: &[u8]) -> bool {
    let Some(&first) = packet_bytes.first() else {
        return false;
    };
    matches!(first & 0x0F, 2 | 4 | 5 | 6 | 7)
}

const TX_WAIT_RING_SIZE: usize = 4096;
const TX_WAIT_RING_MASK: usize = TX_WAIT_RING_SIZE - 1;
const TX_WAIT_VALID_BIT: u64 = 1u64 << 47;
const TX_WAIT_VAL_MASK: u64 = (1u64 << 47) - 1;

/// Maximum 16-bit sequence lead a higher-priority packet may jump ahead of an older queued
/// packet on the same `stream_id` when inner USP `MediaCipher` 64-packet `ReplayWindow` is
/// active (leaves an 8-packet margin for network reordering so overtaken bulk packets are never
/// rejected as `ReplayDetected`).
const ENCRYPTED_PREEMPT_MAX_SEQ_SPAN: i32 = 56;

#[inline]
fn extract_usp_stream_and_seq(packet_bytes: &[u8]) -> Option<(u8, u16)> {
    if packet_bytes.len() < USP_HEADER_LEN || (packet_bytes[0] >> 4) != crate::crypto::USP_VERSION {
        return None;
    }
    let stream_id = packet_bytes[2] >> 4;
    let seq = u16::from_le_bytes([packet_bytes[4], packet_bytes[5]]);
    Some((stream_id, seq))
}

#[inline]
fn would_exceed_replay_window(candidate: &[u8], older: &[u8]) -> bool {
    let (Some((c_sid, c_seq)), Some((o_sid, o_seq))) = (
        extract_usp_stream_and_seq(candidate),
        extract_usp_stream_and_seq(older),
    ) else {
        return false;
    };
    c_sid == o_sid
        && i32::from(c_seq.wrapping_sub(o_seq).cast_signed()) >= ENCRYPTED_PREEMPT_MAX_SEQ_SPAN
}

#[cfg(test)]
impl TxQueuedPacket for u32 {
    #[inline]
    fn usp_packet_bytes(&self) -> &[u8] {
        &[]
    }
}

pub(crate) trait TxQueuedPacket {
    fn usp_packet_bytes(&self) -> &[u8];
}

impl TxQueuedPacket for PacketBuf {
    #[inline]
    fn usp_packet_bytes(&self) -> &[u8] {
        self.as_slice()
    }
}

impl TxQueuedPacket for TxJob {
    #[inline]
    fn usp_packet_bytes(&self) -> &[u8] {
        self.buf.as_slice()
    }
}

#[inline]
fn extract_usp_packet_seq(packet_bytes: &[u8]) -> Option<u16> {
    extract_usp_stream_and_seq(packet_bytes).map(|(_, seq)| seq)
}

/// Lock-free, zero-allocation hot-path ring tracking per-packet transport TX queueing / pacing
/// wait time (`depart_ts - enqueue_ts` in microseconds) indexed by 16-bit USP `packet_seq`.
///
/// Sized to `4096` entries (covering `2048`-packet production QUIC queues plus feedback flight)
/// and pre-allocated once on transport construction so steady-state sends allocate 0 bytes.
#[derive(Debug)]
pub(crate) struct TxQueueWaitRing {
    epoch: Instant,
    enqueued: Box<[AtomicU64]>,
    waited: Box<[AtomicU64]>,
}

impl TxQueueWaitRing {
    pub(crate) fn new() -> Self {
        let mut enqueued = Vec::with_capacity(TX_WAIT_RING_SIZE);
        let mut waited = Vec::with_capacity(TX_WAIT_RING_SIZE);
        for _ in 0..TX_WAIT_RING_SIZE {
            enqueued.push(AtomicU64::new(0));
            waited.push(AtomicU64::new(0));
        }
        Self {
            epoch: Instant::now(),
            enqueued: enqueued.into_boxed_slice(),
            waited: waited.into_boxed_slice(),
        }
    }

    #[inline]
    pub(crate) fn record_enqueue(&self, packet_bytes: &[u8]) {
        let Some(seq) = extract_usp_packet_seq(packet_bytes) else {
            return;
        };
        let now_us = (self.epoch.elapsed().as_micros() as u64) & TX_WAIT_VAL_MASK;
        let packed = (u64::from(seq) << 48) | TX_WAIT_VALID_BIT | now_us;
        self.enqueued[usize::from(seq) & TX_WAIT_RING_MASK].store(packed, Ordering::Release);
    }

    #[inline]
    pub(crate) fn record_depart(&self, packet_bytes: &[u8]) {
        let Some(seq) = extract_usp_packet_seq(packet_bytes) else {
            return;
        };
        let idx = usize::from(seq) & TX_WAIT_RING_MASK;
        let raw = self.enqueued[idx].load(Ordering::Acquire);
        if (raw & TX_WAIT_VALID_BIT) == 0 || ((raw >> 48) as u16) != seq {
            return;
        }
        let enq_us = raw & TX_WAIT_VAL_MASK;
        let now_us = (self.epoch.elapsed().as_micros() as u64) & TX_WAIT_VAL_MASK;
        let wait_us = now_us.saturating_sub(enq_us).min(u64::from(u32::MAX));
        let packed = (u64::from(seq) << 48) | TX_WAIT_VALID_BIT | wait_us;
        self.waited[idx].store(packed, Ordering::Release);
    }

    #[inline]
    pub(crate) fn lookup_wait_us(&self, packet_seq: u16) -> Option<u32> {
        let raw = self.waited[usize::from(packet_seq) & TX_WAIT_RING_MASK].load(Ordering::Acquire);
        if (raw & TX_WAIT_VALID_BIT) == 0 || ((raw >> 48) as u16) != packet_seq {
            return None;
        }
        Some((raw & TX_WAIT_VAL_MASK).min(u64::from(u32::MAX)) as u32)
    }
}

/// Zero-overhead no-op pacer transmitting immediately.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPacer;

impl PacerHook for NoopPacer {
    #[inline]
    fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
        Duration::ZERO
    }

    #[inline]
    fn peek_delay(&self, _wire_bytes: usize, _now: Instant) -> Option<Duration> {
        Some(Duration::ZERO)
    }
}

/// Lock-free, zero-allocation microsecond departure-time pacer suitable for live bitrate control.
#[derive(Debug)]
pub struct MicrosecondPacer {
    epoch: Instant,
    target_bps: AtomicU64,
    max_burst_ns: AtomicU64,
    next_departure_ns: AtomicU64,
}

impl MicrosecondPacer {
    /// Creates a pacer targeting `target_bps` bits/sec (`0` = unlimited) with a burst allowance
    /// of `max_burst_us` microseconds.
    pub fn new(target_bps: u64, max_burst_us: u64) -> Self {
        Self {
            epoch: Instant::now(),
            target_bps: AtomicU64::new(target_bps),
            max_burst_ns: AtomicU64::new(max_burst_us.saturating_mul(1_000)),
            next_departure_ns: AtomicU64::new(0),
        }
    }

    /// Updates the target pacing bitrate in bits/sec atomically from any thread (`0` = unlimited).
    #[inline]
    pub fn set_target_bps(&self, bps: u64) {
        self.target_bps.store(bps, Ordering::Relaxed);
    }

    /// Returns the currently configured target bitrate in bits/sec.
    #[inline]
    pub fn target_bps(&self) -> u64 {
        self.target_bps.load(Ordering::Relaxed)
    }

    /// Updates the burst credit window in microseconds.
    #[inline]
    pub fn set_max_burst_us(&self, max_burst_us: u64) {
        self.max_burst_ns
            .store(max_burst_us.saturating_mul(1_000), Ordering::Relaxed);
    }
}

impl PacerHook for MicrosecondPacer {
    #[inline]
    fn peek_delay(&self, _wire_bytes: usize, now: Instant) -> Option<Duration> {
        let bps = self.target_bps.load(Ordering::Relaxed);
        if bps == 0 {
            return Some(Duration::ZERO);
        }
        let now_ns = now
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        let burst_ns = self.max_burst_ns.load(Ordering::Relaxed);
        let floor_ns = now_ns.saturating_sub(burst_ns);
        let prev = self.next_departure_ns.load(Ordering::Relaxed);
        let scheduled = prev.max(floor_ns);
        Some(Duration::from_nanos(scheduled.saturating_sub(now_ns)))
    }

    #[inline]
    fn pace_delay(&self, wire_bytes: usize, now: Instant) -> Duration {
        let bps = self.target_bps.load(Ordering::Relaxed);
        if bps == 0 {
            return Duration::ZERO;
        }
        let now_ns = now
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        // Duration in ns for `wire_bytes` at `bps`: (wire_bytes * 8 * 1e9) / bps.
        let pkt_ns = ((wire_bytes as u128).saturating_mul(8_000_000_000) / u128::from(bps))
            .min(u128::from(u64::MAX)) as u64;
        let burst_ns = self.max_burst_ns.load(Ordering::Relaxed);
        let floor_ns = now_ns.saturating_sub(burst_ns);

        loop {
            let prev = self.next_departure_ns.load(Ordering::Relaxed);
            let scheduled = prev.max(floor_ns);
            let next = scheduled.saturating_add(pkt_ns);
            if self
                .next_departure_ns
                .compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Duration::from_nanos(scheduled.saturating_sub(now_ns));
            }
        }
    }
}

/// Summary of wire round-trip time percentiles in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RttStats {
    /// Number of samples currently in the sliding window (`0..=1024`).
    pub sample_count: usize,
    /// Minimum observed RTT in microseconds.
    pub min_us: u32,
    /// Median (p50) RTT in microseconds.
    pub p50_us: u32,
    /// 99th-percentile (p99) RTT in microseconds.
    pub p99_us: u32,
    /// Maximum observed RTT in microseconds.
    pub max_us: u32,
}

#[derive(Debug)]
struct RttRing {
    samples: [u32; RTT_RING_CAPACITY],
    cursor: usize,
    count: usize,
}

impl Default for RttRing {
    fn default() -> Self {
        Self {
            samples: [0u32; RTT_RING_CAPACITY],
            cursor: 0,
            count: 0,
        }
    }
}

/// Fixed-capacity, zero-allocation sliding RTT percentile tracker (p50 / p99).
#[derive(Debug, Default)]
pub struct RttTracker {
    ring: Mutex<RttRing>,
}

impl RttTracker {
    /// Creates an empty RTT tracker.
    pub fn new() -> Self {
        let tracker = Self::default();
        // Prime OS mutex storage eagerly so steady-state `record_us` performs zero allocations on macOS.
        drop(tracker.ring.lock());
        tracker
    }

    /// Records a single wire RTT sample in microseconds with zero heap allocations.
    #[inline]
    pub fn record_us(&self, rtt_us: u32) {
        if let Ok(mut guard) = self.ring.lock() {
            let idx = guard.cursor;
            guard.samples[idx] = rtt_us;
            guard.cursor = (idx + 1) % RTT_RING_CAPACITY;
            if guard.count < RTT_RING_CAPACITY {
                guard.count += 1;
            }
        }
    }

    /// Records a `Duration` RTT sample clamped to `u32::MAX` microseconds.
    #[inline]
    pub fn record(&self, rtt: Duration) {
        let us = rtt.as_micros().min(u128::from(u32::MAX)) as u32;
        self.record_us(us);
    }

    /// Computes exact min/p50/p99/max over the sliding window on the stack (zero heap allocations).
    pub fn stats(&self) -> RttStats {
        let mut scratch = [0u32; RTT_RING_CAPACITY];
        let count = {
            let Ok(guard) = self.ring.lock() else {
                return RttStats::default();
            };
            let n = guard.count;
            if n == 0 {
                return RttStats::default();
            }
            scratch[..n].copy_from_slice(&guard.samples[..n]);
            n
        };
        let active = &mut scratch[..count];
        active.sort_unstable();
        let p50_idx = (count - 1) * 50 / 100;
        let p99_idx = (count - 1) * 99 / 100;
        RttStats {
            sample_count: count,
            min_us: active[0],
            p50_us: active[p50_idx],
            p99_us: active[p99_idx],
            max_us: active[count - 1],
        }
    }
}

/// Point-in-time snapshot of transport telemetry counters and wire RTT percentiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TelemetrySnapshot {
    /// Total packets transmitted onto the wire.
    pub tx_packets: u64,
    /// Total wire bytes transmitted (including 16B header + 16B AEAD tag).
    pub tx_bytes: u64,
    /// Total plaintext payload bytes transmitted.
    pub tx_plaintext_bytes: u64,
    /// Total outbound socket errors encountered.
    pub tx_errors: u64,
    /// Total outbound packets dropped due to TX queue saturation.
    pub tx_queue_drops: u64,
    /// Total authenticated packets received and delivered.
    pub rx_packets: u64,
    /// Total wire bytes received for valid packets.
    pub rx_bytes: u64,
    /// Total decrypted plaintext payload bytes delivered.
    pub rx_plaintext_bytes: u64,
    /// Total inbound packets rejected due to AEAD authentication / framing failure.
    pub rx_decrypt_failures: u64,
    /// Total inbound packets rejected by the per-stream 64-bit anti-replay window.
    pub rx_replay_drops: u64,
    /// Total inbound packets dropped because the RX delivery ring or pool was full.
    pub rx_queue_drops: u64,
    /// Total non-empty RX drain wake cycles.
    pub rx_batches: u64,
    /// Largest single RX burst drained in one wake cycle.
    pub rx_max_batch_size: u64,
    /// Wire round-trip time percentile statistics.
    pub rtt: RttStats,
}

/// Lock-free atomic telemetry counters shared across TX/RX threads and observers.
#[derive(Debug, Default)]
pub struct TransportTelemetry {
    pub(crate) tx_packets: AtomicU64,
    pub(crate) tx_bytes: AtomicU64,
    pub(crate) tx_plaintext_bytes: AtomicU64,
    pub(crate) tx_errors: AtomicU64,
    pub(crate) tx_queue_drops: AtomicU64,
    pub(crate) rx_packets: AtomicU64,
    pub(crate) rx_bytes: AtomicU64,
    pub(crate) rx_plaintext_bytes: AtomicU64,
    pub(crate) rx_decrypt_failures: AtomicU64,
    pub(crate) rx_replay_drops: AtomicU64,
    pub(crate) rx_queue_drops: AtomicU64,
    pub(crate) rx_batches: AtomicU64,
    pub(crate) rx_max_batch_size: AtomicU64,
    pub(crate) rtt: RttTracker,
}

impl TransportTelemetry {
    /// Creates zeroed telemetry counters with eagerly primed internal synchronization.
    pub fn new() -> Self {
        Self {
            rtt: RttTracker::new(),
            ..Self::default()
        }
    }

    /// Records a measured wire RTT sample in microseconds.
    #[inline]
    pub fn record_rtt_us(&self, rtt_us: u32) {
        self.rtt.record_us(rtt_us);
    }

    /// Records a measured wire RTT `Duration`.
    #[inline]
    pub fn record_rtt(&self, rtt: Duration) {
        self.rtt.record(rtt);
    }

    /// Returns a consistent snapshot of all counters and wire RTT percentiles.
    pub fn snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            tx_packets: self.tx_packets.load(Ordering::Relaxed),
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            tx_plaintext_bytes: self.tx_plaintext_bytes.load(Ordering::Relaxed),
            tx_errors: self.tx_errors.load(Ordering::Relaxed),
            tx_queue_drops: self.tx_queue_drops.load(Ordering::Relaxed),
            rx_packets: self.rx_packets.load(Ordering::Relaxed),
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            rx_plaintext_bytes: self.rx_plaintext_bytes.load(Ordering::Relaxed),
            rx_decrypt_failures: self.rx_decrypt_failures.load(Ordering::Relaxed),
            rx_replay_drops: self.rx_replay_drops.load(Ordering::Relaxed),
            rx_queue_drops: self.rx_queue_drops.load(Ordering::Relaxed),
            rx_batches: self.rx_batches.load(Ordering::Relaxed),
            rx_max_batch_size: self.rx_max_batch_size.load(Ordering::Relaxed),
            rtt: self.rtt.stats(),
        }
    }
}

/// Decrypted inbound USP packet delivered from the transport plane.
///
/// `buf.as_slice()` contains `[16-byte USP header | decrypted plaintext payload]`
/// (the 16-byte AEAD tag has been verified and stripped by updating `buf.len()`).
#[derive(Debug)]
pub struct ReceivedPacket {
    /// Reusable pooled buffer containing `[header (16B) | plaintext payload]`.
    pub buf: PacketBuf,
    /// Remote peer socket address that sent the datagram.
    pub from: SocketAddr,
    /// Monotonic local receive timestamp captured immediately after socket drain.
    pub recv_at: Instant,
}

impl ReceivedPacket {
    /// Returns the leading 16-byte USP wire header slice.
    #[inline]
    pub fn header_bytes(&self) -> &[u8] {
        let slice = self.buf.as_slice();
        &slice[..USP_HEADER_LEN.min(slice.len())]
    }

    /// Returns the decrypted plaintext payload slice (`&buf[16..]`).
    #[inline]
    pub fn payload(&self) -> &[u8] {
        let slice = self.buf.as_slice();
        if slice.len() > USP_HEADER_LEN {
            &slice[USP_HEADER_LEN..]
        } else {
            &[]
        }
    }
}

/// Pre-allocated bounded thread-safe queue with zero steady-state allocations and batch drain.
#[derive(Debug)]
pub(crate) struct BoundedRing<T> {
    inner: Mutex<RingState<T>>,
    not_empty: Condvar,
    len_hint: AtomicUsize,
    closed: AtomicBool,
}

#[derive(Debug)]
struct RingState<T> {
    buf: VecDeque<T>,
    capacity: usize,
    waiters: usize,
}

impl<T> BoundedRing<T> {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let inner = Mutex::new(RingState {
            buf: VecDeque::with_capacity(capacity),
            capacity,
            waiters: 0,
        });
        drop(inner.lock());
        Self {
            inner,
            not_empty: Condvar::new(),
            len_hint: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }

    #[inline]
    pub(crate) fn try_push(&self, item: T) -> Result<(), T> {
        if self.closed.load(Ordering::Acquire) {
            return Err(item);
        }
        let Ok(mut guard) = self.inner.lock() else {
            return Err(item);
        };
        if guard.buf.len() >= guard.capacity {
            return Err(item);
        }
        guard.buf.push_back(item);
        self.len_hint.store(guard.buf.len(), Ordering::Release);
        let wake = guard.waiters > 0;
        drop(guard);
        if wake {
            self.not_empty.notify_one();
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn try_push_batch(&self, items: &mut Vec<T>) -> usize {
        if items.is_empty() || self.closed.load(Ordering::Acquire) {
            let dropped = items.len();
            items.clear();
            return dropped;
        }
        let Ok(mut guard) = self.inner.lock() else {
            let dropped = items.len();
            items.clear();
            return dropped;
        };
        let mut dropped = 0usize;
        for item in items.drain(..) {
            if guard.buf.len() < guard.capacity {
                guard.buf.push_back(item);
            } else {
                dropped += 1;
            }
        }
        self.len_hint.store(guard.buf.len(), Ordering::Release);
        let wake = guard.waiters > 0;
        drop(guard);
        if wake {
            self.not_empty.notify_one();
        }
        dropped
    }

    #[inline]
    pub(crate) fn try_pop(&self) -> Option<T> {
        if self.len_hint.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let item = guard.buf.pop_front();
        self.len_hint.store(guard.buf.len(), Ordering::Release);
        item
    }

    #[inline]
    pub(crate) fn try_pop_batch(&self, out: &mut Vec<T>, max: usize) -> usize {
        if max == 0 || self.len_hint.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        let mut popped = 0;
        while popped < max {
            let Some(item) = guard.buf.pop_front() else {
                break;
            };
            out.push(item);
            popped += 1;
        }
        self.len_hint.store(guard.buf.len(), Ordering::Release);
        popped
    }

    pub(crate) fn pop_timeout(&self, timeout: Duration) -> Option<T> {
        if let Some(item) = self.try_pop() {
            return Some(item);
        }
        if timeout.is_zero() || self.closed.load(Ordering::Acquire) {
            return None;
        }
        let deadline = Instant::now() + timeout;
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        guard.waiters += 1;
        loop {
            if let Some(item) = guard.buf.pop_front() {
                guard.waiters -= 1;
                self.len_hint.store(guard.buf.len(), Ordering::Release);
                return Some(item);
            }
            if self.closed.load(Ordering::Acquire) {
                guard.waiters -= 1;
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                guard.waiters -= 1;
                return None;
            }
            let Ok((next_guard, wait_res)) = self.not_empty.wait_timeout(guard, remaining) else {
                return None;
            };
            guard = next_guard;
            if wait_res.timed_out() && guard.buf.is_empty() {
                guard.waiters -= 1;
                return None;
            }
        }
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(_guard) = self.inner.lock() {
            self.not_empty.notify_all();
        }
    }

    #[inline]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

/// Pre-allocated 3-tier priority transmit queue (`Urgent > Interactive > Bulk`) with
/// dedicated urgent/interactive capacity, zero steady-state heap allocations, and
/// higher-priority-preemptible pacing waits.
#[derive(Debug)]
pub(crate) struct PriorityTxQueue<T> {
    inner: Mutex<PriorityTxState<T>>,
    not_empty: Condvar,
    total_len_hint: AtomicUsize,
    urgent_len_hint: AtomicUsize,
    interactive_len_hint: AtomicUsize,
    bulk_capacity: usize,
    enforce_replay_span: bool,
    closed: AtomicBool,
}

#[derive(Debug)]
struct PriorityTxState<T> {
    urgent: VecDeque<T>,
    interactive: VecDeque<T>,
    bulk: VecDeque<T>,
    urgent_cap: usize,
    interactive_cap: usize,
    bulk_cap: usize,
    waiters: usize,
}

impl<T: TxQueuedPacket> PriorityTxQueue<T> {
    #[cfg(test)]
    pub(crate) fn with_capacity(bulk_capacity: usize) -> Self {
        Self::with_caps(bulk_capacity.max(16), false)
    }

    pub(crate) fn with_capacity_replay_guarded(bulk_capacity: usize) -> Self {
        Self::with_caps(bulk_capacity.max(16), true)
    }

    pub(crate) fn with_exact_capacity(bulk_capacity: usize) -> Self {
        Self::with_caps(bulk_capacity.max(1), false)
    }

    pub(crate) fn with_exact_capacity_replay_guarded(bulk_capacity: usize) -> Self {
        Self::with_caps(bulk_capacity.max(1), true)
    }

    fn with_caps(bulk_cap: usize, enforce_replay_span: bool) -> Self {
        let urgent_cap = (bulk_cap / 2).clamp(64, 512);
        let interactive_cap = (bulk_cap / 2).clamp(64, 512);
        let inner = Mutex::new(PriorityTxState {
            urgent: VecDeque::with_capacity(urgent_cap),
            interactive: VecDeque::with_capacity(interactive_cap),
            bulk: VecDeque::with_capacity(bulk_cap),
            urgent_cap,
            interactive_cap,
            bulk_cap,
            waiters: 0,
        });
        // Eagerly prime OS mutex so steady-state hot path never lazily allocates on macOS.
        drop(inner.lock());
        Self {
            inner,
            not_empty: Condvar::new(),
            total_len_hint: AtomicUsize::new(0),
            urgent_len_hint: AtomicUsize::new(0),
            interactive_len_hint: AtomicUsize::new(0),
            bulk_capacity: bulk_cap,
            enforce_replay_span,
            closed: AtomicBool::new(false),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.total_len_hint.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) const fn capacity(&self) -> usize {
        self.bulk_capacity
    }

    #[inline]
    pub(crate) fn try_push(&self, priority: TxPriority, item: T) -> Result<(), T> {
        if self.closed.load(Ordering::Acquire) {
            return Err(item);
        }
        let Ok(mut guard) = self.inner.lock() else {
            return Err(item);
        };
        let state = &mut *guard;
        let (queue, cap) = match priority {
            TxPriority::Urgent => (&mut state.urgent, state.urgent_cap),
            TxPriority::Interactive => (&mut state.interactive, state.interactive_cap),
            TxPriority::Bulk => (&mut state.bulk, state.bulk_cap),
        };
        if queue.len() >= cap {
            return Err(item);
        }
        queue.push_back(item);
        self.sync_hints(&guard);
        let wake = guard.waiters > 0;
        drop(guard);
        if wake {
            self.not_empty.notify_one();
        }
        Ok(())
    }

    #[inline]
    fn select_highest_priority_locked(&self, state: &PriorityTxState<T>) -> Option<TxPriority> {
        if let Some(u) = state.urgent.front() {
            let blocked_by_inter = self.enforce_replay_span
                && state.interactive.front().is_some_and(|i| {
                    would_exceed_replay_window(u.usp_packet_bytes(), i.usp_packet_bytes())
                });
            let blocked_by_bulk = self.enforce_replay_span
                && state.bulk.front().is_some_and(|b| {
                    would_exceed_replay_window(u.usp_packet_bytes(), b.usp_packet_bytes())
                });
            if !blocked_by_inter && !blocked_by_bulk {
                return Some(TxPriority::Urgent);
            }
        }
        if let Some(i) = state.interactive.front() {
            let blocked_by_bulk = self.enforce_replay_span
                && state.bulk.front().is_some_and(|b| {
                    would_exceed_replay_window(i.usp_packet_bytes(), b.usp_packet_bytes())
                });
            if !blocked_by_bulk {
                return Some(TxPriority::Interactive);
            }
        }
        if !state.bulk.is_empty() {
            return Some(TxPriority::Bulk);
        }
        if !state.interactive.is_empty() {
            return Some(TxPriority::Interactive);
        }
        if !state.urgent.is_empty() {
            return Some(TxPriority::Urgent);
        }
        None
    }

    #[inline]
    fn pop_highest_locked(&self, state: &mut PriorityTxState<T>) -> Option<T> {
        match self.select_highest_priority_locked(state)? {
            TxPriority::Urgent => state.urgent.pop_front(),
            TxPriority::Interactive => state.interactive.pop_front(),
            TxPriority::Bulk => state.bulk.pop_front(),
        }
    }

    #[inline]
    fn pop_higher_priority_locked(
        &self,
        state: &mut PriorityTxState<T>,
        waiting_priority: TxPriority,
        waiting_bytes: Option<&[u8]>,
    ) -> Option<T> {
        if waiting_priority == TxPriority::Urgent {
            return None;
        }
        if let Some(u) = state.urgent.front() {
            let blocked_by_waiting = self.enforce_replay_span
                && waiting_bytes
                    .is_some_and(|w| would_exceed_replay_window(u.usp_packet_bytes(), w));
            let blocked_by_inter = self.enforce_replay_span
                && state.interactive.front().is_some_and(|i| {
                    would_exceed_replay_window(u.usp_packet_bytes(), i.usp_packet_bytes())
                });
            let blocked_by_bulk = self.enforce_replay_span
                && state.bulk.front().is_some_and(|b| {
                    would_exceed_replay_window(u.usp_packet_bytes(), b.usp_packet_bytes())
                });
            if !blocked_by_waiting && !blocked_by_inter && !blocked_by_bulk {
                return state.urgent.pop_front();
            }
        }
        if waiting_priority == TxPriority::Bulk
            && let Some(i) = state.interactive.front()
        {
            let blocked_by_waiting = self.enforce_replay_span
                && waiting_bytes
                    .is_some_and(|w| would_exceed_replay_window(i.usp_packet_bytes(), w));
            let blocked_by_bulk = self.enforce_replay_span
                && state.bulk.front().is_some_and(|b| {
                    would_exceed_replay_window(i.usp_packet_bytes(), b.usp_packet_bytes())
                });
            if !blocked_by_waiting && !blocked_by_bulk {
                return state.interactive.pop_front();
            }
        }
        None
    }

    #[inline]
    fn sync_hints(&self, state: &PriorityTxState<T>) {
        let urgent_len = state.urgent.len();
        let interactive_len = state.interactive.len();
        let total_len = urgent_len + interactive_len + state.bulk.len();
        self.urgent_len_hint.store(urgent_len, Ordering::Release);
        self.interactive_len_hint
            .store(interactive_len, Ordering::Release);
        self.total_len_hint.store(total_len, Ordering::Release);
    }

    #[inline]
    pub(crate) fn try_pop(&self) -> Option<T> {
        if self.total_len_hint.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let item = self.pop_highest_locked(&mut guard);
        self.sync_hints(&guard);
        item
    }

    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_pop_urgent(&self) -> Option<T> {
        self.try_pop_urgent_for_pkt(None)
    }

    #[inline]
    pub(crate) fn try_pop_urgent_for_pkt(&self, waiting_bytes: Option<&[u8]>) -> Option<T> {
        if self.urgent_len_hint.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let item =
            self.pop_higher_priority_locked(&mut guard, TxPriority::Interactive, waiting_bytes);
        self.sync_hints(&guard);
        item
    }

    #[inline]
    pub(crate) fn has_higher_priority(&self, waiting_priority: TxPriority) -> bool {
        match waiting_priority {
            TxPriority::Urgent => false,
            TxPriority::Interactive => self.urgent_len_hint.load(Ordering::Acquire) > 0,
            TxPriority::Bulk => {
                self.urgent_len_hint.load(Ordering::Acquire) > 0
                    || self.interactive_len_hint.load(Ordering::Acquire) > 0
            }
        }
    }

    #[inline]
    pub(crate) fn try_pop_higher_priority_for_pkt(
        &self,
        waiting_priority: TxPriority,
        waiting_bytes: Option<&[u8]>,
    ) -> Option<T> {
        if !self.has_higher_priority(waiting_priority) {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let item = self.pop_higher_priority_locked(&mut guard, waiting_priority, waiting_bytes);
        self.sync_hints(&guard);
        item
    }

    #[inline]
    pub(crate) fn try_pop_batch(&self, out: &mut Vec<T>, max: usize) -> usize {
        if max == 0 || self.total_len_hint.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        let mut popped = 0;
        while popped < max {
            let Some(item) = self.pop_highest_locked(&mut guard) else {
                break;
            };
            out.push(item);
            popped += 1;
        }
        self.sync_hints(&guard);
        popped
    }

    pub(crate) fn pop_timeout(&self, timeout: Duration) -> Option<T> {
        if let Some(item) = self.try_pop() {
            return Some(item);
        }
        if timeout.is_zero() || self.closed.load(Ordering::Acquire) {
            return None;
        }
        let deadline = Instant::now() + timeout;
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        guard.waiters += 1;
        loop {
            if let Some(item) = self.pop_highest_locked(&mut guard) {
                guard.waiters -= 1;
                self.sync_hints(&guard);
                return Some(item);
            }
            if self.closed.load(Ordering::Acquire) {
                guard.waiters -= 1;
                return None;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                guard.waiters -= 1;
                return None;
            }
            let Ok((next_guard, wait_res)) = self.not_empty.wait_timeout(guard, remaining) else {
                return None;
            };
            guard = next_guard;
            if wait_res.timed_out()
                && guard.urgent.is_empty()
                && guard.interactive.is_empty()
                && guard.bulk.is_empty()
            {
                guard.waiters -= 1;
                return None;
            }
        }
    }

    pub(crate) fn pop_batch_wait(
        &self,
        out: &mut Vec<T>,
        max: usize,
        spin_iters: u32,
        wait_timeout: Duration,
    ) -> usize {
        if max == 0 {
            return 0;
        }
        for _ in 0..spin_iters {
            if self.total_len_hint.load(Ordering::Acquire) > 0 {
                let n = self.try_pop_batch(out, max);
                if n > 0 {
                    return n;
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return 0;
            }
            std::hint::spin_loop();
        }

        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        if guard.urgent.is_empty()
            && guard.interactive.is_empty()
            && guard.bulk.is_empty()
            && !self.closed.load(Ordering::Acquire)
        {
            guard.waiters += 1;
            let wait_res = self.not_empty.wait_timeout(guard, wait_timeout);
            match wait_res {
                Ok((mut next_guard, _)) => {
                    next_guard.waiters -= 1;
                    guard = next_guard;
                }
                Err(_) => return 0,
            }
        }

        let mut popped = 0;
        while popped < max {
            let Some(item) = self.pop_highest_locked(&mut guard) else {
                break;
            };
            out.push(item);
            popped += 1;
        }
        self.sync_hints(&guard);
        popped
    }

    /// Waits until `deadline`, returning immediately with `Some(item)` if an [`TxPriority::Urgent`]
    /// packet eligible within the replay span arrives before `deadline`.
    pub(crate) fn wait_urgent_or_deadline_for_pkt(
        &self,
        deadline: Instant,
        shutdown: &AtomicBool,
        waiting_bytes: Option<&[u8]>,
    ) -> Option<T> {
        self.wait_higher_priority_or_deadline_for_pkt(
            TxPriority::Interactive,
            deadline,
            shutdown,
            waiting_bytes,
        )
    }

    /// Waits until `deadline`, returning immediately with `Some(item)` if a packet with strictly
    /// higher priority than `waiting_priority` arrives before `deadline`, or `None` once
    /// `deadline` expires or `shutdown` is set.
    pub(crate) fn wait_higher_priority_or_deadline_for_pkt(
        &self,
        waiting_priority: TxPriority,
        deadline: Instant,
        shutdown: &AtomicBool,
        waiting_bytes: Option<&[u8]>,
    ) -> Option<T> {
        loop {
            if let Some(item) =
                self.try_pop_higher_priority_for_pkt(waiting_priority, waiting_bytes)
            {
                return Some(item);
            }
            if shutdown.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let rem = deadline.saturating_duration_since(now);
            if rem <= PACE_SPIN_THRESHOLD {
                while Instant::now() < deadline && !shutdown.load(Ordering::Relaxed) {
                    if self.has_higher_priority(waiting_priority)
                        && let Some(item) =
                            self.try_pop_higher_priority_for_pkt(waiting_priority, waiting_bytes)
                    {
                        return Some(item);
                    }
                    std::hint::spin_loop();
                }
                return self.try_pop_higher_priority_for_pkt(waiting_priority, waiting_bytes);
            }
            let wait_dur = rem.saturating_sub(PACE_SPIN_THRESHOLD);
            let Ok(mut guard) = self.inner.lock() else {
                return None;
            };
            if let Some(item) =
                self.pop_higher_priority_locked(&mut guard, waiting_priority, waiting_bytes)
            {
                self.sync_hints(&guard);
                return Some(item);
            }
            if shutdown.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
                return None;
            }
            guard.waiters += 1;
            let wait_res = self.not_empty.wait_timeout(guard, wait_dur);
            match wait_res {
                Ok((mut next_guard, _)) => {
                    next_guard.waiters -= 1;
                    if let Some(item) = self.pop_higher_priority_locked(
                        &mut next_guard,
                        waiting_priority,
                        waiting_bytes,
                    ) {
                        self.sync_hints(&next_guard);
                        return Some(item);
                    }
                }
                Err(_) => return None,
            }
        }
    }

    #[inline]
    pub(crate) fn try_pop_if<F>(&self, mut pred: F) -> Result<Option<(TxPriority, T)>, TxPriority>
    where
        F: FnMut(TxPriority, &T) -> bool,
    {
        if self.total_len_hint.load(Ordering::Acquire) == 0 {
            return Ok(None);
        }
        let Ok(mut guard) = self.inner.lock() else {
            return Ok(None);
        };
        let Some(priority) = self.select_highest_priority_locked(&guard) else {
            return Ok(None);
        };
        let front = match priority {
            TxPriority::Urgent => guard.urgent.front(),
            TxPriority::Interactive => guard.interactive.front(),
            TxPriority::Bulk => guard.bulk.front(),
        };
        let Some(front) = front else {
            return Ok(None);
        };
        if !pred(priority, front) {
            return Err(priority);
        }
        let item = match priority {
            TxPriority::Urgent => guard.urgent.pop_front(),
            TxPriority::Interactive => guard.interactive.pop_front(),
            TxPriority::Bulk => guard.bulk.pop_front(),
        };
        self.sync_hints(&guard);
        Ok(item.map(|pkt| (priority, pkt)))
    }

    pub(crate) fn wait_until_non_empty(&self, timeout: Duration, shutdown: &AtomicBool) {
        if self.total_len_hint.load(Ordering::Acquire) > 0
            || timeout.is_zero()
            || shutdown.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
        {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if !guard.urgent.is_empty()
            || !guard.interactive.is_empty()
            || !guard.bulk.is_empty()
            || shutdown.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
        {
            return;
        }
        guard.waiters += 1;
        if let Ok((mut next_guard, _)) = self.not_empty.wait_timeout(guard, timeout) {
            next_guard.waiters -= 1;
        }
    }

    pub(crate) fn wait_for_higher_priority_or_deadline(
        &self,
        waiting_priority: TxPriority,
        deadline: Instant,
        shutdown: &AtomicBool,
    ) {
        loop {
            if self.has_higher_priority(waiting_priority)
                || shutdown.load(Ordering::Acquire)
                || self.closed.load(Ordering::Acquire)
            {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let rem = deadline.saturating_duration_since(now);
            if rem <= PACE_SPIN_THRESHOLD {
                while Instant::now() < deadline
                    && !shutdown.load(Ordering::Relaxed)
                    && !self.closed.load(Ordering::Relaxed)
                {
                    if self.has_higher_priority(waiting_priority) {
                        return;
                    }
                    std::hint::spin_loop();
                }
                return;
            }
            let wait_dur = rem.saturating_sub(PACE_SPIN_THRESHOLD);
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let has_higher = match waiting_priority {
                TxPriority::Urgent => false,
                TxPriority::Interactive => !guard.urgent.is_empty(),
                TxPriority::Bulk => !guard.urgent.is_empty() || !guard.interactive.is_empty(),
            };
            if has_higher || shutdown.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire)
            {
                return;
            }
            guard.waiters += 1;
            match self.not_empty.wait_timeout(guard, wait_dur) {
                Ok((mut next_guard, _)) => {
                    next_guard.waiters -= 1;
                }
                Err(_) => return,
            }
        }
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(_guard) = self.inner.lock() {
            self.not_empty.notify_all();
        }
    }
}

#[derive(Debug)]
struct TxJob {
    buf: PacketBuf,
    dst: SocketAddr,
    priority: TxPriority,
    bypass_pacer: bool,
}

/// Configuration for [`UdpMediaTransport`].
#[derive(Debug, Clone)]
pub struct UdpTransportConfig {
    /// Local bind address (e.g. `0.0.0.0:0` or `127.0.0.1:0`).
    pub bind_addr: SocketAddr,
    /// Default remote peer socket address.
    pub peer_addr: SocketAddr,
    /// Polling / wakeup strategy for dedicated OS TX/RX threads.
    pub poll_mode: PollMode,
    /// Number of pre-allocated MTU-sized buffers in the shared [`PacketPool`].
    pub pool_capacity: usize,
    /// Per-buffer byte capacity (default `LAN_JUMBO_MTU_BYTES = 8952`).
    pub pool_buf_size: usize,
    /// Bounded outbound TX queue depth (packets).
    pub tx_queue_capacity: usize,
    /// Bounded inbound RX queue depth (packets).
    pub rx_queue_capacity: usize,
    /// Maximum packets drained per RX thread wake cycle (default `RX_BURST_MAX = 64`).
    pub max_rx_burst: usize,
    /// Optional pluggable microsecond pacer hook (defaults to [`NoopPacer`]).
    pub pacer: Arc<dyn PacerHook>,
    /// Path MTU discovery configuration.
    pub mtu: MtuConfig,
    /// When `false` (default), inbound datagrams from source addresses other than `peer_addr`
    /// are rejected before decryption. When `true`, packets from any source address are verified
    /// via AEAD and `peer_addr` roams to the authenticated source address on success.
    pub allow_peer_roaming: bool,
}

impl UdpTransportConfig {
    /// Creates a low-latency default configuration bound to `bind_addr` targeting `peer_addr`.
    pub fn new(bind_addr: SocketAddr, peer_addr: SocketAddr) -> Self {
        Self {
            bind_addr,
            peer_addr,
            poll_mode: PollMode::default(),
            pool_capacity: 512,
            pool_buf_size: LAN_JUMBO_MTU_BYTES,
            tx_queue_capacity: 256,
            rx_queue_capacity: 256,
            max_rx_burst: RX_BURST_MAX,
            pacer: Arc::new(NoopPacer),
            mtu: MtuConfig::default(),
            allow_peer_roaming: false,
        }
    }
}

/// Dedicated non-Tokio real-time UDP media transport engine.
///
/// Spawns one dedicated OS TX thread (in-place AEAD seal + microsecond pacing + UDP GSO
/// burst coalescing via `quinn::udp::UdpSocketState` with automatic single-packet fallback)
/// and one dedicated OS RX thread (batched non-blocking burst drain up to 64 packets/wake
/// via `quinn::udp::UdpSocketState::recv` + in-place AEAD open + per-stream anti-replay).
pub struct UdpMediaTransport {
    local_addr: SocketAddr,
    peer_addr: Arc<Mutex<SocketAddr>>,
    socket_buffers: SocketBufferReport,
    pool: PacketPool,
    tx_ring: Arc<PriorityTxQueue<TxJob>>,
    rx_ring: Arc<BoundedRing<ReceivedPacket>>,
    tx_wait_ring: Arc<TxQueueWaitRing>,
    telemetry: Arc<TransportTelemetry>,
    mtu: Arc<Mutex<MtuDiscovery>>,
    gso_probe: Arc<GsoProbeController>,
    tx_epoch_rotations: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    tx_thread: Mutex<Option<JoinHandle<()>>>,
    rx_thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for UdpMediaTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpMediaTransport")
            .field("local_addr", &self.local_addr)
            .field("socket_buffers", &self.socket_buffers)
            .field("active_mtu", &self.active_mtu())
            .field("gso_probe_state", &self.gso_probe_state())
            .finish_non_exhaustive()
    }
}

impl UdpMediaTransport {
    /// Binds a tuned OS UDP socket, initializes the pre-allocated [`PacketPool`], splits
    /// `cipher` into lock-free TX/RX halves, and spawns dedicated real-time OS TX and RX threads.
    pub fn bind(config: UdpTransportConfig, cipher: MediaCipher) -> Result<Self, TransportError> {
        let (socket, udp_state, socket_buffers) = bind_tuned_udp_socket(config.bind_addr)?;
        let local_addr = socket.local_addr()?;

        match config.poll_mode {
            PollMode::SpinYield { .. } => {
                socket.set_nonblocking(true)?;
            }
            PollMode::Blocking { poll_timeout } => {
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(poll_timeout))?;
            }
        }

        let rx_socket = socket.try_clone()?;
        let pool = PacketPool::new(config.pool_capacity, config.pool_buf_size);
        let tx_ring = Arc::new(PriorityTxQueue::with_capacity_replay_guarded(
            config.tx_queue_capacity,
        ));
        let rx_ring = Arc::new(BoundedRing::with_capacity(config.rx_queue_capacity));
        let tx_wait_ring = Arc::new(TxQueueWaitRing::new());
        let telemetry = Arc::new(TransportTelemetry::new());
        let mtu = Arc::new(Mutex::new(MtuDiscovery::new(config.mtu)));
        let peer_addr = Arc::new(Mutex::new(config.peer_addr));
        // Eagerly prime OS mutexes so steady-state TX/RX hot paths never lazily allocate on macOS.
        drop(mtu.lock());
        drop(peer_addr.lock());
        let tx_epoch_rotations = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        let (tx_cipher, rx_cipher) = cipher.split();
        let max_rx_burst = config.max_rx_burst.clamp(1, RX_BURST_MAX);
        let shared_udp_state = udp_state.map(Arc::new);
        let initial_max_gso = shared_udp_state
            .as_deref()
            .map_or(1, UdpSocketState::max_gso_segments)
            .clamp(1, TX_BATCH_MAX);
        let gso_probe = Arc::new(GsoProbeController::new(initial_max_gso));

        let tx_handle = {
            let tx_udp_state = shared_udp_state.clone();
            let tx_ring = Arc::clone(&tx_ring);
            let tx_wait_ring = Arc::clone(&tx_wait_ring);
            let telemetry = Arc::clone(&telemetry);
            let mtu = Arc::clone(&mtu);
            let gso_probe = Arc::clone(&gso_probe);
            let pacer = config.pacer;
            let tx_epoch_rotations = Arc::clone(&tx_epoch_rotations);
            let shutdown = Arc::clone(&shutdown);
            let poll_mode = config.poll_mode;
            // Pre-allocate steady-state TX working buffers on the caller thread before spawning
            // so `bind()` never leaves lazy startup heap allocations racing with steady-state loops.
            let gso_batch = GsoTxBatch::new(initial_max_gso, MAX_GSO_PAYLOAD_BYTES);
            let batch: Vec<TxJob> = Vec::with_capacity(TX_BATCH_MAX);
            thread::Builder::new()
                .name("usp-udp-tx".to_owned())
                .spawn(move || {
                    run_tx_loop(
                        &socket,
                        tx_udp_state.as_deref(),
                        tx_cipher,
                        &tx_ring,
                        &tx_wait_ring,
                        &telemetry,
                        &mtu,
                        &gso_probe,
                        pacer.as_ref(),
                        &tx_epoch_rotations,
                        &shutdown,
                        poll_mode,
                        gso_batch,
                        batch,
                    );
                })?
        };

        let rx_handle = RxLoopContext {
            socket: rx_socket,
            udp_state: shared_udp_state,
            processor: RxPacketProcessor {
                rx_cipher,
                pool: pool.clone(),
                rx_ring: Arc::clone(&rx_ring),
                telemetry: Arc::clone(&telemetry),
                peer_addr: Arc::clone(&peer_addr),
                max_rx_burst,
                allow_peer_roaming: config.allow_peer_roaming,
            },
            shutdown: Arc::clone(&shutdown),
            poll_mode: config.poll_mode,
        }
        .spawn()?;

        Ok(Self {
            local_addr,
            peer_addr,
            socket_buffers,
            pool,
            tx_ring,
            rx_ring,
            tx_wait_ring,
            telemetry,
            mtu,
            gso_probe,
            tx_epoch_rotations,
            shutdown,
            tx_thread: Mutex::new(Some(tx_handle)),
            rx_thread: Mutex::new(Some(rx_handle)),
        })
    }

    /// Returns the bound local socket address.
    #[inline]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the negotiated kernel UDP socket buffer report.
    #[inline]
    pub const fn socket_buffers(&self) -> SocketBufferReport {
        self.socket_buffers
    }

    /// Returns the shared zero-allocation [`PacketPool`].
    #[inline]
    pub const fn pool(&self) -> &PacketPool {
        &self.pool
    }

    /// Returns the live atomic [`TransportTelemetry`] handle.
    #[inline]
    pub fn telemetry_handle(&self) -> &Arc<TransportTelemetry> {
        &self.telemetry
    }

    /// Returns a point-in-time [`TelemetrySnapshot`].
    #[inline]
    pub fn telemetry(&self) -> TelemetrySnapshot {
        self.telemetry.snapshot()
    }

    /// Returns the active discovered Path MTU in wire bytes.
    #[inline]
    pub fn active_mtu(&self) -> usize {
        self.mtu
            .lock()
            .map_or(crate::mtu::SAFE_MIN_MTU, |g| g.active_mtu())
    }

    /// Returns the maximum plaintext payload length fitting inside the active MTU.
    #[inline]
    pub fn max_datagram_payload(&self) -> usize {
        self.active_mtu().saturating_sub(USP_CRYPTO_OVERHEAD)
    }

    /// Executes a closure with mutable access to the Path MTU discovery state machine.
    pub fn with_mtu_mut<R>(&self, f: impl FnOnce(&mut MtuDiscovery) -> R) -> Option<R> {
        self.mtu.lock().ok().map(|mut guard| f(&mut guard))
    }

    /// Updates the default destination peer socket address.
    pub fn set_peer_addr(&self, addr: SocketAddr) {
        if let Ok(mut guard) = self.peer_addr.lock() {
            *guard = addr;
        }
    }

    /// Returns the current default remote peer socket address.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
            .lock()
            .map_or(self.local_addr, |guard| *guard)
    }

    /// Schedules a zero-contention TX key-epoch rotation on the dedicated TX OS thread.
    #[inline]
    pub fn request_tx_epoch_rotation(&self) {
        self.tx_epoch_rotations.fetch_add(1, Ordering::Release);
    }

    /// Returns the monotonic generation counter incremented by [`Self::request_tx_epoch_rotation`].
    #[inline]
    pub fn tx_key_epoch_generation(&self) -> u64 {
        self.tx_epoch_rotations.load(Ordering::Acquire)
    }

    /// Feeds receiver SACK telemetry `(stream_id, highest_packet_seq, sack_bitmap)` into the
    /// UDP GSO probe controller to confirm multi-segment delivery or detect silent GSO blackholes.
    #[inline]
    pub fn on_gso_sack_feedback(&self, stream_id: u8, highest_packet_seq: u16, sack_bitmap: u64) {
        self.gso_probe
            .on_sack_feedback(stream_id, highest_packet_seq, sack_bitmap);
    }

    /// Returns the current runtime UDP GSO probe state (`Disabled`, `Probing`, or `Confirmed`).
    #[inline]
    pub fn gso_probe_state(&self) -> GsoProbeState {
        self.gso_probe.state()
    }

    /// Enqueues a pooled packet `[16B USP header | plaintext payload]` for in-place AEAD
    /// encryption and transmission to the configured default peer address.
    #[inline]
    pub fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        let dst = self.peer_addr();
        self.send_packet_to(packet, dst)
    }

    /// Current number of outbound packets queued in the TX ring.
    #[inline]
    pub fn tx_queue_len(&self) -> usize {
        self.tx_ring.len()
    }

    /// Configured outbound TX ring capacity in packets.
    #[inline]
    pub fn tx_queue_capacity(&self) -> usize {
        self.tx_ring.capacity()
    }

    /// Measured transmit queueing/pacing wait time in microseconds for `packet_seq`, if known.
    #[inline]
    pub fn tx_queue_wait_us(&self, packet_seq: u16) -> Option<u32> {
        self.tx_wait_ring.lookup_wait_us(packet_seq)
    }

    /// Enqueues a pooled packet `[16B USP header | plaintext payload]` for in-place AEAD
    /// encryption and transmission to `dst`.
    #[inline]
    pub fn send_packet_to(&self, packet: PacketBuf, dst: SocketAddr) -> Result<(), TransportError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let len = packet.len();
        if len < USP_HEADER_LEN {
            return Err(TransportError::Crypto(CryptoError::PacketTooShort {
                actual: len,
                minimum: USP_HEADER_LEN,
            }));
        }
        let wire_len = len + crate::crypto::USP_AEAD_TAG_LEN;
        if wire_len > packet.capacity() {
            return Err(TransportError::PacketTooLarge {
                len: wire_len,
                max: packet.capacity(),
            });
        }
        let priority = classify_usp_packet_priority(packet.as_slice());
        let bypass_pacer = usp_packet_bypasses_pacer(packet.as_slice());
        self.tx_wait_ring.record_enqueue(packet.as_slice());
        if self
            .tx_ring
            .try_push(
                priority,
                TxJob {
                    buf: packet,
                    dst,
                    priority,
                    bypass_pacer,
                },
            )
            .is_err()
        {
            self.telemetry
                .tx_queue_drops
                .fetch_add(1, Ordering::Relaxed);
            return Err(TransportError::QueueFull);
        }
        Ok(())
    }

    /// Non-blocking receive of the next authenticated decrypted packet.
    #[inline]
    pub fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        if let Some(pkt) = self.rx_ring.try_pop() {
            return Ok(Some(pkt));
        }
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(None)
    }

    /// Waits up to `timeout` for the next authenticated decrypted packet.
    #[inline]
    pub fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        if let Some(pkt) = self.rx_ring.pop_timeout(timeout) {
            return Ok(Some(pkt));
        }
        if self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(None)
    }

    /// Drains up to `max` authenticated packets into `out` in a single lock acquisition.
    #[inline]
    pub fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        let n = self.rx_ring.try_pop_batch(out, max);
        if n == 0 && self.shutdown.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        Ok(n)
    }

    /// Signals dedicated OS TX/RX threads to terminate and joins them cleanly.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.tx_ring.close();
        self.rx_ring.close();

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

impl Drop for UdpMediaTransport {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Incremental UDP GSO batch eligibility state for consecutive ready-to-send packets.
///
/// Enforces Linux `UDP_SEGMENT`, Windows `UDP_SEND_MSG_SIZE`, and macOS `sendmsg_x` rules:
/// - Every segment in a batch shares the exact same destination [`SocketAddr`].
/// - Every segment before the last has byte length equal to `segment_size`.
/// - The optional final segment has byte length `1..=segment_size`, after which the batch
///   closes (`has_short_tail == true`) and accepts no further packets.
/// - Segment count never exceeds `max_gso` and total coalesced bytes never exceed
///   `max_payload_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GsoBatchPlanner {
    dst: Option<SocketAddr>,
    segment_size: usize,
    packet_count: usize,
    total_bytes: usize,
    has_short_tail: bool,
    max_gso: usize,
    max_payload_bytes: usize,
}

impl GsoBatchPlanner {
    #[inline]
    const fn new(max_gso: usize, max_payload_bytes: usize) -> Self {
        Self {
            dst: None,
            segment_size: 0,
            packet_count: 0,
            total_bytes: 0,
            has_short_tail: false,
            max_gso: if max_gso == 0 { 1 } else { max_gso },
            max_payload_bytes,
        }
    }

    #[cfg(test)]
    #[inline]
    const fn max_gso(&self) -> usize {
        self.max_gso
    }

    #[inline]
    fn set_max_gso(&mut self, max_gso: usize) {
        self.max_gso = max_gso.max(1);
    }

    #[inline]
    fn reset(&mut self) {
        self.dst = None;
        self.segment_size = 0;
        self.packet_count = 0;
        self.total_bytes = 0;
        self.has_short_tail = false;
    }

    #[inline]
    const fn dst(&self) -> Option<SocketAddr> {
        self.dst
    }

    #[inline]
    const fn segment_size(&self) -> usize {
        self.segment_size
    }

    #[inline]
    const fn should_use_gso(&self) -> bool {
        self.max_gso > 1 && self.packet_count >= 2 && self.segment_size > 0
    }

    #[inline]
    const fn is_full(&self) -> bool {
        if self.packet_count == 0 {
            return false;
        }
        self.max_gso <= 1
            || self.has_short_tail
            || self.packet_count >= self.max_gso
            || self.segment_size == 0
            || self.segment_size > u16::MAX as usize
            || self.total_bytes >= self.max_payload_bytes
    }

    #[inline]
    fn can_push(&self, dst: SocketAddr, wire_len: usize) -> bool {
        let Some(batch_dst) = self.dst else {
            return true;
        };
        if self.max_gso <= 1 || self.has_short_tail || self.packet_count >= self.max_gso {
            return false;
        }
        if dst != batch_dst
            || wire_len == 0
            || self.segment_size == 0
            || self.segment_size > usize::from(u16::MAX)
            || wire_len > self.segment_size
        {
            return false;
        }
        self.total_bytes
            .checked_add(wire_len)
            .is_some_and(|next| next <= self.max_payload_bytes)
    }

    #[inline]
    fn push(&mut self, dst: SocketAddr, wire_len: usize) {
        if self.dst.is_none() {
            self.dst = Some(dst);
            self.segment_size = wire_len;
            self.packet_count = 1;
            self.total_bytes = wire_len;
            self.has_short_tail = wire_len == 0;
        } else {
            debug_assert!(self.can_push(dst, wire_len));
            self.packet_count += 1;
            self.total_bytes += wire_len;
            if wire_len < self.segment_size {
                self.has_short_tail = true;
            }
        }
    }
}

struct SealedTxPacket {
    buf: PacketBuf,
    dst: SocketAddr,
    wire_len: usize,
    payload_len: usize,
}

/// Monomorphized TX socket abstraction so production runs with zero dispatch overhead and
/// unit tests can deterministically exercise GSO success, error fallback, and `EMSGSIZE`.
trait GsoSender {
    fn max_gso_segments(&self) -> usize;
    fn try_send_gso(&self, transmit: &Transmit<'_>) -> io::Result<()>;
    fn send_single(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize>;
}

struct UdpGsoSender<'a> {
    socket: &'a UdpSocket,
    udp_state: Option<&'a UdpSocketState>,
}

impl GsoSender for UdpGsoSender<'_> {
    #[inline]
    fn max_gso_segments(&self) -> usize {
        self.udp_state
            .map_or(1, UdpSocketState::max_gso_segments)
            .clamp(1, TX_BATCH_MAX)
    }

    #[inline]
    fn try_send_gso(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        let Some(udp_state) = self.udp_state else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "UdpSocketState unavailable for UDP GSO",
            ));
        };
        send_gso_with_wouldblock_retry(udp_state, self.socket, transmit)
    }

    #[inline]
    fn send_single(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize> {
        send_with_wouldblock_retry(self.socket, buf, dst)
    }
}

/// Runtime verification state of UDP GSO burst coalescing on a [`UdpMediaTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GsoProbeState {
    /// GSO is disabled (`max_gso <= 1` on this OS/socket, unsupported error, or silent blackhole).
    Disabled,
    /// Awaiting receiver SACK confirmation of a small (`2..=4` segment) GSO probe batch.
    Probing,
    /// Receiver SACK confirmed multi-segment GSO delivery; full `max_gso` coalescing is active.
    Confirmed,
}

const PROBE_STATE_DISABLED: u8 = 0;
const PROBE_STATE_IDLE: u8 = 1;
const PROBE_STATE_IN_FLIGHT: u8 = 2;
const PROBE_STATE_CONFIRMED: u8 = 3;

#[inline]
const fn seq_wrapping_diff(a: u16, b: u16) -> i16 {
    a.wrapping_sub(b).cast_signed()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxGsoMode {
    Disabled,
    SingleOnly,
    ProbeBatch { max_segments: usize },
    Confirmed,
}

#[derive(Debug, Clone, Copy)]
struct InFlightProbe {
    probe_id: u64,
    stream_id: u8,
    probe_seqs: [u16; GSO_PROBE_MAX_SEGMENTS],
    probe_len: u8,
    max_probe_seq: u16,
    acked_mask: u8,
    sent_at: Instant,
}

#[derive(Debug)]
struct GsoProbeInner {
    state: u8,
    failed_attempts: u8,
    next_probe_id: u64,
    next_probe_after: Option<Instant>,
    in_flight: Option<InFlightProbe>,
}

/// Lock-free fast-path controller that verifies end-to-end UDP GSO delivery via receiver SACKs
/// and automatically disables GSO on silent NIC/driver/VPN blackholes.
///
/// Steady-state `Confirmed` and `Disabled` paths perform only a single `Acquire` atomic load
/// with zero mutex contention and zero heap allocations.
#[derive(Debug)]
pub struct GsoProbeController {
    atomic_state: AtomicU8,
    inner: Mutex<GsoProbeInner>,
}

impl GsoProbeController {
    /// Creates a probe controller starting in [`GsoProbeState::Disabled`] when `initial_max_gso <= 1`
    /// or [`GsoProbeState::Probing`] when `initial_max_gso > 1`.
    pub fn new(initial_max_gso: usize) -> Self {
        let initial_state = if initial_max_gso <= 1 {
            PROBE_STATE_DISABLED
        } else {
            PROBE_STATE_IDLE
        };
        Self::with_state(initial_state)
    }

    /// Creates a probe controller starting directly in [`GsoProbeState::Confirmed`] when
    /// `initial_max_gso > 1` (or [`GsoProbeState::Disabled`] when `initial_max_gso <= 1`).
    pub fn new_confirmed(initial_max_gso: usize) -> Self {
        let initial_state = if initial_max_gso <= 1 {
            PROBE_STATE_DISABLED
        } else {
            PROBE_STATE_CONFIRMED
        };
        Self::with_state(initial_state)
    }

    fn with_state(initial_state: u8) -> Self {
        let inner = Mutex::new(GsoProbeInner {
            state: initial_state,
            failed_attempts: 0,
            next_probe_id: 0,
            next_probe_after: None,
            in_flight: None,
        });
        // Eagerly prime OS mutex storage so steady-state hot paths never lazily allocate on macOS.
        drop(inner.lock());
        Self {
            atomic_state: AtomicU8::new(initial_state),
            inner,
        }
    }

    /// Returns the current observable [`GsoProbeState`] using a single lock-free `Acquire` load.
    #[inline]
    pub fn state(&self) -> GsoProbeState {
        match self.atomic_state.load(Ordering::Acquire) {
            PROBE_STATE_IDLE | PROBE_STATE_IN_FLIGHT => GsoProbeState::Probing,
            PROBE_STATE_CONFIRMED => GsoProbeState::Confirmed,
            _ => GsoProbeState::Disabled,
        }
    }

    /// Permanently disables GSO for the lifetime of this session.
    pub fn disable_permanently(&self) {
        if self.atomic_state.load(Ordering::Acquire) == PROBE_STATE_DISABLED {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.state = PROBE_STATE_DISABLED;
            guard.in_flight = None;
            guard.next_probe_after = None;
            self.atomic_state
                .store(PROBE_STATE_DISABLED, Ordering::Release);
        } else {
            self.atomic_state
                .store(PROBE_STATE_DISABLED, Ordering::Release);
        }
    }

    /// Returns `true` if the controller is currently eligible to emit a new small GSO probe batch
    /// at timestamp `now` (after resolving any stale in-flight probe timeout).
    #[inline]
    pub fn ready_for_probe_at(&self, now: Instant) -> bool {
        matches!(
            self.tx_mode_at(GSO_PROBE_MAX_SEGMENTS, Some(now)),
            TxGsoMode::ProbeBatch { .. }
        )
    }

    /// Attempts to arm an in-flight probe batch of `2..=4` distinct packet sequences for `stream_id`
    /// right before `try_send_gso`. Returns an opaque probe token that must be passed to
    /// [`Self::cancel_in_flight_probe`] if `try_send_gso` fails transiently.
    pub fn try_begin_probe(&self, stream_id: u8, probe_seqs: &[u16], now: Instant) -> Option<u64> {
        let len = probe_seqs.len();
        if !(2..=GSO_PROBE_MAX_SEGMENTS).contains(&len) {
            return None;
        }
        for i in 0..len {
            for j in (i + 1)..len {
                if probe_seqs[i] == probe_seqs[j] {
                    return None;
                }
            }
        }
        if self.atomic_state.load(Ordering::Acquire) != PROBE_STATE_IDLE {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        if guard.state != PROBE_STATE_IDLE {
            return None;
        }
        if let Some(next_after) = guard.next_probe_after
            && now < next_after
        {
            return None;
        }
        let mut seq_arr = [0u16; GSO_PROBE_MAX_SEGMENTS];
        let mut max_seq = probe_seqs[0];
        for (dst, &seq) in seq_arr.iter_mut().zip(probe_seqs.iter()) {
            *dst = seq;
            if seq_wrapping_diff(seq, max_seq) > 0 {
                max_seq = seq;
            }
        }
        let probe_id = guard.next_probe_id.wrapping_add(1);
        guard.next_probe_id = probe_id;
        guard.in_flight = Some(InFlightProbe {
            probe_id,
            stream_id,
            probe_seqs: seq_arr,
            probe_len: len as u8,
            max_probe_seq: max_seq,
            acked_mask: 0,
            sent_at: now,
        });
        guard.state = PROBE_STATE_IN_FLIGHT;
        self.atomic_state
            .store(PROBE_STATE_IN_FLIGHT, Ordering::Release);
        Some(probe_id)
    }

    /// Cancels an armed in-flight probe matching `probe_id` when `try_send_gso` fails transiently,
    /// returning to idle before single-packet fallback runs so fallback packets cannot falsely
    /// confirm GSO.
    pub fn cancel_in_flight_probe(&self, probe_id: u64) {
        if self.atomic_state.load(Ordering::Acquire) != PROBE_STATE_IN_FLIGHT {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if guard.state == PROBE_STATE_IN_FLIGHT
            && guard.in_flight.is_some_and(|p| p.probe_id == probe_id)
        {
            guard.in_flight = None;
            guard.state = PROBE_STATE_IDLE;
            self.atomic_state.store(PROBE_STATE_IDLE, Ordering::Release);
        }
    }

    /// Processes inbound receiver SACK feedback `(stream_id, highest_packet_seq, sack_bitmap)`.
    ///
    /// Fast-returns via a single `Acquire` atomic load whenever no probe is currently in flight.
    #[inline]
    pub fn on_sack_feedback(&self, stream_id: u8, highest_packet_seq: u16, sack_bitmap: u64) {
        if self.atomic_state.load(Ordering::Acquire) != PROBE_STATE_IN_FLIGHT {
            return;
        }
        self.on_sack_feedback_at(stream_id, highest_packet_seq, sack_bitmap, Instant::now());
    }

    /// Deterministic-clock variant of [`Self::on_sack_feedback`].
    pub fn on_sack_feedback_at(
        &self,
        stream_id: u8,
        highest_packet_seq: u16,
        sack_bitmap: u64,
        now: Instant,
    ) {
        if self.atomic_state.load(Ordering::Acquire) != PROBE_STATE_IN_FLIGHT {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if guard.state != PROBE_STATE_IN_FLIGHT {
            return;
        }
        let Some(mut in_flight) = guard.in_flight else {
            return;
        };
        if in_flight.stream_id != stream_id {
            return;
        }

        let count = usize::from(in_flight.probe_len).min(GSO_PROBE_MAX_SEGMENTS);
        for (i, &seq) in in_flight.probe_seqs[..count].iter().enumerate() {
            let diff = seq_wrapping_diff(highest_packet_seq, seq);
            let acked = diff == 0
                || ((1..=64).contains(&diff) && (sack_bitmap & (1u64 << ((diff - 1) as u32))) != 0);
            if acked {
                in_flight.acked_mask |= 1u8 << i;
            }
        }

        // Require at least 2 distinct confirmed segments including a non-first segment,
        // proving the NIC/driver segmented the coalesced train rather than sending only segment 0.
        if in_flight.acked_mask.count_ones() >= 2 && (in_flight.acked_mask & !1) != 0 {
            guard.state = PROBE_STATE_CONFIRMED;
            guard.in_flight = None;
            guard.next_probe_after = None;
            self.atomic_state
                .store(PROBE_STATE_CONFIRMED, Ordering::Release);
            return;
        }

        let advanced = seq_wrapping_diff(highest_packet_seq, in_flight.max_probe_seq)
            >= GSO_PROBE_BLACKHOLE_ADVANCE;
        let timed_out =
            now.saturating_duration_since(in_flight.sent_at) >= GSO_PROBE_ACTIVE_TIMEOUT;
        if advanced || timed_out {
            self.record_probe_failure_locked(&mut guard, now);
        } else {
            guard.in_flight = Some(in_flight);
        }
    }

    #[inline]
    fn tx_mode_at(&self, full_max_gso: usize, now: Option<Instant>) -> TxGsoMode {
        match self.atomic_state.load(Ordering::Acquire) {
            PROBE_STATE_CONFIRMED => {
                if full_max_gso <= 1 {
                    TxGsoMode::Disabled
                } else {
                    TxGsoMode::Confirmed
                }
            }
            PROBE_STATE_DISABLED => TxGsoMode::Disabled,
            _ => self.tx_mode_probing_slow(full_max_gso, now.unwrap_or_else(Instant::now)),
        }
    }

    fn tx_mode_probing_slow(&self, full_max_gso: usize, now: Instant) -> TxGsoMode {
        let Ok(mut guard) = self.inner.lock() else {
            return TxGsoMode::SingleOnly;
        };
        match guard.state {
            PROBE_STATE_CONFIRMED => {
                if full_max_gso <= 1 {
                    TxGsoMode::Disabled
                } else {
                    TxGsoMode::Confirmed
                }
            }
            PROBE_STATE_IN_FLIGHT => {
                if let Some(in_flight) = guard.in_flight
                    && now.saturating_duration_since(in_flight.sent_at) >= GSO_PROBE_STALE_TIMEOUT
                {
                    self.record_probe_failure_locked(&mut guard, now);
                    if guard.state == PROBE_STATE_DISABLED {
                        return TxGsoMode::Disabled;
                    }
                }
                TxGsoMode::SingleOnly
            }
            PROBE_STATE_IDLE => {
                if full_max_gso <= 1 {
                    guard.state = PROBE_STATE_DISABLED;
                    guard.in_flight = None;
                    guard.next_probe_after = None;
                    self.atomic_state
                        .store(PROBE_STATE_DISABLED, Ordering::Release);
                    return TxGsoMode::Disabled;
                }
                if let Some(next_after) = guard.next_probe_after
                    && now < next_after
                {
                    return TxGsoMode::SingleOnly;
                }
                TxGsoMode::ProbeBatch {
                    max_segments: GSO_PROBE_MAX_SEGMENTS.min(full_max_gso),
                }
            }
            _ => TxGsoMode::Disabled,
        }
    }

    fn record_probe_failure_locked(&self, guard: &mut GsoProbeInner, now: Instant) {
        guard.in_flight = None;
        guard.failed_attempts = guard.failed_attempts.saturating_add(1);
        if guard.failed_attempts >= GSO_MAX_PROBE_ATTEMPTS {
            guard.state = PROBE_STATE_DISABLED;
            guard.next_probe_after = None;
            self.atomic_state
                .store(PROBE_STATE_DISABLED, Ordering::Release);
        } else {
            guard.state = PROBE_STATE_IDLE;
            guard.next_probe_after = Some(now + GSO_PROBE_RETRY_COOLDOWN);
            self.atomic_state.store(PROBE_STATE_IDLE, Ordering::Release);
        }
    }
}

/// Extracts `(stream_id, packet_seq)` from a sealed USP v1 packet eligible for SACK-tracked GSO probing.
///
/// Requires a valid `>= 16B` USP v1 header and a SACK-tracked media packet type (`0..=5`, excluding
/// `FeedbackAck` = 6 and `ControlSync` = 7 whose sequence numbers are not universally tracked in SACK).
#[inline]
fn extract_probe_packet_meta(pkt: &SealedTxPacket) -> Option<(u8, u16)> {
    let bytes = pkt.buf.as_slice();
    if pkt.wire_len < USP_HEADER_LEN || bytes.len() < USP_HEADER_LEN {
        return None;
    }
    let version = bytes[0] >> 4;
    let packet_type = bytes[0] & 0x0F;
    if version != USP_VERSION || packet_type > 5 {
        return None;
    }
    let stream_id = bytes[2] >> 4;
    let packet_seq = u16::from_le_bytes([bytes[4], bytes[5]]);
    Some((stream_id, packet_seq))
}

struct GsoTxBatch {
    full_max_gso: usize,
    planner: GsoBatchPlanner,
    pending: Vec<SealedTxPacket>,
    pending_priority: Option<TxPriority>,
    collecting_probe: bool,
    probe_stream_id: Option<u8>,
    probe_seqs: [u16; GSO_PROBE_MAX_SEGMENTS],
    gso_buf: Vec<u8>,
}

impl GsoTxBatch {
    fn new(max_gso: usize, max_payload_bytes: usize) -> Self {
        let max_gso = max_gso.clamp(1, TX_BATCH_MAX);
        let gso_cap = if max_gso > 1 { max_payload_bytes } else { 0 };
        Self {
            full_max_gso: max_gso,
            planner: GsoBatchPlanner::new(max_gso, gso_cap),
            pending: Vec::with_capacity(TX_BATCH_MAX),
            pending_priority: None,
            collecting_probe: false,
            probe_stream_id: None,
            probe_seqs: [0u16; GSO_PROBE_MAX_SEGMENTS],
            gso_buf: Vec::with_capacity(gso_cap),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    #[inline]
    fn reset_pending(&mut self) {
        self.planner.reset();
        self.pending_priority = None;
        self.collecting_probe = false;
        self.probe_stream_id = None;
    }

    #[inline]
    fn begin_probe_staging(&mut self, max_segments: usize) {
        debug_assert!(self.pending.is_empty());
        let cap = max_segments
            .min(GSO_PROBE_MAX_SEGMENTS)
            .min(self.full_max_gso)
            .max(1);
        self.planner.set_max_gso(cap);
        self.collecting_probe = true;
        self.probe_stream_id = None;
    }

    #[inline]
    fn can_push_probe(
        &self,
        dst: SocketAddr,
        wire_len: usize,
        stream_id: u8,
        packet_seq: u16,
    ) -> bool {
        if !self.collecting_probe || !self.planner.can_push(dst, wire_len) {
            return false;
        }
        let count = self.pending.len();
        if count >= GSO_PROBE_MAX_SEGMENTS {
            return false;
        }
        if let Some(existing_stream) = self.probe_stream_id
            && existing_stream != stream_id
        {
            return false;
        }
        !self.probe_seqs[..count].contains(&packet_seq)
    }

    #[inline]
    fn push_probe(
        &mut self,
        pkt: SealedTxPacket,
        priority: TxPriority,
        stream_id: u8,
        packet_seq: u16,
    ) {
        let idx = self.pending.len();
        debug_assert!(self.collecting_probe && idx < GSO_PROBE_MAX_SEGMENTS);
        self.probe_stream_id = Some(stream_id);
        self.probe_seqs[idx] = packet_seq;
        self.planner.push(pkt.dst, pkt.wire_len);
        self.pending_priority = Some(self.pending_priority.map_or(priority, |p| p.min(priority)));
        self.pending.push(pkt);
    }

    #[inline]
    fn push_confirmed(&mut self, pkt: SealedTxPacket, priority: TxPriority) {
        debug_assert!(!self.collecting_probe);
        self.planner.push(pkt.dst, pkt.wire_len);
        self.pending_priority = Some(self.pending_priority.map_or(priority, |p| p.min(priority)));
        self.pending.push(pkt);
    }

    fn flush_singles<S: GsoSender>(
        &mut self,
        sender: &S,
        telemetry: &TransportTelemetry,
        mtu: &Mutex<MtuDiscovery>,
    ) {
        for pkt in self.pending.drain(..) {
            send_sealed_single(sender, &pkt, telemetry, mtu);
        }
        self.reset_pending();
    }

    fn flush_at<S: GsoSender>(
        &mut self,
        sender: &S,
        gso_probe: &GsoProbeController,
        telemetry: &TransportTelemetry,
        mtu: &Mutex<MtuDiscovery>,
        now: Option<Instant>,
    ) {
        if self.pending.is_empty() {
            self.reset_pending();
            return;
        }

        if self.planner.should_use_gso()
            && let Some(dst) = self.planner.dst()
        {
            let probe_token = if self.collecting_probe {
                let count = self.pending.len();
                let Some(stream_id) = self.probe_stream_id else {
                    self.flush_singles(sender, telemetry, mtu);
                    return;
                };
                let probe_now = now.unwrap_or_else(Instant::now);
                if let Some(token) =
                    gso_probe.try_begin_probe(stream_id, &self.probe_seqs[..count], probe_now)
                {
                    Some(token)
                } else {
                    if gso_probe.state() != GsoProbeState::Confirmed {
                        self.flush_singles(sender, telemetry, mtu);
                        return;
                    }
                    None
                }
            } else {
                None
            };

            let seg_size = self.planner.segment_size();
            self.gso_buf.clear();
            for pkt in &self.pending {
                self.gso_buf
                    .extend_from_slice(&pkt.buf.as_slice()[..pkt.wire_len]);
            }
            let transmit = Transmit {
                destination: dst,
                ecn: None,
                contents: &self.gso_buf,
                segment_size: Some(seg_size),
                src_ip: None,
            };
            match sender.try_send_gso(&transmit) {
                Ok(()) => {
                    let pkt_count = self.pending.len() as u64;
                    let mut wire_bytes = 0u64;
                    let mut plaintext_bytes = 0u64;
                    for pkt in &self.pending {
                        wire_bytes += pkt.wire_len as u64;
                        plaintext_bytes += pkt.payload_len as u64;
                    }
                    telemetry.tx_packets.fetch_add(pkt_count, Ordering::Relaxed);
                    telemetry.tx_bytes.fetch_add(wire_bytes, Ordering::Relaxed);
                    telemetry
                        .tx_plaintext_bytes
                        .fetch_add(plaintext_bytes, Ordering::Relaxed);
                    self.pending.clear();
                    self.reset_pending();
                    return;
                }
                Err(err) => {
                    if is_emsgsize(&err)
                        && let Ok(mut guard) = mtu.lock()
                    {
                        guard.on_send_emsgsize(seg_size, now.unwrap_or_else(Instant::now));
                    }
                    let mut refreshed = sender.max_gso_segments().clamp(1, TX_BATCH_MAX);
                    if is_gso_unsupported_error(&err) {
                        refreshed = 1;
                    }
                    self.full_max_gso = refreshed;
                    self.planner.set_max_gso(refreshed);
                    if refreshed <= 1 {
                        gso_probe.disable_permanently();
                    } else if let Some(token) = probe_token {
                        // Roll back the armed probe BEFORE falling back to single sends so
                        // fallback packets can never falsely confirm GSO delivery.
                        gso_probe.cancel_in_flight_probe(token);
                    }
                    // Fall through to individual sends so no packets are silently dropped.
                }
            }
        }

        self.flush_singles(sender, telemetry, mtu);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tx_loop(
    socket: &UdpSocket,
    udp_state: Option<&UdpSocketState>,
    mut tx_cipher: MediaTxCipher,
    tx_ring: &PriorityTxQueue<TxJob>,
    tx_wait_ring: &TxQueueWaitRing,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
    gso_probe: &GsoProbeController,
    pacer: &dyn PacerHook,
    tx_epoch_rotations: &AtomicU64,
    shutdown: &AtomicBool,
    poll_mode: PollMode,
    mut gso_batch: GsoTxBatch,
    mut batch: Vec<TxJob>,
) {
    let sender = UdpGsoSender { socket, udp_state };
    let mut applied_rotations = 0u64;
    let (spin_iters, wait_timeout) = match poll_mode {
        PollMode::SpinYield {
            spin_iters,
            idle_sleep,
            ..
        } => (spin_iters, idle_sleep.max(Duration::from_micros(250))),
        PollMode::Blocking { poll_timeout } => (0, poll_timeout),
    };

    while !shutdown.load(Ordering::Acquire) {
        batch.clear();
        let count = tx_ring.pop_batch_wait(&mut batch, TX_BATCH_MAX, spin_iters, wait_timeout);
        if count == 0 {
            continue;
        }

        // Apply any requested TX key-epoch rotations before sealing the batch.
        let target_rotations = tx_epoch_rotations.load(Ordering::Acquire);
        while applied_rotations < target_rotations {
            if tx_cipher.rotate_epoch().is_ok() {
                applied_rotations += 1;
            } else {
                break;
            }
        }

        process_tx_batch_with_wait(
            &sender,
            &mut tx_cipher,
            tx_ring,
            &mut batch,
            &mut gso_batch,
            gso_probe,
            telemetry,
            mtu,
            pacer,
            shutdown,
            Some(tx_wait_ring),
            None,
        );
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn process_tx_batch<S: GsoSender>(
    sender: &S,
    tx_cipher: &mut MediaTxCipher,
    tx_ring: &PriorityTxQueue<TxJob>,
    batch: &mut Vec<TxJob>,
    gso_batch: &mut GsoTxBatch,
    gso_probe: &GsoProbeController,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
    pacer: &dyn PacerHook,
    shutdown: &AtomicBool,
) {
    process_tx_batch_with_wait(
        sender, tx_cipher, tx_ring, batch, gso_batch, gso_probe, telemetry, mtu, pacer, shutdown,
        None, None,
    );
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn process_tx_batch_at<S: GsoSender>(
    sender: &S,
    tx_cipher: &mut MediaTxCipher,
    tx_ring: &PriorityTxQueue<TxJob>,
    batch: &mut Vec<TxJob>,
    gso_batch: &mut GsoTxBatch,
    gso_probe: &GsoProbeController,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
    pacer: &dyn PacerHook,
    shutdown: &AtomicBool,
    probe_now: Option<Instant>,
) {
    process_tx_batch_with_wait(
        sender, tx_cipher, tx_ring, batch, gso_batch, gso_probe, telemetry, mtu, pacer, shutdown,
        None, probe_now,
    );
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn process_tx_batch_with_wait<S: GsoSender>(
    sender: &S,
    tx_cipher: &mut MediaTxCipher,
    tx_ring: &PriorityTxQueue<TxJob>,
    batch: &mut Vec<TxJob>,
    gso_batch: &mut GsoTxBatch,
    gso_probe: &GsoProbeController,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
    pacer: &dyn PacerHook,
    shutdown: &AtomicBool,
    tx_wait_ring: Option<&TxQueueWaitRing>,
    probe_now: Option<Instant>,
) {
    let mut aborted_for_shutdown = false;

    for mut job in batch.drain(..) {
        // Never hold higher-priority packets in the GSO staging buffer while sealing
        // lower-priority work, and flush them before draining newly arrived packets of
        // that higher tier to preserve strict intra-tier FIFO ordering.
        if let Some(pending_prio) = gso_batch.pending_priority
            && pending_prio < job.priority
        {
            gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
        }

        // Preempt lower-priority traffic whenever strictly higher-priority packets
        // (`Urgent` over `Interactive`/`Bulk`, and `Interactive` over `Bulk`) arrived
        // while draining this batch.
        if tx_ring.has_higher_priority(job.priority) {
            while let Some(higher) =
                tx_ring.try_pop_higher_priority_for_pkt(job.priority, Some(job.buf.as_slice()))
            {
                if send_preempting_job(
                    sender,
                    tx_cipher,
                    tx_ring,
                    higher,
                    gso_batch,
                    gso_probe,
                    telemetry,
                    mtu,
                    pacer,
                    shutdown,
                    tx_wait_ring,
                    probe_now,
                ) {
                    aborted_for_shutdown = true;
                    break;
                }
            }
            if aborted_for_shutdown {
                break;
            }
        }

        let plain_frame_len = job.buf.len();
        if plain_frame_len < USP_HEADER_LEN {
            telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let payload_len = plain_frame_len - USP_HEADER_LEN;
        let Ok(wire_len) = tx_cipher.seal_in_place(job.buf.as_full_mut(), payload_len) else {
            telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        job.buf.set_len(wire_len);

        if !job.bypass_pacer
            && wait_for_pacer_slot(
                sender,
                tx_cipher,
                tx_ring,
                job.priority,
                Some(job.buf.as_slice()),
                wire_len,
                gso_batch,
                gso_probe,
                telemetry,
                mtu,
                pacer,
                shutdown,
                tx_wait_ring,
                probe_now,
            )
        {
            aborted_for_shutdown = true;
            break;
        }

        if let Some(ring) = tx_wait_ring {
            ring.record_depart(job.buf.as_slice());
        }

        let sealed = SealedTxPacket {
            buf: job.buf,
            dst: job.dst,
            wire_len,
            payload_len,
        };

        match gso_probe.tx_mode_at(gso_batch.full_max_gso, probe_now) {
            TxGsoMode::Disabled => {
                gso_batch.full_max_gso = 1;
                gso_batch.planner.set_max_gso(1);
                if !gso_batch.is_empty() {
                    gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                }
                send_sealed_single(sender, &sealed, telemetry, mtu);
            }
            TxGsoMode::SingleOnly => {
                if !gso_batch.is_empty() {
                    gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                }
                send_sealed_single(sender, &sealed, telemetry, mtu);
            }
            TxGsoMode::Confirmed => {
                if gso_batch.collecting_probe {
                    gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                }
                if gso_batch.is_empty() {
                    gso_batch.planner.set_max_gso(gso_batch.full_max_gso);
                }
                if !gso_batch.planner.can_push(sealed.dst, sealed.wire_len) {
                    gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                    gso_batch.planner.set_max_gso(gso_batch.full_max_gso);
                }
                gso_batch.push_confirmed(sealed, job.priority);
                if gso_batch.planner.is_full() {
                    gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                }
            }
            TxGsoMode::ProbeBatch { max_segments } => {
                let Some((stream_id, packet_seq)) = extract_probe_packet_meta(&sealed) else {
                    if !gso_batch.is_empty() {
                        gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                    }
                    send_sealed_single(sender, &sealed, telemetry, mtu);
                    continue;
                };
                if !gso_batch.is_empty()
                    && !gso_batch.can_push_probe(sealed.dst, sealed.wire_len, stream_id, packet_seq)
                {
                    gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                    // Re-check probe mode after flushing: if >= 2 segments just launched a probe
                    // (or GSO failed unsupported), send this packet singly instead of starting a
                    // second concurrent probe batch.
                    if !matches!(
                        gso_probe.tx_mode_at(gso_batch.full_max_gso, probe_now),
                        TxGsoMode::ProbeBatch { .. }
                    ) {
                        send_sealed_single(sender, &sealed, telemetry, mtu);
                        continue;
                    }
                }
                if gso_batch.is_empty() {
                    gso_batch.begin_probe_staging(max_segments);
                }
                gso_batch.push_probe(sealed, job.priority, stream_id, packet_seq);
                if gso_batch.planner.is_full() {
                    gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                }
            }
        }
    }

    if !aborted_for_shutdown {
        gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_for_pacer_slot<S: GsoSender>(
    sender: &S,
    tx_cipher: &mut MediaTxCipher,
    tx_ring: &PriorityTxQueue<TxJob>,
    priority: TxPriority,
    waiting_bytes: Option<&[u8]>,
    wire_len: usize,
    gso_batch: &mut GsoTxBatch,
    gso_probe: &GsoProbeController,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
    pacer: &dyn PacerHook,
    shutdown: &AtomicBool,
    tx_wait_ring: Option<&TxQueueWaitRing>,
    probe_now: Option<Instant>,
) -> bool {
    loop {
        let now = Instant::now();
        if let Some(peek) = pacer.peek_delay(wire_len, now) {
            if !peek.is_zero() {
                let deadline = now + peek;
                // Flush already-ready packets immediately before waiting on the pacer.
                gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
                while let Some(higher) = tx_ring.wait_higher_priority_or_deadline_for_pkt(
                    priority,
                    deadline,
                    shutdown,
                    waiting_bytes,
                ) {
                    let higher_paced = !higher.bypass_pacer;
                    if send_preempting_job(
                        sender,
                        tx_cipher,
                        tx_ring,
                        higher,
                        gso_batch,
                        gso_probe,
                        telemetry,
                        mtu,
                        pacer,
                        shutdown,
                        tx_wait_ring,
                        probe_now,
                    ) {
                        return true;
                    }
                    // A paced higher-priority packet consumed the earlier departure slot;
                    // re-peek immediately so this displaced packet waits for the next slot
                    // instead of departing back-to-back.
                    if higher_paced {
                        break;
                    }
                }
                if shutdown.load(Ordering::Acquire) {
                    return true;
                }
                continue;
            }
            let commit_delay = pacer.pace_delay(wire_len, now);
            if commit_delay.is_zero() {
                return false;
            }
            let deadline = now + commit_delay;
            gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
            while let Some(higher) = tx_ring.wait_higher_priority_or_deadline_for_pkt(
                priority,
                deadline,
                shutdown,
                waiting_bytes,
            ) {
                if send_preempting_job(
                    sender,
                    tx_cipher,
                    tx_ring,
                    higher,
                    gso_batch,
                    gso_probe,
                    telemetry,
                    mtu,
                    pacer,
                    shutdown,
                    tx_wait_ring,
                    probe_now,
                ) {
                    return true;
                }
            }
            return shutdown.load(Ordering::Acquire);
        }

        // Custom `PacerHook` without `peek_delay`: single-shot `pace_delay` wait.
        let delay = pacer.pace_delay(wire_len, now);
        if delay.is_zero() {
            return false;
        }
        let deadline = now + delay;
        gso_batch.flush_at(sender, gso_probe, telemetry, mtu, probe_now);
        while let Some(higher) = tx_ring.wait_higher_priority_or_deadline_for_pkt(
            priority,
            deadline,
            shutdown,
            waiting_bytes,
        ) {
            if send_preempting_job(
                sender,
                tx_cipher,
                tx_ring,
                higher,
                gso_batch,
                gso_probe,
                telemetry,
                mtu,
                pacer,
                shutdown,
                tx_wait_ring,
                probe_now,
            ) {
                return true;
            }
        }
        return shutdown.load(Ordering::Acquire);
    }
}

#[allow(clippy::too_many_arguments)]
fn send_preempting_job<S: GsoSender>(
    sender: &S,
    tx_cipher: &mut MediaTxCipher,
    tx_ring: &PriorityTxQueue<TxJob>,
    mut job: TxJob,
    gso_batch: &mut GsoTxBatch,
    gso_probe: &GsoProbeController,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
    pacer: &dyn PacerHook,
    shutdown: &AtomicBool,
    tx_wait_ring: Option<&TxQueueWaitRing>,
    probe_now: Option<Instant>,
) -> bool {
    let plain_frame_len = job.buf.len();
    if plain_frame_len < USP_HEADER_LEN {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    let payload_len = plain_frame_len - USP_HEADER_LEN;
    let Ok(wire_len) = tx_cipher.seal_in_place(job.buf.as_full_mut(), payload_len) else {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return false;
    };
    job.buf.set_len(wire_len);

    if !job.bypass_pacer
        && wait_for_pacer_slot(
            sender,
            tx_cipher,
            tx_ring,
            job.priority,
            Some(job.buf.as_slice()),
            wire_len,
            gso_batch,
            gso_probe,
            telemetry,
            mtu,
            pacer,
            shutdown,
            tx_wait_ring,
            probe_now,
        )
    {
        return true;
    }

    if let Some(ring) = tx_wait_ring {
        ring.record_depart(job.buf.as_slice());
    }

    let sealed = SealedTxPacket {
        buf: job.buf,
        dst: job.dst,
        wire_len,
        payload_len,
    };
    send_sealed_single(sender, &sealed, telemetry, mtu);
    false
}

#[inline]
fn send_sealed_single<S: GsoSender>(
    sender: &S,
    pkt: &SealedTxPacket,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
) {
    if let Err(err) = sender.send_single(&pkt.buf.as_slice()[..pkt.wire_len], pkt.dst) {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        if is_emsgsize(&err)
            && let Ok(mut guard) = mtu.lock()
        {
            guard.on_send_emsgsize(pkt.wire_len, Instant::now());
        }
        return;
    }

    telemetry.tx_packets.fetch_add(1, Ordering::Relaxed);
    telemetry
        .tx_bytes
        .fetch_add(pkt.wire_len as u64, Ordering::Relaxed);
    telemetry
        .tx_plaintext_bytes
        .fetch_add(pkt.payload_len as u64, Ordering::Relaxed);
}

#[inline]
fn send_gso_with_wouldblock_retry(
    udp_state: &UdpSocketState,
    socket: &UdpSocket,
    transmit: &Transmit<'_>,
) -> io::Result<()> {
    let mut retries = 0u32;
    loop {
        match udp_state.try_send(UdpSockRef::from(socket), transmit) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && retries < 64 => {
                retries += 1;
                if retries < 16 {
                    std::hint::spin_loop();
                } else {
                    thread::yield_now();
                }
            }
            Err(err) => return Err(err),
        }
    }
}

#[inline]
fn send_with_wouldblock_retry(
    socket: &UdpSocket,
    buf: &[u8],
    dst: SocketAddr,
) -> io::Result<usize> {
    let mut retries = 0u32;
    loop {
        match socket.send_to(buf, dst) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && retries < 64 => {
                retries += 1;
                if retries < 16 {
                    std::hint::spin_loop();
                } else {
                    thread::yield_now();
                }
            }
            Err(err) => return Err(err),
        }
    }
}

#[inline]
fn is_gso_unsupported_error(err: &io::Error) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const UNSUPPORTED_CODES: [i32; 4] = [5, 22, 92, 95]; // EIO, EINVAL, ENOPROTOOPT, EOPNOTSUPP
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const UNSUPPORTED_CODES: [i32; 4] = [5, 22, 42, 45]; // EIO, EINVAL, ENOPROTOOPT, EOPNOTSUPP
    #[cfg(target_os = "windows")]
    const UNSUPPORTED_CODES: [i32; 4] = [50, 10022, 10042, 10045]; // ERROR_NOT_SUPPORTED, WSAEINVAL, WSAENOPROTOOPT, WSAEOPNOTSUPP
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "windows"
    )))]
    const UNSUPPORTED_CODES: [i32; 0] = [];

    if matches!(
        err.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    ) {
        return true;
    }

    err.raw_os_error()
        .is_some_and(|code| UNSUPPORTED_CODES.contains(&code))
}

#[inline]
fn is_emsgsize(err: &io::Error) -> bool {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const EMSGSIZE: i32 = 40;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const EMSGSIZE: i32 = 90;
    #[cfg(target_os = "windows")]
    const EMSGSIZE: i32 = 10040;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "android",
        target_os = "windows"
    )))]
    const EMSGSIZE: i32 = -1;

    err.raw_os_error() == Some(EMSGSIZE)
}

/// Monomorphized RX socket abstraction so production preserves `RecvMeta.stride`
/// across both `Blocking` and `SpinYield` modes with zero dispatch overhead, while
/// unit tests can deterministically inject `> 8,952`-byte multi-segment GRO trains.
trait UdpRecvSource {
    fn recv_batch(
        &mut self,
        bufs: &mut [IoSliceMut<'_>],
        metas: &mut [RecvMeta],
    ) -> io::Result<usize>;
    /// Waits for a datagram for up to the socket's read timeout.
    fn wait_readable(&self) -> io::Result<()> {
        Ok(())
    }
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;
}

struct SocketUdpRecvSource<'a> {
    socket: &'a UdpSocket,
    udp_state: Option<&'a UdpSocketState>,
}

impl UdpRecvSource for SocketUdpRecvSource<'_> {
    #[inline]
    fn recv_batch(
        &mut self,
        bufs: &mut [IoSliceMut<'_>],
        metas: &mut [RecvMeta],
    ) -> io::Result<usize> {
        if bufs.is_empty() || metas.is_empty() {
            return Ok(0);
        }
        if let Some(st) = self.udp_state {
            st.recv(UdpSockRef::from(self.socket), bufs, metas)
        } else {
            let (n, addr) = self.socket.recv_from(&mut bufs[0])?;
            metas[0] = RecvMeta {
                addr,
                len: n,
                stride: n,
                ecn: None,
                dst_ip: None,
            };
            Ok(1)
        }
    }

    #[inline]
    fn wait_readable(&self) -> io::Result<()> {
        wait_readable(self.socket)
    }

    #[inline]
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.socket.set_nonblocking(nonblocking)
    }
}

struct RxPacketProcessor {
    rx_cipher: MediaRxCipher,
    pool: PacketPool,
    rx_ring: Arc<BoundedRing<ReceivedPacket>>,
    telemetry: Arc<TransportTelemetry>,
    peer_addr: Arc<Mutex<SocketAddr>>,
    max_rx_burst: usize,
    allow_peer_roaming: bool,
}

struct RxLoopContext {
    socket: UdpSocket,
    udp_state: Option<Arc<UdpSocketState>>,
    processor: RxPacketProcessor,
    shutdown: Arc<AtomicBool>,
    poll_mode: PollMode,
}

impl RxLoopContext {
    fn spawn(mut self) -> Result<JoinHandle<()>, std::io::Error> {
        let batch_cap = quinn::udp::BATCH_SIZE
            .min(self.processor.max_rx_burst)
            .max(1);
        // Dedicated 64 KiB GRO receive scratch buffers allocated synchronously before spawning
        // (completely independent of `PacketPool` buffer size; zero steady-state allocations).
        let rx_scratch: Box<[u8]> =
            vec![0u8; batch_cap * RX_GRO_BUFFER_BYTES].into_boxed_slice();
        let decrypted_batch: Vec<ReceivedPacket> =
            Vec::with_capacity(self.processor.max_rx_burst);
        thread::Builder::new()
            .name("usp-udp-rx".to_owned())
            .spawn(move || {
                self.run(batch_cap, rx_scratch, decrypted_batch);
            })
    }

    fn run(
        &mut self,
        batch_cap: usize,
        mut rx_scratch: Box<[u8]>,
        mut decrypted_batch: Vec<ReceivedPacket>,
    ) {
        let mut metas = [RecvMeta::default(); quinn::udp::BATCH_SIZE];
        let mut idle_polls: u32 = 0;

        let mut source = SocketUdpRecvSource {
            socket: &self.socket,
            udp_state: self.udp_state.as_deref(),
        };

        while !self.shutdown.load(Ordering::Acquire) {
            decrypted_batch.clear();
            let drained_total = match self.poll_mode {
                PollMode::SpinYield {
                    spin_iters,
                    yield_iters,
                    idle_sleep,
                } => {
                    let drained = drain_nonblocking_burst_with(
                        &mut self.processor,
                        &mut source,
                        0,
                        batch_cap,
                        &mut rx_scratch,
                        &mut metas,
                        &mut decrypted_batch,
                    );
                    if drained == 0 {
                        idle_polls = idle_polls.saturating_add(1);
                        if idle_polls <= spin_iters {
                            std::hint::spin_loop();
                        } else if idle_polls <= spin_iters.saturating_add(yield_iters) {
                            thread::yield_now();
                        } else {
                            thread::sleep(idle_sleep);
                        }
                        continue;
                    }
                    idle_polls = 0;
                    drained
                }
                PollMode::Blocking { .. } => {
                    let drained = recv_blocking_then_burst_with(
                        &mut self.processor,
                        &mut source,
                        batch_cap,
                        &mut rx_scratch,
                        &mut metas,
                        &mut decrypted_batch,
                    );
                    if drained == 0 {
                        continue;
                    }
                    drained
                }
            };

            self.processor
                .telemetry
                .rx_batches
                .fetch_add(1, Ordering::Relaxed);
            self.processor
                .telemetry
                .rx_max_batch_size
                .fetch_max(drained_total as u64, Ordering::Relaxed);

            if !decrypted_batch.is_empty() {
                let dropped = self.processor.rx_ring.try_push_batch(&mut decrypted_batch);
                if dropped > 0 {
                    self.processor
                        .telemetry
                        .rx_queue_drops
                        .fetch_add(dropped as u64, Ordering::Relaxed);
                }
            }
        }
    }
}

fn recv_blocking_then_burst_with<R: UdpRecvSource>(
    processor: &mut RxPacketProcessor,
    source: &mut R,
    batch_cap: usize,
    rx_scratch: &mut [u8],
    metas: &mut [RecvMeta; quinn::udp::BATCH_SIZE],
    decrypted_batch: &mut Vec<ReceivedPacket>,
) -> usize {
    // Wait blockingly (honoring `SO_RCVTIMEO`) for a single datagram or GRO train via
    // `UdpSocketState::recv` with `to_read = 1` so Linux `recvmmsg` never stalls waiting
    // for a full batch, while preserving `RecvMeta.stride` and full 64 KiB GRO capacity.
    if source.wait_readable().is_err() {
        return 0;
    }
    let Some(first_drained) =
        recv_batch_with(processor, source, 1, rx_scratch, metas, decrypted_batch)
    else {
        return 0;
    };
    if first_drained == 0 {
        return 0;
    }
    let mut drained = first_drained;
    if drained < processor.max_rx_burst && source.set_nonblocking(true).is_ok() {
        drained += drain_nonblocking_burst_with(
            processor,
            source,
            drained,
            batch_cap,
            rx_scratch,
            metas,
            decrypted_batch,
        );
        let _ = source.set_nonblocking(false);
    }
    drained
}

fn drain_nonblocking_burst_with<R: UdpRecvSource>(
    processor: &mut RxPacketProcessor,
    source: &mut R,
    initial: usize,
    batch_cap: usize,
    rx_scratch: &mut [u8],
    metas: &mut [RecvMeta; quinn::udp::BATCH_SIZE],
    decrypted_batch: &mut Vec<ReceivedPacket>,
) -> usize {
    let mut drained = 0usize;
    while initial + drained < processor.max_rx_burst {
        let remaining = processor.max_rx_burst - (initial + drained);
        let to_read = remaining.min(batch_cap).min(quinn::udp::BATCH_SIZE);
        if to_read == 0 {
            break;
        }
        let Some(n) = recv_batch_with(
            processor,
            source,
            to_read,
            rx_scratch,
            metas,
            decrypted_batch,
        ) else {
            break;
        };
        drained += n;
    }
    drained
}

fn recv_batch_with<R: UdpRecvSource>(
    processor: &mut RxPacketProcessor,
    source: &mut R,
    to_read: usize,
    rx_scratch: &mut [u8],
    metas: &mut [RecvMeta; quinn::udp::BATCH_SIZE],
    decrypted_batch: &mut Vec<ReceivedPacket>,
) -> Option<usize> {
    let recv_res = {
        let mut io_slices: [IoSliceMut<'_>; quinn::udp::BATCH_SIZE] =
            std::array::from_fn(|_| IoSliceMut::new(&mut []));
        let (chunks, _) = rx_scratch.as_chunks_mut::<RX_GRO_BUFFER_BYTES>();
        for (slot, chunk) in io_slices[..to_read].iter_mut().zip(chunks.iter_mut()) {
            *slot = IoSliceMut::new(chunk);
        }
        source.recv_batch(&mut io_slices[..to_read], &mut metas[..to_read])
    };

    match recv_res {
        Ok(n) if n > 0 => {
            let recv_at = Instant::now();
            let count = n.min(to_read);
            let mut total_segments = 0usize;
            let (chunks, _) = rx_scratch.as_chunks::<RX_GRO_BUFFER_BYTES>();
            for (chunk, meta) in chunks.iter().take(count).zip(metas[..count].iter()) {
                total_segments += processor.unpack_rx_buffer(chunk, meta, recv_at, decrypted_batch);
            }
            Some(total_segments.max(count))
        }
        Err(err) if err.kind() == io::ErrorKind::Interrupted => Some(0),
        Ok(_) | Err(_) => None,
    }
}

impl RxPacketProcessor {
    #[inline]
    fn push_decrypted(&self, received: ReceivedPacket, decrypted_batch: &mut Vec<ReceivedPacket>) {
        if decrypted_batch.len() == decrypted_batch.capacity() && !decrypted_batch.is_empty() {
            let dropped = self.rx_ring.try_push_batch(decrypted_batch);
            if dropped > 0 {
                self.telemetry
                    .rx_queue_drops
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
        }
        decrypted_batch.push(received);
    }

    fn unpack_rx_buffer(
        &mut self,
        raw_buf: &[u8],
        meta: &RecvMeta,
        recv_at: Instant,
        decrypted_batch: &mut Vec<ReceivedPacket>,
    ) -> usize {
        let total = meta.len.min(raw_buf.len());
        if total == 0 {
            return 0;
        }
        let stride = if meta.stride > 0 && meta.stride < total {
            meta.stride
        } else {
            total
        };
        let segment_count = total.div_ceil(stride);

        if !self.allow_peer_roaming
            && let Ok(guard) = self.peer_addr.lock()
            && *guard != meta.addr
        {
            self.telemetry
                .rx_decrypt_failures
                .fetch_add(segment_count as u64, Ordering::Relaxed);
            return segment_count;
        }

        let mut offset = 0usize;
        while offset < total {
            let seg_len = (total - offset).min(stride);
            let seg = &raw_buf[offset..offset + seg_len];
            offset += seg_len;

            if seg_len < USP_CRYPTO_OVERHEAD
                || seg_len > self.pool.buf_size()
                || (seg[0] >> 4) != USP_VERSION
            {
                self.telemetry
                    .rx_decrypt_failures
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }

            let Some(mut seg_buf) = self.pool.try_acquire() else {
                let dropped = 1 + (total - offset).div_ceil(stride);
                self.telemetry
                    .rx_queue_drops
                    .fetch_add(dropped as u64, Ordering::Relaxed);
                break;
            };
            seg_buf.as_full_mut()[..seg_len].copy_from_slice(seg);
            if let Some(received) =
                self.open_validated_datagram(seg_buf, seg_len, meta.addr, recv_at)
            {
                self.push_decrypted(received, decrypted_batch);
            }
        }
        segment_count
    }

    #[inline]
    fn open_validated_datagram(
        &mut self,
        mut pkt: PacketBuf,
        wire_len: usize,
        src: SocketAddr,
        recv_at: Instant,
    ) -> Option<ReceivedPacket> {
        match self
            .rx_cipher
            .open_in_place(&mut pkt.as_full_mut()[..wire_len])
        {
            Ok(payload_len) => {
                pkt.set_len(USP_HEADER_LEN + payload_len);
                if self.allow_peer_roaming
                    && let Ok(mut guard) = self.peer_addr.lock()
                    && *guard != src
                {
                    *guard = src;
                }
                self.telemetry.rx_packets.fetch_add(1, Ordering::Relaxed);
                self.telemetry
                    .rx_bytes
                    .fetch_add(wire_len as u64, Ordering::Relaxed);
                self.telemetry
                    .rx_plaintext_bytes
                    .fetch_add(payload_len as u64, Ordering::Relaxed);
                Some(ReceivedPacket {
                    buf: pkt,
                    from: src,
                    recv_at,
                })
            }
            Err(CryptoError::ReplayDetected { .. }) => {
                self.telemetry
                    .rx_replay_drops
                    .fetch_add(1, Ordering::Relaxed);
                None
            }
            Err(_) => {
                self.telemetry
                    .rx_decrypt_failures
                    .fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{CipherSuite, SessionRole, WireHeader};

    #[test]
    fn microsecond_pacer_enforces_target_rate() {
        let pacer = MicrosecondPacer::new(80_000_000, 0); // 80 Mbps = 10 MB/s -> 1000B takes 100us
        let t0 = Instant::now();
        let d0 = pacer.pace_delay(1000, t0);
        let d1 = pacer.pace_delay(1000, t0);
        let d2 = pacer.pace_delay(1000, t0);
        assert_eq!(d0, Duration::ZERO);
        assert_eq!(d1, Duration::from_micros(100));
        assert_eq!(d2, Duration::from_micros(200));
    }

    #[test]
    fn rtt_tracker_percentiles_exact() {
        let tracker = RttTracker::new();
        for us in 1u32..=100 {
            tracker.record_us(us);
        }
        let stats = tracker.stats();
        assert_eq!(stats.sample_count, 100);
        assert_eq!(stats.min_us, 1);
        assert_eq!(stats.p50_us, 50);
        assert_eq!(stats.p99_us, 99);
        assert_eq!(stats.max_us, 100);
    }

    #[test]
    fn udp_transport_bidirectional_blocking_and_spinyield_roundtrip() {
        for mode in [
            PollMode::default(),
            PollMode::Blocking {
                poll_timeout: Duration::from_millis(5),
            },
        ] {
            let exporter = [0x77u8; 32];
            let session_id = b"udp-loopback-unit";
            let c_cipher = MediaCipher::from_exporter_secret(
                &exporter,
                session_id,
                SessionRole::Initiator,
                CipherSuite::Aes128Gcm,
            )
            .unwrap();
            let s_cipher = MediaCipher::from_exporter_secret(
                &exporter,
                session_id,
                SessionRole::Responder,
                CipherSuite::Aes128Gcm,
            )
            .unwrap();

            let mut s_cfg = UdpTransportConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                "127.0.0.1:1".parse().unwrap(),
            );
            s_cfg.poll_mode = mode;
            s_cfg.allow_peer_roaming = true;
            let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

            let mut c_cfg =
                UdpTransportConfig::new("127.0.0.1:0".parse().unwrap(), server.local_addr());
            c_cfg.poll_mode = mode;
            let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();

            let mut pkt = client.pool().try_acquire().unwrap();
            let hdr = WireHeader {
                packet_type: 0,
                stream_id: 1,
                packet_seq: 1,
                frame_id: 10,
                ..WireHeader::default()
            };
            hdr.encode_into(pkt.as_full_mut()).unwrap();
            let msg = b"hello-raw-udp-media";
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + msg.len()].copy_from_slice(msg);
            pkt.set_len(USP_HEADER_LEN + msg.len());
            client.send_packet(pkt).unwrap();

            let rx = server
                .recv_packet_timeout(Duration::from_secs(1))
                .unwrap()
                .expect("server received packet");
            assert_eq!(rx.payload(), msg);
            assert_eq!(rx.from, client.local_addr());

            // Reply back to client (peer_addr updated via authenticated roaming).
            let mut reply = server.pool().try_acquire().unwrap();
            hdr.encode_into(reply.as_full_mut()).unwrap();
            let pong = b"pong-raw-udp-media";
            reply.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + pong.len()].copy_from_slice(pong);
            reply.set_len(USP_HEADER_LEN + pong.len());
            server.send_packet(reply).unwrap();

            let c_rx = client
                .recv_packet_timeout(Duration::from_secs(1))
                .unwrap()
                .expect("client received reply");
            assert_eq!(c_rx.payload(), pong);

            client.shutdown();
            server.shutdown();
        }
    }

    #[test]
    fn gro_buffer_unpacks_multiple_segments_without_realloc() {
        let exporter = [0x44u8; 32];
        let session_id = b"gro-unpack-unit";
        let tx_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let (_, rx_cipher) = MediaCipher::from_exporter_secret(
            &exporter,
            session_id,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap()
        .split();

        let peer: SocketAddr = "127.0.0.1:42424".parse().unwrap();
        let pool = PacketPool::jumbo(16);
        let rx_ring = Arc::new(BoundedRing::with_capacity(16));
        let telemetry = Arc::new(TransportTelemetry::new());
        let mut processor = RxPacketProcessor {
            rx_cipher,
            pool: pool.clone(),
            rx_ring: Arc::clone(&rx_ring),
            telemetry: Arc::clone(&telemetry),
            peer_addr: Arc::new(Mutex::new(peer)),
            max_rx_burst: RX_BURST_MAX,
            allow_peer_roaming: false,
        };

        // Pack 3 sealed USP packets into a GRO receive scratch buffer (2 full-stride + 1 shorter tail).
        let stride = 128usize;
        let full_payload_len = stride - USP_CRYPTO_OVERHEAD;
        let tail_payload_len = 40usize;
        let mut gro_buf = vec![0u8; RX_GRO_BUFFER_BYTES];

        let mut offset = 0usize;
        let expected_payloads: [Vec<u8>; 3] = [
            vec![0x11u8; full_payload_len],
            vec![0x22u8; full_payload_len],
            vec![0x33u8; tail_payload_len],
        ];
        for (idx, payload) in expected_payloads.iter().enumerate() {
            let mut seg = vec![0u8; stride];
            WireHeader {
                packet_seq: (idx as u16) + 1,
                frame_id: (idx as u32) + 1,
                ..WireHeader::default()
            }
            .encode_into(&mut seg)
            .unwrap();
            seg[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(payload);
            let wire_len = tx_cipher.seal_in_place(&mut seg, payload.len()).unwrap();
            gro_buf[offset..offset + wire_len].copy_from_slice(&seg[..wire_len]);
            offset += wire_len;
        }

        let meta = RecvMeta {
            addr: peer,
            len: offset,
            stride,
            ecn: None,
            dst_ip: None,
        };

        // Use a tiny pre-allocated batch capacity (2) to also prove flush-before-push avoids realloc.
        let mut decrypted_batch = Vec::with_capacity(2);
        let initial_cap = decrypted_batch.capacity();
        let unpacked =
            processor.unpack_rx_buffer(&gro_buf, &meta, Instant::now(), &mut decrypted_batch);
        assert_eq!(unpacked, 3);
        assert_eq!(
            decrypted_batch.capacity(),
            initial_cap,
            "GRO unpack must never reallocate decrypted_batch"
        );
        let _ = rx_ring.try_push_batch(&mut decrypted_batch);

        let mut delivered = Vec::new();
        while let Some(pkt) = rx_ring.try_pop() {
            delivered.push(pkt);
        }
        assert_eq!(delivered.len(), 3);
        for (pkt, expected) in delivered.iter().zip(expected_payloads.iter()) {
            assert_eq!(pkt.payload(), expected.as_slice());
        }
        assert_eq!(telemetry.snapshot().rx_packets, 3);
        assert_eq!(telemetry.snapshot().rx_decrypt_failures, 0);
    }

    #[test]
    fn non_peer_source_rejected_when_roaming_disabled_and_allowed_when_enabled() {
        let exporter = [0x88u8; 32];
        let session_id = b"peer-filter-unit";
        let make_pair = |allow_roaming: bool| {
            let c_cipher = MediaCipher::from_exporter_secret(
                &exporter,
                session_id,
                SessionRole::Initiator,
                CipherSuite::Aes128Gcm,
            )
            .unwrap();
            let s_cipher = MediaCipher::from_exporter_secret(
                &exporter,
                session_id,
                SessionRole::Responder,
                CipherSuite::Aes128Gcm,
            )
            .unwrap();
            let mut s_cfg = UdpTransportConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                "127.0.0.1:1".parse().unwrap(),
            );
            s_cfg.allow_peer_roaming = allow_roaming;
            let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

            let c_cfg =
                UdpTransportConfig::new("127.0.0.1:0".parse().unwrap(), server.local_addr());
            let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();
            server.set_peer_addr(client.local_addr());
            (client, server)
        };

        // Case 1: allow_peer_roaming == false -> valid ciphertext from wrong source port is rejected.
        let (client, server) = make_pair(false);
        let rogue_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dup_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            session_id,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let mut raw = [0u8; 64];
        WireHeader {
            packet_seq: 1,
            frame_id: 1,
            ..WireHeader::default()
        }
        .encode_into(&mut raw)
        .unwrap();
        raw[USP_HEADER_LEN..USP_HEADER_LEN + 7].copy_from_slice(b"spoofed");
        let wire_len = dup_cipher.seal_in_place(&mut raw, 7).unwrap();
        rogue_sock
            .send_to(&raw[..wire_len], server.local_addr())
            .unwrap();

        assert!(
            server
                .recv_packet_timeout(Duration::from_millis(30))
                .unwrap()
                .is_none(),
            "packet from non-peer source must be rejected when allow_peer_roaming == false"
        );
        assert!(server.telemetry().rx_decrypt_failures >= 1);
        assert_eq!(server.peer_addr(), client.local_addr());

        // Same packet_seq=1 from legitimate peer still succeeds (rejected non-peer did NOT consume replay slot).
        let mut legit = client.pool().try_acquire().unwrap();
        WireHeader {
            packet_seq: 1,
            frame_id: 1,
            ..WireHeader::default()
        }
        .encode_into(legit.as_full_mut())
        .unwrap();
        legit.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 5].copy_from_slice(b"legit");
        legit.set_len(USP_HEADER_LEN + 5);
        client.send_packet(legit).unwrap();
        let got = server
            .recv_packet_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("legitimate peer accepted");
        assert_eq!(got.payload(), b"legit");
        client.shutdown();
        server.shutdown();

        // Case 2: allow_peer_roaming == true -> authenticated packet from new source roams peer_addr.
        let (client2, server2) = make_pair(true);
        let roamed_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let roamed_addr = roamed_sock.local_addr().unwrap();
        roamed_sock
            .send_to(&raw[..wire_len], server2.local_addr())
            .unwrap();
        let roamed_pkt = server2
            .recv_packet_timeout(Duration::from_secs(1))
            .unwrap()
            .expect("authenticated roaming packet accepted");
        assert_eq!(roamed_pkt.payload(), b"spoofed");
        assert_eq!(roamed_pkt.from, roamed_addr);
        assert_eq!(server2.peer_addr(), roamed_addr);
        client2.shutdown();
        server2.shutdown();
    }

    #[test]
    fn priority_tx_queue_strict_ordering_and_urgent_reserve() {
        let q = PriorityTxQueue::<u32>::with_capacity(16);
        // Fill bulk queue to capacity.
        for i in 0..16 {
            q.try_push(TxPriority::Bulk, 1000 + i).unwrap();
        }
        assert!(q.try_push(TxPriority::Bulk, 9999).is_err());

        // Urgent and interactive queues remain available even when bulk is saturated.
        q.try_push(TxPriority::Interactive, 200).unwrap();
        q.try_push(TxPriority::Urgent, 10).unwrap();
        q.try_push(TxPriority::Urgent, 11).unwrap();

        assert_eq!(q.try_pop(), Some(10));
        assert_eq!(q.try_pop(), Some(11));
        assert_eq!(q.try_pop(), Some(200));
        assert_eq!(q.try_pop(), Some(1000));
    }

    #[test]
    fn udp_urgent_audio_and_cursor_preempt_paced_video_burst() {
        #[derive(Debug)]
        struct SlowVideoPacer(Duration);
        impl PacerHook for SlowVideoPacer {
            fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
                self.0
            }
        }

        let exporter = [0x61u8; 32];
        let sid = b"priority-preempt-sid";
        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let s_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        let s_cfg = UdpTransportConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            SocketAddr::from(([127, 0, 0, 1], 9)),
        );
        let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

        let mut c_cfg =
            UdpTransportConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)), server.local_addr());
        // 80 ms per video packet -> 4 video packets would take ~320 ms if FIFO blocked.
        c_cfg.pacer = Arc::new(SlowVideoPacer(Duration::from_millis(80)));
        let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();
        server.set_peer_addr(client.local_addr());

        // Enqueue 4 paced VideoSlice (type 0) packets first.
        for seq in 1u16..=4 {
            let mut pkt = client.pool().try_acquire().unwrap();
            WireHeader {
                packet_type: 0,
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 5].copy_from_slice(b"video");
            pkt.set_len(USP_HEADER_LEN + 5);
            client.send_packet(pkt).unwrap();
        }

        // Wait briefly so the TX thread enters pacing wait on video packet #1,
        // then enqueue an urgent AudioFrame (type 5) with the next monotonic packet_seq (5).
        thread::sleep(Duration::from_millis(5));
        let t0 = Instant::now();
        let mut audio = client.pool().try_acquire().unwrap();
        WireHeader {
            packet_type: 5,
            packet_seq: 5,
            frame_id: 5,
            ..WireHeader::default()
        }
        .encode_into(audio.as_full_mut())
        .unwrap();
        audio.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 5].copy_from_slice(b"audio");
        audio.set_len(USP_HEADER_LEN + 5);
        client.send_packet(audio).unwrap();

        // The urgent audio packet must arrive well before the 80ms video pacing wait finishes!
        let first = server
            .recv_packet_timeout(Duration::from_millis(50))
            .unwrap()
            .expect("urgent audio packet preempted paced video burst");
        assert_eq!(first.payload(), b"audio");
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "urgent audio should bypass pacer and wake TX thread immediately"
        );

        client.shutdown();
        server.shutdown();
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PlannedBatch {
        dst: SocketAddr,
        segment_size: usize,
        packet_lengths: Vec<usize>,
        use_gso: bool,
    }

    fn plan_batches(
        packets: &[(SocketAddr, usize)],
        max_gso: usize,
        max_payload_bytes: usize,
    ) -> Vec<PlannedBatch> {
        let mut planner = GsoBatchPlanner::new(max_gso, max_payload_bytes);
        let mut current_lens = Vec::new();
        let mut out = Vec::new();

        let flush_planned = |planner: &mut GsoBatchPlanner,
                             current_lens: &mut Vec<usize>,
                             out: &mut Vec<PlannedBatch>| {
            if current_lens.is_empty() {
                planner.reset();
                return;
            }
            out.push(PlannedBatch {
                dst: planner.dst().expect("non-empty batch has destination"),
                segment_size: planner.segment_size(),
                packet_lengths: std::mem::take(current_lens),
                use_gso: planner.should_use_gso(),
            });
            planner.reset();
        };

        for &(dst, len) in packets {
            if !planner.can_push(dst, len) {
                flush_planned(&mut planner, &mut current_lens, &mut out);
            }
            planner.push(dst, len);
            current_lens.push(len);
            if planner.is_full() {
                flush_planned(&mut planner, &mut current_lens, &mut out);
            }
        }
        flush_planned(&mut planner, &mut current_lens, &mut out);
        out
    }

    #[test]
    fn gso_batch_planner_groups_uniform_chunks_shorter_tail_and_splits_correctly() {
        let dst_a: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let dst_b: SocketAddr = "127.0.0.1:5001".parse().unwrap();

        // 1. Uniform chunks + shorter tail closes batch; next packet starts a fresh batch.
        let batches = plan_batches(
            &[(dst_a, 1452), (dst_a, 1452), (dst_a, 600), (dst_a, 1452)],
            64,
            MAX_GSO_PAYLOAD_BYTES,
        );
        assert_eq!(
            batches,
            vec![
                PlannedBatch {
                    dst: dst_a,
                    segment_size: 1452,
                    packet_lengths: vec![1452, 1452, 600],
                    use_gso: true,
                },
                PlannedBatch {
                    dst: dst_a,
                    segment_size: 1452,
                    packet_lengths: vec![1452],
                    use_gso: false,
                },
            ]
        );

        // 2. Two consecutive shorter packets after a large packet: first closes batch, second starts new.
        let batches = plan_batches(
            &[(dst_a, 1452), (dst_a, 600), (dst_a, 600)],
            64,
            MAX_GSO_PAYLOAD_BYTES,
        );
        assert_eq!(
            batches,
            vec![
                PlannedBatch {
                    dst: dst_a,
                    segment_size: 1452,
                    packet_lengths: vec![1452, 600],
                    use_gso: true,
                },
                PlannedBatch {
                    dst: dst_a,
                    segment_size: 600,
                    packet_lengths: vec![600],
                    use_gso: false,
                },
            ]
        );

        // 3. Different destinations split batches cleanly.
        let batches = plan_batches(
            &[(dst_a, 1200), (dst_a, 1200), (dst_b, 1200), (dst_b, 1200)],
            64,
            MAX_GSO_PAYLOAD_BYTES,
        );
        assert_eq!(
            batches,
            vec![
                PlannedBatch {
                    dst: dst_a,
                    segment_size: 1200,
                    packet_lengths: vec![1200, 1200],
                    use_gso: true,
                },
                PlannedBatch {
                    dst: dst_b,
                    segment_size: 1200,
                    packet_lengths: vec![1200, 1200],
                    use_gso: true,
                },
            ]
        );

        // 4. Length increase splits batch cleanly (single-packet bypass for the short lead packet).
        let batches = plan_batches(
            &[(dst_a, 500), (dst_a, 1452), (dst_a, 1452)],
            64,
            MAX_GSO_PAYLOAD_BYTES,
        );
        assert_eq!(
            batches,
            vec![
                PlannedBatch {
                    dst: dst_a,
                    segment_size: 500,
                    packet_lengths: vec![500],
                    use_gso: false,
                },
                PlannedBatch {
                    dst: dst_a,
                    segment_size: 1452,
                    packet_lengths: vec![1452, 1452],
                    use_gso: true,
                },
            ]
        );
    }

    #[test]
    fn gso_batch_planner_enforces_bypass_and_capacity_limits() {
        let dst_a: SocketAddr = "127.0.0.1:5000".parse().unwrap();

        // Single-packet bypass.
        let batches = plan_batches(&[(dst_a, 1452)], 64, MAX_GSO_PAYLOAD_BYTES);
        assert_eq!(batches.len(), 1);
        assert!(!batches[0].use_gso);

        // max_gso == 1 bypasses GSO for every packet even when identical.
        let batches = plan_batches(
            &[(dst_a, 1452), (dst_a, 1452), (dst_a, 1452)],
            1,
            MAX_GSO_PAYLOAD_BYTES,
        );
        assert_eq!(batches.len(), 3);
        assert!(
            batches
                .iter()
                .all(|b| !b.use_gso && b.packet_lengths == [1452])
        );

        // Segment count cap (`max_gso == 3`) splits 7 identical packets into [3, 3, 1].
        let seven = [(dst_a, 1200); 7];
        let batches = plan_batches(&seven, 3, MAX_GSO_PAYLOAD_BYTES);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].packet_lengths.len(), 3);
        assert!(batches[0].use_gso);
        assert_eq!(batches[1].packet_lengths.len(), 3);
        assert!(batches[1].use_gso);
        assert_eq!(batches[2].packet_lengths.len(), 1);
        assert!(!batches[2].use_gso);

        // Total byte cap (`MAX_GSO_PAYLOAD_BYTES`) splits jumbo 8952B packets at 6 segments (53712B).
        let jumbo_eight = [(dst_a, LAN_JUMBO_MTU_BYTES); 8];
        let batches = plan_batches(&jumbo_eight, 64, MAX_GSO_PAYLOAD_BYTES);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].packet_lengths.len(), 6);
        assert!(batches[0].use_gso);
        assert_eq!(batches[1].packet_lengths.len(), 2);
        assert!(batches[1].use_gso);

        // Zero-length packet guard never produces a GSO transmit with segment_size == 0.
        let batches = plan_batches(
            &[(dst_a, 0), (dst_a, 0), (dst_a, 64)],
            64,
            MAX_GSO_PAYLOAD_BYTES,
        );
        assert!(batches.iter().all(|b| !b.use_gso));
    }

    #[derive(Debug, Clone)]
    struct RecordedGsoCall {
        destination: SocketAddr,
        segment_size: Option<usize>,
        contents: Vec<u8>,
        ecn_is_none: bool,
        src_ip_is_none: bool,
        sent_at: Instant,
    }

    enum MockGsoBehavior {
        DeliverViaSocket,
        SilentBlackhole,
        DeliverFirstSegmentOnly,
        FailAndDropMaxGso {
            err_kind: io::ErrorKind,
            raw_os_error: Option<i32>,
            next_max_gso: usize,
        },
    }

    struct MockGsoSender {
        socket: UdpSocket,
        max_gso: AtomicUsize,
        behavior: Mutex<MockGsoBehavior>,
        gso_calls: Mutex<Vec<RecordedGsoCall>>,
        single_calls: AtomicUsize,
        single_sent_at: Mutex<Vec<Instant>>,
        single_emsgsize_above: Option<usize>,
    }

    impl MockGsoSender {
        fn new(max_gso: usize, behavior: MockGsoBehavior) -> Self {
            Self {
                socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
                max_gso: AtomicUsize::new(max_gso),
                behavior: Mutex::new(behavior),
                gso_calls: Mutex::new(Vec::new()),
                single_calls: AtomicUsize::new(0),
                single_sent_at: Mutex::new(Vec::new()),
                single_emsgsize_above: None,
            }
        }

        fn make_emsgsize_error() -> io::Error {
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            const CODE: i32 = 40;
            #[cfg(any(target_os = "linux", target_os = "android"))]
            const CODE: i32 = 90;
            #[cfg(target_os = "windows")]
            const CODE: i32 = 10040;
            io::Error::from_raw_os_error(CODE)
        }
    }

    impl GsoSender for MockGsoSender {
        fn max_gso_segments(&self) -> usize {
            self.max_gso.load(Ordering::Acquire)
        }

        fn try_send_gso(&self, transmit: &Transmit<'_>) -> io::Result<()> {
            self.gso_calls.lock().unwrap().push(RecordedGsoCall {
                destination: transmit.destination,
                segment_size: transmit.segment_size,
                contents: transmit.contents.to_vec(),
                ecn_is_none: transmit.ecn.is_none(),
                src_ip_is_none: transmit.src_ip.is_none(),
                sent_at: Instant::now(),
            });
            let guard = self.behavior.lock().unwrap();
            match *guard {
                MockGsoBehavior::DeliverViaSocket => {
                    let seg = transmit.segment_size.unwrap_or(transmit.contents.len());
                    for chunk in transmit.contents.chunks(seg) {
                        self.socket.send_to(chunk, transmit.destination)?;
                    }
                    Ok(())
                }
                MockGsoBehavior::SilentBlackhole => {
                    // Simulate a broken NIC/VPN/WFP filter that returns Ok(()) while silently
                    // dropping every coalesced GSO segment.
                    Ok(())
                }
                MockGsoBehavior::DeliverFirstSegmentOnly => {
                    // Simulate a driver that transmits only segment 0 and silently drops the rest.
                    let seg = transmit.segment_size.unwrap_or(transmit.contents.len());
                    if let Some(first) = transmit.contents.chunks(seg).next() {
                        self.socket.send_to(first, transmit.destination)?;
                    }
                    Ok(())
                }
                MockGsoBehavior::FailAndDropMaxGso {
                    err_kind,
                    raw_os_error,
                    next_max_gso,
                } => {
                    self.max_gso.store(next_max_gso, Ordering::Release);
                    Err(raw_os_error
                        .map_or_else(|| io::Error::from(err_kind), io::Error::from_raw_os_error))
                }
            }
        }

        fn send_single(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize> {
            self.single_calls.fetch_add(1, Ordering::Relaxed);
            self.single_sent_at.lock().unwrap().push(Instant::now());
            if let Some(limit) = self.single_emsgsize_above
                && buf.len() > limit
            {
                return Err(Self::make_emsgsize_error());
            }
            send_with_wouldblock_retry(&self.socket, buf, dst)
        }
    }

    fn make_tx_job(
        pool: &PacketPool,
        dst: SocketAddr,
        packet_type: u8,
        seq: u16,
        payload: &[u8],
    ) -> TxJob {
        let mut buf = pool.try_acquire().expect("pool buffer available");
        WireHeader {
            packet_type,
            stream_id: 1,
            packet_seq: seq,
            frame_id: u32::from(seq),
            ..WireHeader::default()
        }
        .encode_into(buf.as_full_mut())
        .unwrap();
        buf.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(payload);
        buf.set_len(USP_HEADER_LEN + payload.len());
        let priority = classify_usp_packet_priority(buf.as_slice());
        let bypass_pacer = usp_packet_bypasses_pacer(buf.as_slice());
        TxJob {
            buf,
            dst,
            priority,
            bypass_pacer,
        }
    }

    fn make_test_cipher_pair(exporter: &[u8; 32], sid: &[u8]) -> (MediaTxCipher, MediaRxCipher) {
        let (tx, _) = MediaCipher::from_exporter_secret(
            exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap()
        .split();
        let (_, rx) = MediaCipher::from_exporter_secret(
            exporter,
            sid,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap()
        .split();
        (tx, rx)
    }

    #[test]
    fn gso_tx_batch_coalesces_without_realloc_and_preserves_telemetry() {
        let (mut tx_cipher, mut peer_rx) = make_test_cipher_pair(&[0x31u8; 32], b"gso-happy-path");

        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::DeliverViaSocket);
        let pool = PacketPool::jumbo(32);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(32);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);
        let initial_gso_cap = gso_batch.gso_buf.capacity();
        let initial_pending_cap = gso_batch.pending.capacity();

        // Build burst: 1 urgent audio packet + 3 uniform 1000B bulk packets + 1 shorter 400B tail.
        let mut batch = Vec::with_capacity(TX_BATCH_MAX);
        let expected_payloads: Vec<Vec<u8>> = vec![
            vec![0xA0u8; 64],   // urgent audio
            vec![0xB1u8; 1000], // bulk 1
            vec![0xB2u8; 1000], // bulk 2
            vec![0xB3u8; 1000], // bulk 3
            vec![0xB4u8; 400],  // bulk shorter tail
        ];
        batch.push(make_tx_job(&pool, dst, 5, 1, &expected_payloads[0]));
        for (i, payload) in expected_payloads[1..].iter().enumerate() {
            batch.push(make_tx_job(&pool, dst, 0, (i as u16) + 2, payload));
        }

        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
        );

        // Zero steady-state reallocations on scratch buffers.
        assert_eq!(gso_batch.gso_buf.capacity(), initial_gso_cap);
        assert_eq!(gso_batch.pending.capacity(), initial_pending_cap);

        // Urgent packet bypassed GSO as singleton; 4 bulk packets (3x1032B + 432B tail) coalesced into 1 GSO call.
        assert_eq!(sender.single_calls.load(Ordering::Relaxed), 1);
        let calls = sender.gso_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].destination, dst);
        assert_eq!(calls[0].segment_size, Some(1000 + USP_CRYPTO_OVERHEAD));
        assert!(calls[0].ecn_is_none);
        assert!(calls[0].src_ip_is_none);
        assert_eq!(
            calls[0].contents.len(),
            3 * (1000 + USP_CRYPTO_OVERHEAD) + (400 + USP_CRYPTO_OVERHEAD)
        );
        drop(calls);

        // Exact telemetry accounting.
        let snap = telemetry.snapshot();
        let expected_plain: usize = expected_payloads.iter().map(Vec::len).sum();
        let expected_wire: usize = expected_payloads
            .iter()
            .map(|p| p.len() + USP_CRYPTO_OVERHEAD)
            .sum();
        assert_eq!(snap.tx_packets, expected_payloads.len() as u64);
        assert_eq!(snap.tx_plaintext_bytes, expected_plain as u64);
        assert_eq!(snap.tx_bytes, expected_wire as u64);
        assert_eq!(snap.tx_errors, 0);

        // All 5 packets arrived intact and decrypt cleanly in order.
        let mut rx_buf = vec![0u8; 2048];
        for expected in &expected_payloads {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let opened = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            assert_eq!(
                &rx_buf[USP_HEADER_LEN..USP_HEADER_LEN + opened],
                expected.as_slice()
            );
        }
    }

    fn assert_decrypted_payloads(
        rx_sock: &UdpSocket,
        peer_rx: &mut MediaRxCipher,
        expected: &[&[u8]],
        label: &str,
    ) {
        let mut rx_buf = vec![0u8; 2048];
        for &payload in expected {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let opened = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            assert_eq!(
                &rx_buf[USP_HEADER_LEN..USP_HEADER_LEN + opened],
                payload,
                "{label}"
            );
        }
    }

    fn run_gso_fallback_case(
        label: &str,
        err_kind: io::ErrorKind,
        next_os_max_gso: usize,
        expected_refreshed: usize,
    ) {
        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0x52u8; 32], b"gso-fallback-unit");

        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(
            64,
            MockGsoBehavior::FailAndDropMaxGso {
                err_kind,
                raw_os_error: None,
                next_max_gso: next_os_max_gso,
            },
        );
        let pool = PacketPool::jumbo(32);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(32);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        // Burst 1: 4 uniform 1100B packets + 1 shorter 300B tail -> GSO fails, falls back to send_single.
        let payloads_1: Vec<Vec<u8>> = vec![
            vec![0x11u8; 1100],
            vec![0x22u8; 1100],
            vec![0x33u8; 1100],
            vec![0x44u8; 1100],
            vec![0x55u8; 300],
        ];
        let mut batch1: Vec<TxJob> = payloads_1
            .iter()
            .enumerate()
            .map(|(i, p)| make_tx_job(&pool, dst, 0, (i as u16) + 1, p))
            .collect();
        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut batch1,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
        );

        assert_eq!(gso_batch.planner.max_gso(), expected_refreshed, "{label}");
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 1, "{label}");
        assert_eq!(
            sender.single_calls.load(Ordering::Relaxed),
            payloads_1.len(),
            "{label}: all packets must fall back to send_single"
        );

        // Burst 2: switch mock to succeed; if max_gso dropped to 1, GSO must NOT be retried.
        *sender.behavior.lock().unwrap() = MockGsoBehavior::DeliverViaSocket;
        let payloads_2: Vec<Vec<u8>> = vec![vec![0x66u8; 1100]; 6];
        let mut batch2: Vec<TxJob> = payloads_2
            .iter()
            .enumerate()
            .map(|(i, p)| make_tx_job(&pool, dst, 0, (i as u16) + 10, p))
            .collect();
        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut batch2,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
        );

        let expected_gso_calls = if expected_refreshed == 1 { 1 } else { 3 };
        assert_eq!(
            sender.gso_calls.lock().unwrap().len(),
            expected_gso_calls,
            "{label}"
        );

        // Verify telemetry totals and intact decryption of every packet across both bursts.
        let all_payloads: Vec<&[u8]> = payloads_1
            .iter()
            .chain(payloads_2.iter())
            .map(Vec::as_slice)
            .collect();
        let expected_plain: usize = all_payloads.iter().map(|p| p.len()).sum();
        let expected_wire: usize = all_payloads
            .iter()
            .map(|p| p.len() + USP_CRYPTO_OVERHEAD)
            .sum();
        let snap = telemetry.snapshot();
        assert_eq!(snap.tx_packets, all_payloads.len() as u64, "{label}");
        assert_eq!(snap.tx_plaintext_bytes, expected_plain as u64, "{label}");
        assert_eq!(snap.tx_bytes, expected_wire as u64, "{label}");
        assert_eq!(snap.tx_errors, 0, "{label}");
        assert_decrypted_payloads(&rx_sock, &mut peer_rx, &all_payloads, label);
    }

    #[test]
    fn gso_error_refreshes_max_gso_and_falls_back_cleanly_without_drops() {
        run_gso_fallback_case("linux-eio-drop", io::ErrorKind::Unsupported, 1, 1);
        run_gso_fallback_case("windows-einval-clamp", io::ErrorKind::InvalidInput, 512, 1);
        run_gso_fallback_case("transient-refresh-cap", io::ErrorKind::WouldBlock, 4, 4);
    }

    #[test]
    fn gso_emsgsize_notifies_mtu_discovery_and_delivers_smaller_tail() {
        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0x63u8; 32], b"gso-emsgsize-unit");

        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let emsgsize_code = MockGsoSender::make_emsgsize_error().raw_os_error();
        let mut sender = MockGsoSender::new(
            64,
            MockGsoBehavior::FailAndDropMaxGso {
                err_kind: io::ErrorKind::Other,
                raw_os_error: emsgsize_code,
                next_max_gso: 64,
            },
        );
        // Simulate a 1452B Ethernet path MTU where 4096B packets fail EMSGSIZE individually too.
        sender.single_emsgsize_above = Some(crate::mtu::SAFE_ETHERNET_MTU);

        let mtu_discovery = MtuDiscovery::new(MtuConfig {
            initial_mtu: 4096,
            ..MtuConfig::default()
        });
        assert_eq!(mtu_discovery.active_mtu(), 4096);
        let mtu = Mutex::new(mtu_discovery);

        let pool = PacketPool::jumbo(16);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(16);
        let telemetry = TransportTelemetry::new();
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        // Two 4096B wire packets + one 1000B wire tail packet.
        let big_payload = vec![0x7Au8; 4096 - USP_CRYPTO_OVERHEAD];
        let small_payload = vec![0x7Bu8; 1000 - USP_CRYPTO_OVERHEAD];
        let mut batch = vec![
            make_tx_job(&pool, dst, 0, 1, &big_payload),
            make_tx_job(&pool, dst, 0, 2, &big_payload),
            make_tx_job(&pool, dst, 0, 3, &small_payload),
        ];

        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
        );

        // MTU discovery must clamp down cleanly from 4096 -> 1452 on EMSGSIZE.
        assert_eq!(
            mtu.lock().unwrap().active_mtu(),
            crate::mtu::SAFE_ETHERNET_MTU
        );
        // GSO must remain enabled because EMSGSIZE is a path-MTU signal, not unsupported GSO.
        assert_eq!(gso_batch.planner.max_gso(), 64);

        // Two 4096B packets failed; the 1000B tail succeeded via fallback.
        let snap = telemetry.snapshot();
        assert_eq!(snap.tx_errors, 2);
        assert_eq!(snap.tx_packets, 1);
        assert_eq!(snap.tx_bytes, 1000);
        assert_eq!(snap.tx_plaintext_bytes, small_payload.len() as u64);

        let mut rx_buf = vec![0u8; 2048];
        let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
        let opened = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
        assert_eq!(
            &rx_buf[USP_HEADER_LEN..USP_HEADER_LEN + opened],
            small_payload.as_slice()
        );
    }

    #[test]
    fn gso_flushes_ready_packets_before_pacer_wait() {
        #[derive(Debug)]
        struct BurstThenDelayPacer {
            free_packets: AtomicUsize,
            delay: Duration,
        }
        impl PacerHook for BurstThenDelayPacer {
            fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
                let idx = self.free_packets.fetch_add(1, Ordering::Relaxed);
                if idx < 3 { Duration::ZERO } else { self.delay }
            }
        }

        let exporter = [0x74u8; 32];
        let sid = b"gso-pacer-flush";
        let (mut tx_cipher, _) = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap()
        .split();

        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dst = rx_sock.local_addr().unwrap();
        let sender = MockGsoSender::new(64, MockGsoBehavior::DeliverViaSocket);
        let pool = PacketPool::jumbo(16);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(16);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let pacer = BurstThenDelayPacer {
            free_packets: AtomicUsize::new(0),
            delay: Duration::from_millis(25),
        };

        // 4 uniform bulk packets: first 3 have ZERO delay (coalesced & flushed BEFORE 25ms wait),
        // 4th waits 25ms and sends alone as singleton.
        let payload = vec![0x99u8; 900];
        let mut batch: Vec<TxJob> = (1u16..=4)
            .map(|seq| make_tx_job(&pool, dst, 0, seq, &payload))
            .collect();

        let started_at = Instant::now();
        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &pacer,
            &shutdown,
        );

        let calls = sender.gso_calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "first 3 ready packets must coalesce into 1 GSO call"
        );
        assert_eq!(calls[0].contents.len(), 3 * (900 + USP_CRYPTO_OVERHEAD));
        let gso_sent_at = calls[0].sent_at;
        drop(calls);

        let single_times = sender.single_sent_at.lock().unwrap();
        assert_eq!(
            single_times.len(),
            1,
            "4th paced packet sent individually after pacer wait"
        );
        assert!(
            gso_sent_at.saturating_duration_since(started_at) < Duration::from_millis(15),
            "ready GSO batch must flush immediately before the 25ms pacer wait"
        );
        assert!(
            single_times[0].saturating_duration_since(gso_sent_at) >= Duration::from_millis(15),
            "4th packet must wait for the pacer after the GSO batch flushed"
        );
        assert_eq!(telemetry.snapshot().tx_packets, 4);
    }

    #[test]
    fn udp_media_transport_loopback_burst_delivery_intact() {
        for mode in [
            PollMode::default(),
            PollMode::Blocking {
                poll_timeout: Duration::from_millis(5),
            },
        ] {
            let exporter = [0x85u8; 32];
            let sid = b"udp-gso-loopback-burst";
            let c_cipher = MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Initiator,
                CipherSuite::Aes128Gcm,
            )
            .unwrap();
            let s_cipher = MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Responder,
                CipherSuite::Aes128Gcm,
            )
            .unwrap();

            let mut s_cfg = UdpTransportConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                "127.0.0.1:1".parse().unwrap(),
            );
            s_cfg.poll_mode = mode;
            s_cfg.pool_capacity = 256;
            s_cfg.rx_queue_capacity = 256;
            s_cfg.allow_peer_roaming = true;
            let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

            let mut c_cfg =
                UdpTransportConfig::new("127.0.0.1:0".parse().unwrap(), server.local_addr());
            c_cfg.poll_mode = mode;
            c_cfg.pool_capacity = 256;
            c_cfg.tx_queue_capacity = 256;
            let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();
            server.set_peer_addr(client.local_addr());

            // Enqueue a 40-packet burst mixing uniform MTU chunks, shorter tails, and urgent packets.
            let mut expected: Vec<(u16, Vec<u8>)> = Vec::with_capacity(40);
            for i in 0u16..40 {
                let seq = i + 1;
                let (pkt_type, len) = match i {
                    0..=14 => (0u8, 1200usize),  // uniform VideoSlice burst
                    15 => (0u8, 420usize),       // shorter tail closing first run
                    16..=18 => (5u8, 160usize),  // urgent AudioFrame burst
                    19..=34 => (3u8, 1400usize), // uniform DamageTile burst
                    35 => (3u8, 250usize),       // shorter tail closing second run
                    _ => (0u8, 800usize),        // uniform medium run
                };
                let fill = (seq as u8).wrapping_mul(7).wrapping_add(13);
                let payload = vec![fill; len];
                let mut pkt = client.pool().try_acquire().expect("client pool ready");
                WireHeader {
                    packet_type: pkt_type,
                    stream_id: pkt_type & 0x03,
                    packet_seq: seq,
                    frame_id: u32::from(seq),
                    ..WireHeader::default()
                }
                .encode_into(pkt.as_full_mut())
                .unwrap();
                pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + len].copy_from_slice(&payload);
                pkt.set_len(USP_HEADER_LEN + len);
                client.send_packet(pkt).unwrap();
                expected.push((seq, payload));
            }

            let mut received: Vec<(u16, Vec<u8>)> = Vec::with_capacity(expected.len());
            let deadline = Instant::now() + Duration::from_secs(3);
            while received.len() < expected.len() && Instant::now() < deadline {
                if let Some(rx) = server
                    .recv_packet_timeout(Duration::from_millis(20))
                    .unwrap()
                {
                    let hdr = WireHeader::decode(rx.header_bytes()).unwrap();
                    received.push((hdr.packet_seq, rx.payload().to_vec()));
                }
            }

            assert_eq!(
                received.len(),
                expected.len(),
                "mode={mode:?}: all burst packets must arrive intact"
            );
            received.sort_by_key(|(seq, _)| *seq);
            assert_eq!(received, expected, "mode={mode:?}: payload mismatch");

            let tx_snap = client.telemetry();
            let rx_snap = server.telemetry();
            assert_eq!(tx_snap.tx_errors, 0, "mode={mode:?}");
            assert_eq!(rx_snap.rx_decrypt_failures, 0, "mode={mode:?}");
            assert_eq!(tx_snap.tx_packets, expected.len() as u64, "mode={mode:?}");
            assert_eq!(rx_snap.rx_packets, expected.len() as u64, "mode={mode:?}");
            assert_eq!(tx_snap.tx_bytes, rx_snap.rx_bytes, "mode={mode:?}");
            assert_eq!(
                tx_snap.tx_plaintext_bytes, rx_snap.rx_plaintext_bytes,
                "mode={mode:?}"
            );

            client.shutdown();
            server.shutdown();
        }
    }

    struct MockGroRecvSource {
        queued: VecDeque<(Vec<u8>, RecvMeta)>,
        recorded_slice_lens: Vec<(usize, usize)>,
        transitions: Mutex<Vec<bool>>,
    }

    impl MockGroRecvSource {
        fn new(queued: Vec<(Vec<u8>, RecvMeta)>) -> Self {
            Self {
                queued: VecDeque::from(queued),
                recorded_slice_lens: Vec::new(),
                transitions: Mutex::new(Vec::new()),
            }
        }
    }

    impl UdpRecvSource for MockGroRecvSource {
        fn recv_batch(
            &mut self,
            bufs: &mut [IoSliceMut<'_>],
            metas: &mut [RecvMeta],
        ) -> io::Result<usize> {
            self.recorded_slice_lens
                .push((bufs.len(), bufs.first().map_or(0, |b| b.len())));
            let mut count = 0usize;
            while count < bufs.len() && count < metas.len() {
                let Some((bytes, meta)) = self.queued.pop_front() else {
                    break;
                };
                assert!(
                    bufs[count].len() >= bytes.len(),
                    "GRO scratch buffer ({}B) must hold full aggregate ({}B) without truncation",
                    bufs[count].len(),
                    bytes.len()
                );
                bufs[count][..bytes.len()].copy_from_slice(&bytes);
                metas[count] = meta;
                count += 1;
            }
            if count == 0 {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            } else {
                Ok(count)
            }
        }

        fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
            self.transitions.lock().unwrap().push(nonblocking);
            Ok(())
        }
    }

    fn build_sealed_gro_train(
        tx_cipher: &MediaTxCipher,
        peer: SocketAddr,
        start_seq: u16,
        stride: usize,
        full_segments: usize,
        tail_payload_len: Option<usize>,
    ) -> (Vec<u8>, RecvMeta, Vec<Vec<u8>>) {
        let full_payload_len = stride - USP_CRYPTO_OVERHEAD;
        let mut expected =
            Vec::with_capacity(full_segments + usize::from(tail_payload_len.is_some()));
        let mut train = Vec::with_capacity(stride * (full_segments + 1));

        for idx in 0..full_segments {
            let seq = start_seq + (idx as u16);
            let payload = vec![(seq as u8).wrapping_mul(11).wrapping_add(3); full_payload_len];
            let mut seg = vec![0u8; stride];
            WireHeader {
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(&mut seg)
            .unwrap();
            seg[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(&payload);
            let wire_len = tx_cipher.seal_in_place(&mut seg, payload.len()).unwrap();
            assert_eq!(wire_len, stride);
            train.extend_from_slice(&seg[..wire_len]);
            expected.push(payload);
        }

        if let Some(tail_len) = tail_payload_len {
            let seq = start_seq + (full_segments as u16);
            let payload = vec![0xE7u8; tail_len];
            let mut seg = vec![0u8; tail_len + USP_CRYPTO_OVERHEAD];
            WireHeader {
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(&mut seg)
            .unwrap();
            seg[USP_HEADER_LEN..USP_HEADER_LEN + tail_len].copy_from_slice(&payload);
            let wire_len = tx_cipher.seal_in_place(&mut seg, tail_len).unwrap();
            train.extend_from_slice(&seg[..wire_len]);
            expected.push(payload);
        }

        let meta = RecvMeta {
            addr: peer,
            len: train.len(),
            stride,
            ecn: None,
            dst_ip: None,
        };
        (train, meta, expected)
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn rx_gro_large_aggregate_preserved_in_blocking_and_spinyield_modes() {
        let peer: SocketAddr = "127.0.0.1:44000".parse().unwrap();
        let stride = crate::mtu::SAFE_ETHERNET_MTU; // 1452B

        for blocking in [true, false] {
            let (tx_cipher, rx_cipher) = make_test_cipher_pair(&[0x91u8; 32], b"gro-60k-rx");
            // Train 1: 40 x 1452B + 600B tail = 58,680B (> 6x LAN_JUMBO_MTU_BYTES = 8,952B!).
            let (train1, meta1, mut expected) = build_sealed_gro_train(
                &tx_cipher,
                peer,
                1,
                stride,
                40,
                Some(600 - USP_CRYPTO_OVERHEAD),
            );
            assert!(
                train1.len() > LAN_JUMBO_MTU_BYTES * 6,
                "train1 must substantially exceed LAN_JUMBO_MTU_BYTES"
            );
            // Train 2: 4 x 1452B = 5,808B drained in the follow-up non-blocking burst.
            let (train2, meta2, expected2) =
                build_sealed_gro_train(&tx_cipher, peer, 42, stride, 4, None);
            expected.extend(expected2);

            // Deliberately size `PacketPool` buffers to only 1452B (much smaller than 58,680B!)
            // to prove GRO receive buffers are independent of `PacketPool`.
            let pool = PacketPool::new(64, stride);
            let rx_ring = Arc::new(BoundedRing::with_capacity(64));
            let telemetry = Arc::new(TransportTelemetry::new());
            let mut processor = RxPacketProcessor {
                rx_cipher,
                pool,
                rx_ring: Arc::clone(&rx_ring),
                telemetry: Arc::clone(&telemetry),
                peer_addr: Arc::new(Mutex::new(peer)),
                max_rx_burst: RX_BURST_MAX,
                allow_peer_roaming: false,
            };

            let batch_cap = quinn::udp::BATCH_SIZE.clamp(1, RX_BURST_MAX);
            let mut rx_scratch = vec![0u8; batch_cap * RX_GRO_BUFFER_BYTES].into_boxed_slice();
            let mut metas = [RecvMeta::default(); quinn::udp::BATCH_SIZE];
            let mut decrypted_batch = Vec::with_capacity(8);
            let initial_batch_cap = decrypted_batch.capacity();

            let mut source = MockGroRecvSource::new(vec![(train1, meta1), (train2, meta2)]);

            let drained = if blocking {
                recv_blocking_then_burst_with(
                    &mut processor,
                    &mut source,
                    batch_cap,
                    &mut rx_scratch,
                    &mut metas,
                    &mut decrypted_batch,
                )
            } else {
                drain_nonblocking_burst_with(
                    &mut processor,
                    &mut source,
                    0,
                    batch_cap,
                    &mut rx_scratch,
                    &mut metas,
                    &mut decrypted_batch,
                )
            };
            let _ = rx_ring.try_push_batch(&mut decrypted_batch);

            assert_eq!(drained, expected.len());
            assert_eq!(
                decrypted_batch.capacity(),
                initial_batch_cap,
                "blocking={blocking}: decrypted_batch must never reallocate"
            );
            assert_eq!(
                source.recorded_slice_lens[0].1, RX_GRO_BUFFER_BYTES,
                "blocking={blocking}: RX scratch slot must be 64 KiB"
            );
            if blocking {
                assert_eq!(
                    source.recorded_slice_lens[0].0, 1,
                    "blocking initial recv must request 1 message so Linux recvmmsg never stalls"
                );
                assert_eq!(
                    *source.transitions.lock().unwrap(),
                    vec![true, false],
                    "blocking mode must toggle nonblocking on for burst drain and restore false"
                );
            }

            let snap = telemetry.snapshot();
            assert_eq!(snap.rx_decrypt_failures, 0, "blocking={blocking}");
            assert_eq!(snap.rx_queue_drops, 0, "blocking={blocking}");
            assert_eq!(
                snap.rx_packets,
                expected.len() as u64,
                "blocking={blocking}"
            );
            let expected_plain: usize = expected.iter().map(Vec::len).sum();
            let expected_wire: usize = expected.iter().map(|p| p.len() + USP_CRYPTO_OVERHEAD).sum();
            assert_eq!(
                snap.rx_plaintext_bytes, expected_plain as u64,
                "blocking={blocking}"
            );
            assert_eq!(snap.rx_bytes, expected_wire as u64, "blocking={blocking}");

            for exp in &expected {
                let got = rx_ring
                    .try_pop()
                    .expect("all unpacked GRO segments delivered");
                assert_eq!(got.payload(), exp.as_slice(), "blocking={blocking}");
            }
            assert!(rx_ring.try_pop().is_none());
        }
    }

    #[test]
    fn live_gso_burst_above_jumbo_mtu_received_in_blocking_and_spinyield() {
        for mode in [
            PollMode::default(),
            PollMode::Blocking {
                poll_timeout: Duration::from_millis(5),
            },
        ] {
            let exporter = [0x92u8; 32];
            let sid = b"live-gso-gro-burst";
            let (tx_cipher, _) = MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Initiator,
                CipherSuite::Aes128Gcm,
            )
            .unwrap()
            .split();
            let s_cipher = MediaCipher::from_exporter_secret(
                &exporter,
                sid,
                SessionRole::Responder,
                CipherSuite::Aes128Gcm,
            )
            .unwrap();

            let mut s_cfg = UdpTransportConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                "127.0.0.1:1".parse().unwrap(),
            );
            s_cfg.poll_mode = mode;
            s_cfg.pool_capacity = 128;
            s_cfg.pool_buf_size = crate::mtu::SAFE_ETHERNET_MTU;
            s_cfg.rx_queue_capacity = 128;
            s_cfg.allow_peer_roaming = true;
            let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

            let (tx_sock, tx_state, _) =
                bind_tuned_udp_socket("127.0.0.1:0".parse().unwrap()).unwrap();
            let seg_size = crate::mtu::SAFE_ETHERNET_MTU;
            // 16 x 1452B + 500B tail = 23,732B (> 2.6x LAN_JUMBO_MTU_BYTES).
            let (train, _, expected) = build_sealed_gro_train(
                &tx_cipher,
                server.local_addr(),
                1,
                seg_size,
                16,
                Some(500 - USP_CRYPTO_OVERHEAD),
            );
            let transmit = Transmit {
                destination: server.local_addr(),
                ecn: None,
                contents: &train,
                segment_size: Some(seg_size),
                src_ip: None,
            };
            let gso_sent = tx_state.as_ref().is_some_and(|st| {
                st.max_gso_segments() > 1
                    && send_gso_with_wouldblock_retry(st, &tx_sock, &transmit).is_ok()
            });
            if !gso_sent {
                for chunk in train.chunks(seg_size) {
                    send_with_wouldblock_retry(&tx_sock, chunk, server.local_addr()).unwrap();
                }
            }

            let mut received = Vec::with_capacity(expected.len());
            let deadline = Instant::now() + Duration::from_secs(2);
            while received.len() < expected.len() && Instant::now() < deadline {
                if let Some(pkt) = server
                    .recv_packet_timeout(Duration::from_millis(20))
                    .unwrap()
                {
                    let hdr = WireHeader::decode(pkt.header_bytes()).unwrap();
                    received.push((hdr.packet_seq, pkt.payload().to_vec()));
                }
            }
            assert_eq!(received.len(), expected.len(), "mode={mode:?}");
            received.sort_by_key(|(seq, _)| *seq);
            for ((_, got), exp) in received.iter().zip(expected.iter()) {
                assert_eq!(got, exp, "mode={mode:?}");
            }
            assert_eq!(server.telemetry().rx_decrypt_failures, 0, "mode={mode:?}");
            server.shutdown();
        }
    }

    #[test]
    fn interactive_blit_preempts_popped_and_paced_bulk_batch() {
        #[derive(Debug)]
        struct InjectInteractiveOnBulkPacer {
            injected: AtomicBool,
            delay: Duration,
            tx_ring: Arc<PriorityTxQueue<TxJob>>,
            pool: PacketPool,
            dst: SocketAddr,
        }

        impl PacerHook for InjectInteractiveOnBulkPacer {
            fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
                if self.injected.swap(true, Ordering::AcqRel) {
                    Duration::ZERO
                } else {
                    // Simulate an Interactive BlitOp (type 2, bypass_pacer=true) arriving
                    // while Bulk packet #1 enters its pacing wait, AFTER all 4 Bulk packets
                    // were already popped into `batch`!
                    let blit = make_tx_job(&self.pool, self.dst, 2, 10, b"blit-preempt");
                    assert_eq!(blit.priority, TxPriority::Interactive);
                    assert!(blit.bypass_pacer);
                    self.tx_ring.try_push(blit.priority, blit).unwrap();
                    self.delay
                }
            }
        }

        // Part 1: Deterministic `process_tx_batch` test verifying strict preemption of an
        // already-popped paced Bulk batch by a newly arrived Interactive BlitOp.
        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xA4u8; 32], b"interactive-preempt-unit");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::DeliverViaSocket);
        let pool = PacketPool::jumbo(32);
        let tx_ring = Arc::new(PriorityTxQueue::<TxJob>::with_capacity(32));
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let pacer = InjectInteractiveOnBulkPacer {
            injected: AtomicBool::new(false),
            delay: Duration::from_millis(25),
            tx_ring: Arc::clone(&tx_ring),
            pool: pool.clone(),
            dst,
        };

        let mut popped_bulk_batch: Vec<TxJob> = (1u16..=4)
            .map(|seq| make_tx_job(&pool, dst, 0, seq, &[0xB0u8 + (seq as u8); 900]))
            .collect();
        let t0 = Instant::now();
        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut popped_bulk_batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &pacer,
            &shutdown,
        );

        let single_times = sender.single_sent_at.lock().unwrap();
        assert_eq!(
            single_times.len(),
            1,
            "interactive BlitOp sent immediately via singleton path"
        );
        assert!(
            single_times[0].saturating_duration_since(t0) < Duration::from_millis(15),
            "interactive BlitOp must preempt the 25ms bulk pacing wait immediately"
        );
        drop(single_times);

        // First packet on the wire MUST be the Interactive BlitOp, followed by Bulk 1..=4 in FIFO.
        let mut rx_buf = vec![0u8; 2048];
        let mut received_seqs = Vec::with_capacity(5);
        for _ in 0..5 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let opened = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            let hdr = WireHeader::decode(&rx_buf[..USP_HEADER_LEN]).unwrap();
            received_seqs.push((hdr.packet_seq, hdr.packet_type, opened));
        }
        assert_eq!(received_seqs[0], (10, 2, b"blit-preempt".len()));
        assert_eq!(
            received_seqs[1..]
                .iter()
                .map(|(s, _, _)| *s)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(telemetry.snapshot().tx_packets, 5);
    }

    #[test]
    fn interactive_blit_preempts_unpaced_popped_bulk_batch() {
        #[derive(Debug)]
        struct InjectInteractiveUnpacedPacer {
            calls: AtomicUsize,
            tx_ring: Arc<PriorityTxQueue<TxJob>>,
            pool: PacketPool,
            dst: SocketAddr,
        }
        impl PacerHook for InjectInteractiveUnpacedPacer {
            fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
                if self.calls.fetch_add(1, Ordering::AcqRel) == 1 {
                    let blit = make_tx_job(&self.pool, self.dst, 2, 30, b"blit-mid");
                    self.tx_ring.try_push(blit.priority, blit).unwrap();
                }
                Duration::ZERO
            }
        }

        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xA5u8; 32], b"interactive-unpaced-preempt");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::DeliverViaSocket);
        let pool = PacketPool::jumbo(32);
        let tx_ring = Arc::new(PriorityTxQueue::<TxJob>::with_capacity(32));
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let unpaced_pacer = InjectInteractiveUnpacedPacer {
            calls: AtomicUsize::new(0),
            tx_ring: Arc::clone(&tx_ring),
            pool: pool.clone(),
            dst,
        };
        let mut unpaced_bulk: Vec<TxJob> = (21u16..=24)
            .map(|seq| make_tx_job(&pool, dst, 0, seq, &[0xD0u8 + (seq as u8); 900]))
            .collect();
        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut unpaced_bulk,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &unpaced_pacer,
            &shutdown,
        );
        let mut rx_buf = vec![0u8; 2048];
        let mut unpaced_seqs = Vec::with_capacity(5);
        for _ in 0..5 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            unpaced_seqs.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        // BlitOp (30) preempted pending & remaining Bulk packets (21..=24) immediately!
        assert_eq!(unpaced_seqs, vec![30, 21, 22, 23, 24]);
        assert_eq!(telemetry.snapshot().tx_packets, 5);
    }

    #[test]
    fn udp_interactive_blit_preempts_live_paced_video_burst() {
        #[derive(Debug)]
        struct SlowBulkPacer(Duration);
        impl PacerHook for SlowBulkPacer {
            fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
                self.0
            }
        }

        let exporter = [0x62u8; 32];
        let sid = b"interactive-live-preempt";
        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let s_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        let s_cfg = UdpTransportConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            SocketAddr::from(([127, 0, 0, 1], 9)),
        );
        let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

        let mut c_cfg =
            UdpTransportConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)), server.local_addr());
        c_cfg.pacer = Arc::new(SlowBulkPacer(Duration::from_millis(80)));
        let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();
        server.set_peer_addr(client.local_addr());

        // Enqueue 4 paced Bulk VideoSlice (type 0) packets first (popped as one batch).
        for seq in 1u16..=4 {
            let mut pkt = client.pool().try_acquire().unwrap();
            WireHeader {
                packet_type: 0,
                packet_seq: seq,
                frame_id: u32::from(seq),
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 5].copy_from_slice(b"video");
            pkt.set_len(USP_HEADER_LEN + 5);
            client.send_packet(pkt).unwrap();
        }

        // Wait briefly so TX thread pops all 4 bulk packets and enters video #1's 80ms wait,
        // then enqueue an Interactive BlitOp (type 2).
        thread::sleep(Duration::from_millis(5));
        let t0 = Instant::now();
        let mut blit = client.pool().try_acquire().unwrap();
        WireHeader {
            packet_type: 2,
            packet_seq: 5,
            frame_id: 5,
            ..WireHeader::default()
        }
        .encode_into(blit.as_full_mut())
        .unwrap();
        blit.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 6].copy_from_slice(b"blitop");
        blit.set_len(USP_HEADER_LEN + 6);
        client.send_packet(blit).unwrap();

        let first = server
            .recv_packet_timeout(Duration::from_millis(50))
            .unwrap()
            .expect("interactive BlitOp preempted popped paced bulk burst");
        assert_eq!(first.payload(), b"blitop");
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "interactive BlitOp must wake TX thread and preempt bulk immediately"
        );
        // Remaining 4 bulk packets (1..=4) must also decrypt cleanly past the 64-packet
        // ReplayWindow with zero replay drops!
        for _ in 0..4 {
            let pkt = server
                .recv_packet_timeout(Duration::from_millis(200))
                .unwrap()
                .expect("overtaken bulk video packet must still decrypt");
            assert_eq!(pkt.payload(), b"video");
        }
        assert_eq!(server.telemetry().rx_replay_drops, 0);

        client.shutdown();
        server.shutdown();
    }

    #[test]
    fn encrypted_udp_caps_urgent_preemption_within_64_packet_replay_window() {
        let exporter = [0x63u8; 32];
        let sid = b"encrypted-replay-span-cap";
        let c_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let s_cipher = MediaCipher::from_exporter_secret(
            &exporter,
            sid,
            SessionRole::Responder,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();

        let s_cfg = UdpTransportConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            SocketAddr::from(([127, 0, 0, 1], 9)),
        );
        let server = UdpMediaTransport::bind(s_cfg, s_cipher).unwrap();

        let mut c_cfg =
            UdpTransportConfig::new(SocketAddr::from(([127, 0, 0, 1], 0)), server.local_addr());
        // 50 Mbps pacer smoothly paces 180 small packets while allowing urgent preemption once
        // bulk drains within the 56-packet safe replay span.
        c_cfg.pacer = Arc::new(MicrosecondPacer::new(50_000_000, 1_000));
        let client = UdpMediaTransport::bind(c_cfg, c_cipher).unwrap();
        server.set_peer_addr(client.local_addr());

        // Enqueue 180 bulk video packets (seq 16..=195) followed by urgent AudioFrame (seq 196).
        for seq in 16u16..=195 {
            let mut pkt = client.pool().try_acquire().unwrap();
            WireHeader {
                packet_type: 0,
                packet_seq: seq,
                frame_id: 1,
                ..WireHeader::default()
            }
            .encode_into(pkt.as_full_mut())
            .unwrap();
            pkt.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 64].fill(0xAB);
            pkt.set_len(USP_HEADER_LEN + 64);
            client.send_packet(pkt).unwrap();
        }
        let mut audio = client.pool().try_acquire().unwrap();
        WireHeader {
            packet_type: 5,
            packet_seq: 196,
            frame_id: 2,
            ..WireHeader::default()
        }
        .encode_into(audio.as_full_mut())
        .unwrap();
        audio.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 16].fill(0x55);
        audio.set_len(USP_HEADER_LEN + 16);
        client.send_packet(audio).unwrap();

        let mut received = Vec::with_capacity(181);
        let deadline = Instant::now() + Duration::from_secs(3);
        while received.len() < 181 && Instant::now() < deadline {
            if let Some(pkt) = server
                .recv_packet_timeout(Duration::from_millis(50))
                .unwrap()
            {
                let hdr = WireHeader::decode(pkt.header_bytes()).unwrap();
                received.push(hdr.packet_seq);
            }
        }
        let tel = server.telemetry();
        assert_eq!(
            tel.rx_replay_drops, 0,
            "encrypted preemption must never push queued bulk packets outside 64-pkt ReplayWindow"
        );
        assert_eq!(tel.rx_decrypt_failures, 0);
        assert_eq!(
            received.len(),
            181,
            "all 180 video + 1 urgent audio packet must decrypt"
        );

        client.shutdown();
        server.shutdown();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn urgent_preempts_paced_interactive_tile_during_bulk_preemption() {
        #[derive(Debug)]
        struct ThreeTierPreemptPacer {
            stage: AtomicUsize,
            tx_ring: Arc<PriorityTxQueue<TxJob>>,
            pool: PacketPool,
            dst: SocketAddr,
        }

        impl PacerHook for ThreeTierPreemptPacer {
            fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
                match self.stage.fetch_add(1, Ordering::AcqRel) {
                    0 => {
                        // Bulk #1 enters pacer wait -> inject a paced Interactive DamageTile
                        // (type 3, data_k=1, parity_m=0, bypass_pacer=false).
                        let mut buf = self.pool.try_acquire().unwrap();
                        WireHeader {
                            packet_type: 3,
                            stream_id: 1,
                            packet_seq: 11,
                            frame_id: 11,
                            data_k: 1,
                            parity_m: 0,
                            ..WireHeader::default()
                        }
                        .encode_into(buf.as_full_mut())
                        .unwrap();
                        buf.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + 8]
                            .copy_from_slice(b"tile-int");
                        buf.set_len(USP_HEADER_LEN + 8);
                        let priority = classify_usp_packet_priority(buf.as_slice());
                        let bypass_pacer = usp_packet_bypasses_pacer(buf.as_slice());
                        assert_eq!(priority, TxPriority::Interactive);
                        assert!(!bypass_pacer);
                        self.tx_ring
                            .try_push(
                                priority,
                                TxJob {
                                    buf,
                                    dst: self.dst,
                                    priority,
                                    bypass_pacer,
                                },
                            )
                            .unwrap();
                        Duration::from_millis(30)
                    }
                    1 => {
                        // Paced Interactive DamageTile itself enters a shorter pacer wait ->
                        // inject an Urgent AudioFrame (type 5) which must preempt Interactive!
                        let urgent = make_tx_job(&self.pool, self.dst, 5, 20, b"urg-aud");
                        assert_eq!(urgent.priority, TxPriority::Urgent);
                        self.tx_ring.try_push(urgent.priority, urgent).unwrap();
                        Duration::from_millis(10)
                    }
                    _ => Duration::ZERO,
                }
            }
        }

        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xB5u8; 32], b"three-tier-preempt");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::DeliverViaSocket);
        let pool = PacketPool::jumbo(16);
        let tx_ring = Arc::new(PriorityTxQueue::<TxJob>::with_capacity(16));
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let pacer = ThreeTierPreemptPacer {
            stage: AtomicUsize::new(0),
            tx_ring: Arc::clone(&tx_ring),
            pool: pool.clone(),
            dst,
        };

        let mut batch = vec![
            make_tx_job(&pool, dst, 0, 1, &[0xC1u8; 800]),
            make_tx_job(&pool, dst, 0, 2, &[0xC2u8; 800]),
        ];
        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &pacer,
            &shutdown,
        );

        let mut rx_buf = vec![0u8; 2048];
        let mut seqs = Vec::with_capacity(4);
        for _ in 0..4 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            seqs.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        // Strict 3-tier order: Urgent (20) -> Interactive (11) -> Bulk (1, 2).
        assert_eq!(seqs, vec![20, 11, 1, 2]);
        assert_eq!(telemetry.snapshot().tx_packets, 4);
    }

    #[test]
    fn udp_tx_key_epoch_generation_tracks_rotations() {
        use crate::fallback::MediaDatagramTransport;

        let cipher = MediaCipher::from_exporter_secret(
            &[0x47u8; 32],
            b"epoch-gen-unit",
            SessionRole::Initiator,
            CipherSuite::Aes128Gcm,
        )
        .unwrap();
        let cfg = UdpTransportConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:1".parse().unwrap(),
        );
        let transport = UdpMediaTransport::bind(cfg, cipher).unwrap();
        let dyn_transport: &dyn MediaDatagramTransport = &transport;

        assert_eq!(transport.tx_key_epoch_generation(), 0);
        assert_eq!(dyn_transport.tx_key_epoch_generation(), 0);

        transport.request_tx_epoch_rotation();
        assert_eq!(transport.tx_key_epoch_generation(), 1);
        assert_eq!(dyn_transport.tx_key_epoch_generation(), 1);

        transport.request_tx_epoch_rotation();
        assert_eq!(transport.tx_key_epoch_generation(), 2);
        assert_eq!(dyn_transport.tx_key_epoch_generation(), 2);

        transport.shutdown();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn microsecond_pacer_preserves_spacing_when_paced_interactive_preempts_bulk() {
        // Drive the real pacer with a logical clock. Only a requested wait can
        // advance it, so host scheduling cannot consume or skip a packet slot.
        #[derive(Debug)]
        struct TestPacer {
            inner: MicrosecondPacer,
            clock: Mutex<(Instant, Option<Instant>)>,
            commits: Mutex<Vec<Instant>>,
        }

        impl PacerHook for TestPacer {
            fn peek_delay(&self, bytes: usize, now: Instant) -> Option<Duration> {
                let mut clock = self.clock.lock().unwrap();
                let (logical, deadline) = &mut *clock;
                let wait = self.inner.peek_delay(bytes, *logical)?;
                if wait.is_zero() {
                    return Some(wait);
                }
                // Preemption reuses the pending deadline. Advance exactly one
                // slot only once the real wait has elapsed, ignoring oversleep.
                let until = *deadline.get_or_insert(now + wait);
                if now < until {
                    return Some(until - now);
                }
                *deadline = None;
                *logical += wait;
                self.inner.peek_delay(bytes, *logical)
            }

            fn pace_delay(&self, bytes: usize, _now: Instant) -> Duration {
                let now = self.clock.lock().unwrap().0;
                let delay = self.inner.pace_delay(bytes, now);
                assert_eq!(delay, Duration::ZERO, "reserved a slot before it was ready");
                self.commits.lock().unwrap().push(now);
                delay
            }
        }

        struct InjectTileOnFirstSend<'a> {
            pacer: &'a TestPacer,
            inner: MockGsoSender,
            injected: AtomicBool,
            tx_ring: Arc<PriorityTxQueue<TxJob>>,
            pool: PacketPool,
            dst: SocketAddr,
            tile_payload_len: usize,
            departures: Mutex<Vec<(u16, usize)>>,
        }

        impl GsoSender for InjectTileOnFirstSend<'_> {
            fn max_gso_segments(&self) -> usize {
                self.inner.max_gso_segments()
            }

            fn try_send_gso(&self, transmit: &Transmit<'_>) -> io::Result<()> {
                self.inner.try_send_gso(transmit)
            }

            fn send_single(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize> {
                let slot = self.pacer.commits.lock().unwrap().len();
                let seq = WireHeader::decode(&buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq;
                self.departures.lock().unwrap().push((seq, slot));
                let res = self.inner.send_single(buf, dst);
                if !self.injected.swap(true, Ordering::AcqRel) {
                    // Right as Bulk #1 departs (before Bulk #2 begins its pacer wait),
                    // enqueue a paced Interactive DamageTile of the exact same wire size.
                    let mut tile = self.pool.try_acquire().unwrap();
                    WireHeader {
                        packet_type: 3,
                        stream_id: 1,
                        packet_seq: 10,
                        frame_id: 10,
                        data_k: 1,
                        parity_m: 0,
                        ..WireHeader::default()
                    }
                    .encode_into(tile.as_full_mut())
                    .unwrap();
                    tile.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + self.tile_payload_len]
                        .fill(0x5E);
                    tile.set_len(USP_HEADER_LEN + self.tile_payload_len);
                    let priority = classify_usp_packet_priority(tile.as_slice());
                    let bypass_pacer = usp_packet_bypasses_pacer(tile.as_slice());
                    assert_eq!(priority, TxPriority::Interactive);
                    assert!(!bypass_pacer);
                    self.tx_ring
                        .try_push(
                            priority,
                            TxJob {
                                buf: tile,
                                dst: self.dst,
                                priority,
                                bypass_pacer,
                            },
                        )
                        .unwrap();
                }
                res
            }
        }

        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xC6u8; 32], b"pacer-interactive-spacing");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let wire_len = 1000usize;
        let payload_len = wire_len - USP_CRYPTO_OVERHEAD;
        // 1000 bytes (8000 bits) at 533,333 bps -> ~15.0 ms per packet, zero burst credit.
        let inner = MicrosecondPacer::new(533_333, 0);
        let start = inner.epoch;
        let pacer = TestPacer {
            inner,
            clock: Mutex::new((start, None)),
            commits: Mutex::new(Vec::new()),
        };

        let pool = PacketPool::jumbo(16);
        let tx_ring = Arc::new(PriorityTxQueue::<TxJob>::with_capacity(16));
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let sender = InjectTileOnFirstSend {
            pacer: &pacer,
            inner: MockGsoSender::new(64, MockGsoBehavior::DeliverViaSocket),
            injected: AtomicBool::new(false),
            tx_ring: Arc::clone(&tx_ring),
            pool: pool.clone(),
            dst,
            tile_payload_len: payload_len,
            departures: Mutex::new(Vec::new()),
        };
        let gso_probe = GsoProbeController::new_confirmed(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let mut batch = vec![
            make_tx_job(&pool, dst, 0, 1, &vec![0x11u8; payload_len]),
            make_tx_job(&pool, dst, 0, 2, &vec![0x22u8; payload_len]),
        ];
        process_tx_batch(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &pacer,
            &shutdown,
        );

        assert_eq!(
            *sender.departures.lock().unwrap(),
            [(1, 1), (10, 2), (2, 3)],
            "Interactive must take slot 2 and displace Bulk to slot 3"
        );
        let interval = Duration::from_nanos(8_000_000_000_000 / 533_333);
        assert_eq!(
            *pacer.commits.lock().unwrap(),
            [start, start + interval, start + interval * 2],
            "each datagram must consume exactly one 1000-byte slot"
        );

        let mut rx_buf = vec![0u8; 2048];
        let mut rx_seqs = Vec::with_capacity(3);
        for _ in 0..3 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let opened = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            assert_eq!(opened, payload_len);
            rx_seqs.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        assert_eq!(rx_seqs, vec![1, 10, 2]);
        assert_eq!(telemetry.snapshot().tx_packets, 3);
    }

    fn make_tx_job_with_stream(
        pool: &PacketPool,
        dst: SocketAddr,
        stream_id: u8,
        packet_type: u8,
        seq: u16,
        payload: &[u8],
    ) -> TxJob {
        let mut buf = pool.try_acquire().expect("pool buffer available");
        WireHeader {
            packet_type,
            stream_id,
            packet_seq: seq,
            frame_id: u32::from(seq),
            ..WireHeader::default()
        }
        .encode_into(buf.as_full_mut())
        .unwrap();
        buf.as_full_mut()[USP_HEADER_LEN..USP_HEADER_LEN + payload.len()].copy_from_slice(payload);
        buf.set_len(USP_HEADER_LEN + payload.len());
        let priority = classify_usp_packet_priority(buf.as_slice());
        let bypass_pacer = usp_packet_bypasses_pacer(buf.as_slice());
        TxJob {
            buf,
            dst,
            priority,
            bypass_pacer,
        }
    }

    /// Builds a USP `(highest_packet_seq, sack_bitmap)` snapshot from a non-empty list of
    /// received 16-bit sequence numbers using RFC 1982 wrap-aware ordering.
    fn build_sack_from_received(received: &[u16]) -> (u16, u64) {
        let mut highest = received[0];
        for &seq in &received[1..] {
            if seq_wrapping_diff(seq, highest) > 0 {
                highest = seq;
            }
        }
        let mut bitmap = 0u64;
        for &seq in received {
            let diff = seq_wrapping_diff(highest, seq);
            if (1..=64).contains(&diff) {
                bitmap |= 1u64 << ((diff - 1) as u32);
            }
        }
        (highest, bitmap)
    }

    #[test]
    fn gso_probe_caps_batch_to_four_segments_sends_rest_singly_and_unlocks_full_gso_on_sack() {
        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xD1u8; 32], b"gso-probe-promote");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::DeliverViaSocket);
        let pool = PacketPool::jumbo(64);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(64);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        assert_eq!(gso_probe.state(), GsoProbeState::Probing);
        let t0 = Instant::now();
        let payload = vec![0x42u8; 1000];

        // Burst 1: 12 uniform packets while ProbingIdle -> first 4 sent as 1 GSO probe,
        // remaining 8 sent via single `send_to` while ProbingInFlight.
        let mut burst1: Vec<TxJob> = (1u16..=12)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 3, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst1,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0),
        );

        assert_eq!(gso_probe.state(), GsoProbeState::Probing);
        {
            let calls = sender.gso_calls.lock().unwrap();
            assert_eq!(calls.len(), 1, "only one small probe GSO call allowed");
            assert_eq!(
                calls[0].contents.len(),
                4 * (1000 + USP_CRYPTO_OVERHEAD),
                "probe batch must be capped to <= 4 segments"
            );
        }
        assert_eq!(
            sender.single_calls.load(Ordering::Relaxed),
            8,
            "remaining 8 packets must go via single send_to while probe is in flight"
        );

        // Drain all 12 delivered packets and build real SACK feedback.
        let mut rx_buf = vec![0u8; 2048];
        let mut rx_seqs = Vec::with_capacity(12);
        for _ in 0..12 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            rx_seqs.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        assert_eq!(rx_seqs, (1u16..=12).collect::<Vec<_>>());

        // Feedback for a different stream_id must be ignored.
        let (high, bitmap) = build_sack_from_received(&rx_seqs);
        gso_probe.on_sack_feedback_at(2, high, bitmap, t0 + Duration::from_millis(5));
        assert_eq!(gso_probe.state(), GsoProbeState::Probing);

        // Matching stream_id SACK confirms >= 2 segments (incl. non-first) -> Confirmed!
        gso_probe.on_sack_feedback_at(3, high, bitmap, t0 + Duration::from_millis(6));
        assert_eq!(gso_probe.state(), GsoProbeState::Confirmed);

        // Burst 2: 12 uniform packets after Confirmed -> coalesced into ONE full-width 12-segment GSO call!
        let mut burst2: Vec<TxJob> = (13u16..=24)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 3, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst2,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0 + Duration::from_millis(10)),
        );

        let calls = sender.gso_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1].contents.len(),
            12 * (1000 + USP_CRYPTO_OVERHEAD),
            "Confirmed state must unlock full max_gso coalescing"
        );
        assert_eq!(sender.single_calls.load(Ordering::Relaxed), 8);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gso_probe_segment_zero_only_never_confirms_and_disables_after_two_attempts() {
        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xD2u8; 32], b"gso-probe-seg0-only");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::DeliverFirstSegmentOnly);
        let pool = PacketPool::jumbo(64);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(64);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let t0 = Instant::now();
        let payload = vec![0x33u8; 1000];
        let mut rx_buf = vec![0u8; 2048];

        // Attempt 1: send 12 packets (1..=4 via GSO -> only seq 1 delivered; 5..=12 via single).
        let mut burst1: Vec<TxJob> = (1u16..=12)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 1, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst1,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0),
        );

        let mut rx_seqs_1 = Vec::new();
        for _ in 0..9 {
            // 1 from GSO segment 0 + 8 single sends
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            rx_seqs_1.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        assert_eq!(rx_seqs_1, vec![1, 5, 6, 7, 8, 9, 10, 11, 12]);
        let (high1, bmp1) = build_sack_from_received(&rx_seqs_1);
        gso_probe.on_sack_feedback_at(1, high1, bmp1, t0 + Duration::from_millis(5));
        assert_eq!(
            gso_probe.state(),
            GsoProbeState::Probing,
            "only segment 0 acked must NOT confirm GSO; must enter retry cooldown after Attempt 1"
        );

        // During 250ms retry cooldown: all packets must send singly (no premature Attempt 2).
        let mut cooldown_burst: Vec<TxJob> = (13u16..=18)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 1, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut cooldown_burst,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0 + Duration::from_millis(100)),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 1);
        for _ in 0..6 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
        }

        // Attempt 2 after 250ms cooldown: seq 19..=22 probed (only 19 arrives), 23..=30 single.
        let t2 = t0 + Duration::from_millis(260);
        let mut burst2: Vec<TxJob> = (19u16..=30)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 1, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst2,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t2),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 2);

        let mut rx_seqs_2 = Vec::new();
        for _ in 0..9 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            rx_seqs_2.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        assert_eq!(rx_seqs_2, vec![19, 23, 24, 25, 26, 27, 28, 29, 30]);
        let (high2, bmp2) = build_sack_from_received(&rx_seqs_2);
        gso_probe.on_sack_feedback_at(1, high2, bmp2, t2 + Duration::from_millis(5));
        assert_eq!(
            gso_probe.state(),
            GsoProbeState::Disabled,
            "segment-0-only failure on Attempt 2 must permanently disable GSO"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gso_probe_silent_blackhole_locks_disabled_with_zero_further_gso_calls() {
        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xD3u8; 32], b"gso-probe-blackhole");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::SilentBlackhole);
        let pool = PacketPool::jumbo(64);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(64);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let t0 = Instant::now();
        let payload = vec![0x55u8; 1000];
        let mut rx_buf = vec![0u8; 2048];

        // Attempt 1: 1..=4 silently dropped by GSO, 5..=12 delivered via single send_to.
        let mut burst1: Vec<TxJob> = (1u16..=12)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst1,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 1);
        assert_eq!(sender.single_calls.load(Ordering::Relaxed), 8);

        let mut received1 = Vec::new();
        for _ in 0..8 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            received1.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        assert_eq!(received1, vec![5, 6, 7, 8, 9, 10, 11, 12]);
        let (high1, bmp1) = build_sack_from_received(&received1);
        // high1 == 12 == max_probe_seq(4) + 8 -> Attempt 1 fails immediately!
        gso_probe.on_sack_feedback_at(0, high1, bmp1, t0 + Duration::from_millis(5));
        assert_eq!(gso_probe.state(), GsoProbeState::Probing);

        // Attempt 2 after 250ms cooldown: 13..=16 blackholed, 17..=24 delivered singly.
        let t2 = t0 + Duration::from_millis(5) + GSO_PROBE_RETRY_COOLDOWN;
        let mut burst2: Vec<TxJob> = (13u16..=24)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst2,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t2),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 2);

        let mut received2 = Vec::new();
        for _ in 0..8 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            received2.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        let (high2, bmp2) = build_sack_from_received(&received2);
        gso_probe.on_sack_feedback_at(0, high2, bmp2, t2 + Duration::from_millis(5));
        assert_eq!(gso_probe.state(), GsoProbeState::Disabled);

        // Burst 3 (even hours later): permanently disabled (`max_gso == 1`), ZERO further GSO calls!
        let t3 = t2 + Duration::from_secs(60);
        let mut burst3: Vec<TxJob> = (25u16..=36)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst3,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t3),
        );
        assert_eq!(
            sender.gso_calls.lock().unwrap().len(),
            2,
            "zero further GSO calls once permanently disabled"
        );
        assert_eq!(gso_batch.planner.max_gso(), 1);
        assert_eq!(sender.single_calls.load(Ordering::Relaxed), 8 + 8 + 12);
        for expected_seq in 25u16..=36 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            assert_eq!(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
                expected_seq
            );
        }
    }

    #[test]
    fn gso_probe_recovers_from_single_transient_drop_on_second_attempt() {
        let (mut tx_cipher, mut peer_rx) =
            make_test_cipher_pair(&[0xD4u8; 32], b"gso-probe-transient-drop");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let dst = rx_sock.local_addr().unwrap();

        // Start with Attempt 1 dropped (simulating an unlucky Wi-Fi burst loss).
        let sender = MockGsoSender::new(64, MockGsoBehavior::SilentBlackhole);
        let pool = PacketPool::jumbo(64);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(64);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let t0 = Instant::now();
        let payload = vec![0x77u8; 1000];
        let mut rx_buf = vec![0u8; 2048];

        let mut burst1: Vec<TxJob> = (1u16..=12)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 2, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst1,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0),
        );
        for _ in 0..8 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
        }
        let (high1, bmp1) = build_sack_from_received(&[5, 6, 7, 8, 9, 10, 11, 12]);
        gso_probe.on_sack_feedback_at(2, high1, bmp1, t0 + Duration::from_millis(10));
        assert_eq!(gso_probe.state(), GsoProbeState::Probing);

        // Link recovers before Attempt 2 after 250ms cooldown.
        *sender.behavior.lock().unwrap() = MockGsoBehavior::DeliverViaSocket;
        let t2 = t0 + Duration::from_millis(10) + GSO_PROBE_RETRY_COOLDOWN;
        let mut burst2: Vec<TxJob> = (13u16..=18)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 2, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut burst2,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t2),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 2);

        let mut received2 = Vec::new();
        for _ in 0..6 {
            let (n, _) = rx_sock.recv_from(&mut rx_buf).unwrap();
            let _ = peer_rx.open_in_place(&mut rx_buf[..n]).unwrap();
            received2.push(
                WireHeader::decode(&rx_buf[..USP_HEADER_LEN])
                    .unwrap()
                    .packet_seq,
            );
        }
        // Even if only 2 segments (e.g. seg 1 and seg 3, cumulative across two ACKs) arrive:
        gso_probe.on_sack_feedback_at(2, 14, 0, t2 + Duration::from_millis(5));
        assert_eq!(
            gso_probe.state(),
            GsoProbeState::Probing,
            "1 acked segment alone must not promote yet"
        );
        gso_probe.on_sack_feedback_at(2, 16, 0, t2 + Duration::from_millis(8));
        assert_eq!(
            gso_probe.state(),
            GsoProbeState::Confirmed,
            "cumulative >= 2 segments incl. non-first on Attempt 2 must promote to Confirmed"
        );
    }

    #[test]
    fn gso_probe_handles_16bit_packet_seq_wraparound_confirm_and_blackhole() {
        let t0 = Instant::now();

        // Case 1: Wraparound confirmation across [65534, 65535, 0, 1].
        let probe_ok = GsoProbeController::new(64);
        assert!(
            probe_ok
                .try_begin_probe(4, &[65534, 65535, 0, 1], t0)
                .is_some()
        );
        // Only seq 65534 (segment 0) + later packets 2..=4 arrived -> not confirmed yet, not +8 yet.
        let (h_partial, b_partial) = build_sack_from_received(&[65534, 2, 3, 4]);
        probe_ok.on_sack_feedback_at(4, h_partial, b_partial, t0 + Duration::from_millis(5));
        assert_eq!(probe_ok.state(), GsoProbeState::Probing);

        // Segment 2 (seq 0) arrives via SACK -> acked_mask has bits 0 & 2 -> Confirmed!
        let (h_ok, b_ok) = build_sack_from_received(&[65534, 0, 2, 3, 4]);
        probe_ok.on_sack_feedback_at(4, h_ok, b_ok, t0 + Duration::from_millis(8));
        assert_eq!(probe_ok.state(), GsoProbeState::Confirmed);

        // Case 2: Wraparound blackhole across [65534, 65535, 0, 1], where max_probe_seq MUST be 1
        // (not 65535!). Advancing to seq 8 is only +7 past 1 (still waiting); seq 9 is +8 -> fails!
        let probe_bh = GsoProbeController::new(64);
        assert!(
            probe_bh
                .try_begin_probe(4, &[65534, 65535, 0, 1], t0)
                .is_some()
        );

        let (h_plus7, b_plus7) = build_sack_from_received(&[2, 3, 4, 5, 6, 7, 8]);
        probe_bh.on_sack_feedback_at(4, h_plus7, b_plus7, t0 + Duration::from_millis(5));
        assert!(
            !probe_bh.ready_for_probe_at(t0 + Duration::from_millis(5)),
            "seq 8 is only +7 past wrap-aware max_probe_seq=1; must still be in flight"
        );

        let (h_plus8, b_plus8) = build_sack_from_received(&[2, 3, 4, 5, 6, 7, 8, 9]);
        probe_bh.on_sack_feedback_at(4, h_plus8, b_plus8, t0 + Duration::from_millis(6));
        assert_eq!(probe_bh.state(), GsoProbeState::Probing);
        assert!(!probe_bh.ready_for_probe_at(t0 + Duration::from_millis(100)));

        // After cooldown, Attempt 2 wraps across [65535, 0] and blackholes at seq 8 (+8 past 0).
        let t2 = t0 + Duration::from_millis(6) + GSO_PROBE_RETRY_COOLDOWN;
        assert!(probe_bh.ready_for_probe_at(t2));
        assert!(probe_bh.try_begin_probe(4, &[65535, 0], t2).is_some());
        let (h2, b2) = build_sack_from_received(&[1, 2, 3, 4, 5, 6, 7, 8]);
        probe_bh.on_sack_feedback_at(4, h2, b2, t2 + Duration::from_millis(5));
        assert_eq!(probe_bh.state(), GsoProbeState::Disabled);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gso_probe_stale_timeout_without_any_sack_retries_once_then_disables() {
        let (mut tx_cipher, _) = make_test_cipher_pair(&[0xD5u8; 32], b"gso-probe-stale");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dst = rx_sock.local_addr().unwrap();

        let sender = MockGsoSender::new(64, MockGsoBehavior::SilentBlackhole);
        let pool = PacketPool::jumbo(64);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(64);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);
        let gso_probe = GsoProbeController::new(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        let t0 = Instant::now();
        let payload = vec![0x66u8; 900];

        // Attempt 1 sent at t0; NO SACK ever arrives.
        let mut b1: Vec<TxJob> = (1u16..=4)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut b1,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 1);
        assert_eq!(gso_probe.state(), GsoProbeState::Probing);

        // Before 2s stale timeout: still in flight -> sends singly.
        let mut b_mid: Vec<TxJob> = (5u16..=8)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut b_mid,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0 + Duration::from_millis(1900)),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 1);

        // At t0 + 2s: TX thread expires Attempt 1 and enters 250ms retry cooldown.
        let t_stale1 = t0 + GSO_PROBE_STALE_TIMEOUT;
        let mut b_exp1: Vec<TxJob> = (9u16..=12)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut b_exp1,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t_stale1),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 1);
        assert_eq!(gso_probe.state(), GsoProbeState::Probing);

        // At t_stale1 + 250ms: Attempt 2 launches.
        let t_retry = t_stale1 + GSO_PROBE_RETRY_COOLDOWN;
        let mut b2: Vec<TxJob> = (13u16..=16)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut b2,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t_retry),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 2);

        // At t_retry + 2s: Attempt 2 expires with no SACK -> permanently Disabled!
        let t_stale2 = t_retry + GSO_PROBE_STALE_TIMEOUT;
        let mut b3: Vec<TxJob> = (17u16..=20)
            .map(|seq| make_tx_job_with_stream(&pool, dst, 0, 0, seq, &payload))
            .collect();
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut b3,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t_stale2),
        );
        assert_eq!(gso_probe.state(), GsoProbeState::Disabled);
        assert_eq!(gso_batch.planner.max_gso(), 1);
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn gso_probe_handles_active_timeout_unsupported_error_transient_rollback_and_control_exclusion()
    {
        let t0 = Instant::now();

        // 1. Active feedback timeout (500ms) fails probe even when highest_packet_seq < max_probe_seq + 8.
        let p_active = GsoProbeController::new(64);
        assert!(p_active.try_begin_probe(1, &[10, 11, 12, 13], t0).is_some());
        p_active.on_sack_feedback_at(1, 15, 0b1, t0 + Duration::from_millis(400));
        assert!(!p_active.ready_for_probe_at(t0 + Duration::from_millis(400)));
        p_active.on_sack_feedback_at(1, 15, 0b1, t0 + Duration::from_millis(500));
        assert_eq!(p_active.state(), GsoProbeState::Probing);
        assert!(p_active.ready_for_probe_at(t0 + Duration::from_millis(750)));

        // 2. initial_max_gso <= 1 starts directly in Disabled.
        assert_eq!(GsoProbeController::new(1).state(), GsoProbeState::Disabled);
        assert_eq!(GsoProbeController::new(0).state(), GsoProbeState::Disabled);

        // 3. ControlSync (type 7) and mixed stream_id packets never corrupt a probe batch;
        //    transient GSO error rolls back ProbingInFlight -> ProbingIdle; unsupported -> Disabled.
        let (mut tx_cipher, _) = make_test_cipher_pair(&[0xD6u8; 32], b"gso-probe-edge");
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dst = rx_sock.local_addr().unwrap();
        let pool = PacketPool::jumbo(32);
        let tx_ring = PriorityTxQueue::<TxJob>::with_capacity(32);
        let telemetry = TransportTelemetry::new();
        let mtu = Mutex::new(MtuDiscovery::new(MtuConfig::default()));
        let shutdown = AtomicBool::new(false);

        let sender = MockGsoSender::new(
            64,
            MockGsoBehavior::FailAndDropMaxGso {
                err_kind: io::ErrorKind::WouldBlock,
                raw_os_error: None,
                next_max_gso: 16,
            },
        );
        let gso_probe = GsoProbeController::new(sender.max_gso_segments());
        let mut gso_batch = GsoTxBatch::new(sender.max_gso_segments(), MAX_GSO_PAYLOAD_BYTES);

        // Two ControlSync packets (type 7): must send singly and NOT launch a probe.
        let mut ctrl_batch = vec![
            make_tx_job_with_stream(&pool, dst, 0, 7, 1, &[0u8; 16]),
            make_tx_job_with_stream(&pool, dst, 0, 7, 2, &[0u8; 16]),
        ];
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut ctrl_batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 0);
        assert!(gso_probe.ready_for_probe_at(t0));

        // Transient WouldBlock during probe: falls back singly AND rolls back probe to ProbingIdle
        // so SACK for those single fallback packets CANNOT falsely confirm GSO!
        let mut media_batch = vec![
            make_tx_job_with_stream(&pool, dst, 0, 0, 10, &[0xAAu8; 800]),
            make_tx_job_with_stream(&pool, dst, 0, 0, 11, &[0xBBu8; 800]),
        ];
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut media_batch,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0),
        );
        assert_eq!(sender.gso_calls.lock().unwrap().len(), 1);
        gso_probe.on_sack_feedback_at(0, 11, 0b1, t0 + Duration::from_millis(2));
        assert_eq!(
            gso_probe.state(),
            GsoProbeState::Probing,
            "fallback single packets after transient GSO error must NOT falsely confirm GSO"
        );
        assert!(gso_probe.ready_for_probe_at(t0 + Duration::from_millis(2)));

        // Unsupported OS error during Probing immediately locks Disabled.
        *sender.behavior.lock().unwrap() = MockGsoBehavior::FailAndDropMaxGso {
            err_kind: io::ErrorKind::Unsupported,
            raw_os_error: None,
            next_max_gso: 1,
        };
        let mut media_batch2 = vec![
            make_tx_job_with_stream(&pool, dst, 0, 0, 12, &[0xCCu8; 800]),
            make_tx_job_with_stream(&pool, dst, 0, 0, 13, &[0xDDu8; 800]),
        ];
        process_tx_batch_at(
            &sender,
            &mut tx_cipher,
            &tx_ring,
            &mut media_batch2,
            &mut gso_batch,
            &gso_probe,
            &telemetry,
            &mtu,
            &NoopPacer,
            &shutdown,
            Some(t0 + Duration::from_millis(5)),
        );
        assert_eq!(gso_probe.state(), GsoProbeState::Disabled);
        assert_eq!(gso_batch.planner.max_gso(), 1);
    }
}
