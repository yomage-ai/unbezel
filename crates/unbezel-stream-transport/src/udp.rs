use std::{
    collections::VecDeque,
    fmt,
    io::{self, IoSliceMut},
    net::{SocketAddr, UdpSocket},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use quinn::udp::{RecvMeta, UdpSockRef, UdpSocketState};

use crate::{
    crypto::{
        MediaCipher, MediaRxCipher, MediaTxCipher, USP_CRYPTO_OVERHEAD, USP_HEADER_LEN, USP_VERSION,
    },
    error::{CryptoError, TransportError},
    mtu::{MtuConfig, MtuDiscovery},
    pool::{LAN_JUMBO_MTU_BYTES, PacketBuf, PacketPool},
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
    /// Computes how long the TX thread should wait before sending a datagram of `wire_bytes`.
    /// Returning [`Duration::ZERO`] transmits immediately.
    fn pace_delay(&self, wire_bytes: usize, now: Instant) -> Duration;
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

/// Zero-overhead no-op pacer transmitting immediately.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPacer;

impl PacerHook for NoopPacer {
    #[inline]
    fn pace_delay(&self, _wire_bytes: usize, _now: Instant) -> Duration {
        Duration::ZERO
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
/// dedicated urgent capacity, zero steady-state heap allocations, and urgent-preemptible
/// pacing waits.
#[derive(Debug)]
pub(crate) struct PriorityTxQueue<T> {
    inner: Mutex<PriorityTxState<T>>,
    not_empty: Condvar,
    total_len_hint: AtomicUsize,
    urgent_len_hint: AtomicUsize,
    bulk_capacity: usize,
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

impl<T> PriorityTxQueue<T> {
    pub(crate) fn with_capacity(bulk_capacity: usize) -> Self {
        let bulk_cap = bulk_capacity.max(16);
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
            bulk_capacity: bulk_cap,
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
        let urgent_len = guard.urgent.len();
        let total_len = urgent_len + guard.interactive.len() + guard.bulk.len();
        self.urgent_len_hint.store(urgent_len, Ordering::Release);
        self.total_len_hint.store(total_len, Ordering::Release);
        let wake = guard.waiters > 0;
        drop(guard);
        if wake {
            self.not_empty.notify_one();
        }
        Ok(())
    }

    #[inline]
    fn pop_highest_locked(state: &mut PriorityTxState<T>) -> Option<T> {
        state
            .urgent
            .pop_front()
            .or_else(|| state.interactive.pop_front())
            .or_else(|| state.bulk.pop_front())
    }

    #[inline]
    fn sync_hints(&self, state: &PriorityTxState<T>) {
        let urgent_len = state.urgent.len();
        let total_len = urgent_len + state.interactive.len() + state.bulk.len();
        self.urgent_len_hint.store(urgent_len, Ordering::Release);
        self.total_len_hint.store(total_len, Ordering::Release);
    }

    #[inline]
    pub(crate) fn try_pop(&self) -> Option<T> {
        if self.total_len_hint.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let item = Self::pop_highest_locked(&mut guard);
        self.sync_hints(&guard);
        item
    }

    #[inline]
    pub(crate) fn try_pop_urgent(&self) -> Option<T> {
        if self.urgent_len_hint.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let item = guard.urgent.pop_front();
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
            let Some(item) = Self::pop_highest_locked(&mut guard) else {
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
            if let Some(item) = Self::pop_highest_locked(&mut guard) {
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
            let Some(item) = Self::pop_highest_locked(&mut guard) else {
                break;
            };
            out.push(item);
            popped += 1;
        }
        self.sync_hints(&guard);
        popped
    }

    /// Waits until `deadline`, returning immediately with `Some(item)` if an [`TxPriority::Urgent`]
    /// packet arrives before `deadline`, or `None` once `deadline` expires or `shutdown` is set.
    pub(crate) fn wait_urgent_or_deadline(
        &self,
        deadline: Instant,
        shutdown: &AtomicBool,
    ) -> Option<T> {
        loop {
            if let Some(item) = self.try_pop_urgent() {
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
                    if self.urgent_len_hint.load(Ordering::Acquire) > 0
                        && let Some(item) = self.try_pop_urgent()
                    {
                        return Some(item);
                    }
                    std::hint::spin_loop();
                }
                return None;
            }
            let wait_dur = rem.saturating_sub(PACE_SPIN_THRESHOLD);
            let Ok(mut guard) = self.inner.lock() else {
                return None;
            };
            if let Some(item) = guard.urgent.pop_front() {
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
                    if let Some(item) = next_guard.urgent.pop_front() {
                        self.sync_hints(&next_guard);
                        return Some(item);
                    }
                }
                Err(_) => return None,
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

struct TxJob {
    buf: PacketBuf,
    dst: SocketAddr,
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
/// Spawns one dedicated OS TX thread (in-place AEAD seal + microsecond pacing + `sendto`)
/// and one dedicated OS RX thread (batched non-blocking burst drain up to 64 packets/wake
/// via `quinn::udp::UdpSocketState::recv` + in-place AEAD open + per-stream anti-replay).
pub struct UdpMediaTransport {
    local_addr: SocketAddr,
    peer_addr: Arc<Mutex<SocketAddr>>,
    socket_buffers: SocketBufferReport,
    pool: PacketPool,
    tx_ring: Arc<PriorityTxQueue<TxJob>>,
    rx_ring: Arc<BoundedRing<ReceivedPacket>>,
    telemetry: Arc<TransportTelemetry>,
    mtu: Arc<Mutex<MtuDiscovery>>,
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
        let tx_ring = Arc::new(PriorityTxQueue::with_capacity(config.tx_queue_capacity));
        let rx_ring = Arc::new(BoundedRing::with_capacity(config.rx_queue_capacity));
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

        let tx_handle = {
            let tx_ring = Arc::clone(&tx_ring);
            let telemetry = Arc::clone(&telemetry);
            let mtu = Arc::clone(&mtu);
            let pacer = config.pacer;
            let tx_epoch_rotations = Arc::clone(&tx_epoch_rotations);
            let shutdown = Arc::clone(&shutdown);
            let poll_mode = config.poll_mode;
            thread::Builder::new()
                .name("usp-udp-tx".to_owned())
                .spawn(move || {
                    run_tx_loop(
                        &socket,
                        tx_cipher,
                        &tx_ring,
                        &telemetry,
                        &mtu,
                        pacer.as_ref(),
                        &tx_epoch_rotations,
                        &shutdown,
                        poll_mode,
                    );
                })?
        };

        let rx_handle = {
            let mut rx_ctx = RxLoopContext {
                socket: rx_socket,
                udp_state,
                rx_cipher,
                pool: pool.clone(),
                rx_ring: Arc::clone(&rx_ring),
                telemetry: Arc::clone(&telemetry),
                peer_addr: Arc::clone(&peer_addr),
                shutdown: Arc::clone(&shutdown),
                poll_mode: config.poll_mode,
                max_rx_burst,
                allow_peer_roaming: config.allow_peer_roaming,
            };
            thread::Builder::new()
                .name("usp-udp-rx".to_owned())
                .spawn(move || {
                    rx_ctx.run();
                })?
        };

        Ok(Self {
            local_addr,
            peer_addr,
            socket_buffers,
            pool,
            tx_ring,
            rx_ring,
            telemetry,
            mtu,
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
        if self
            .tx_ring
            .try_push(
                priority,
                TxJob {
                    buf: packet,
                    dst,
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

#[allow(clippy::too_many_arguments)]
fn run_tx_loop(
    socket: &UdpSocket,
    mut tx_cipher: MediaTxCipher,
    tx_ring: &PriorityTxQueue<TxJob>,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
    pacer: &dyn PacerHook,
    tx_epoch_rotations: &AtomicU64,
    shutdown: &AtomicBool,
    poll_mode: PollMode,
) {
    let mut batch: Vec<TxJob> = Vec::with_capacity(TX_BATCH_MAX);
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

        for mut job in batch.drain(..) {
            // Always preempt bulk traffic if urgent packets arrived while draining this batch.
            while let Some(urgent) = tx_ring.try_pop_urgent() {
                seal_and_send_udp_job(socket, &mut tx_cipher, urgent, telemetry, mtu);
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

            if !job.bypass_pacer {
                let delay = pacer.pace_delay(wire_len, Instant::now());
                if !delay.is_zero() {
                    let deadline = Instant::now() + delay;
                    while let Some(urgent) = tx_ring.wait_urgent_or_deadline(deadline, shutdown) {
                        seal_and_send_udp_job(socket, &mut tx_cipher, urgent, telemetry, mtu);
                    }
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                }
            }

            if let Err(err) = send_with_wouldblock_retry(socket, job.buf.as_slice(), job.dst) {
                telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
                if is_emsgsize(&err)
                    && let Ok(mut guard) = mtu.lock()
                {
                    guard.on_send_emsgsize(wire_len, Instant::now());
                }
                continue;
            }

            telemetry.tx_packets.fetch_add(1, Ordering::Relaxed);
            telemetry
                .tx_bytes
                .fetch_add(wire_len as u64, Ordering::Relaxed);
            telemetry
                .tx_plaintext_bytes
                .fetch_add(payload_len as u64, Ordering::Relaxed);
        }
    }
}

#[inline]
fn seal_and_send_udp_job(
    socket: &UdpSocket,
    tx_cipher: &mut MediaTxCipher,
    mut job: TxJob,
    telemetry: &TransportTelemetry,
    mtu: &Mutex<MtuDiscovery>,
) {
    let plain_frame_len = job.buf.len();
    if plain_frame_len < USP_HEADER_LEN {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let payload_len = plain_frame_len - USP_HEADER_LEN;
    let Ok(wire_len) = tx_cipher.seal_in_place(job.buf.as_full_mut(), payload_len) else {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        return;
    };
    job.buf.set_len(wire_len);

    if let Err(err) = send_with_wouldblock_retry(socket, job.buf.as_slice(), job.dst) {
        telemetry.tx_errors.fetch_add(1, Ordering::Relaxed);
        if is_emsgsize(&err)
            && let Ok(mut guard) = mtu.lock()
        {
            guard.on_send_emsgsize(wire_len, Instant::now());
        }
        return;
    }

    telemetry.tx_packets.fetch_add(1, Ordering::Relaxed);
    telemetry
        .tx_bytes
        .fetch_add(wire_len as u64, Ordering::Relaxed);
    telemetry
        .tx_plaintext_bytes
        .fetch_add(payload_len as u64, Ordering::Relaxed);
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

struct RxLoopContext {
    socket: UdpSocket,
    udp_state: Option<UdpSocketState>,
    rx_cipher: MediaRxCipher,
    pool: PacketPool,
    rx_ring: Arc<BoundedRing<ReceivedPacket>>,
    telemetry: Arc<TransportTelemetry>,
    peer_addr: Arc<Mutex<SocketAddr>>,
    shutdown: Arc<AtomicBool>,
    poll_mode: PollMode,
    max_rx_burst: usize,
    allow_peer_roaming: bool,
}

impl RxLoopContext {
    fn run(&mut self) {
        let batch_cap = quinn::udp::BATCH_SIZE.min(self.max_rx_burst).max(1);
        let mut staged: Vec<PacketBuf> = Vec::with_capacity(batch_cap);
        let mut metas = [RecvMeta::default(); quinn::udp::BATCH_SIZE];
        let mut decrypted_batch: Vec<ReceivedPacket> = Vec::with_capacity(self.max_rx_burst);
        let mut idle_polls: u32 = 0;

        self.pool.try_acquire_batch(&mut staged, batch_cap);

        while !self.shutdown.load(Ordering::Acquire) {
            if staged.len() < batch_cap {
                let need = batch_cap - staged.len();
                self.pool.try_acquire_batch(&mut staged, need);
            }
            if staged.is_empty() {
                self.telemetry
                    .rx_queue_drops
                    .fetch_add(1, Ordering::Relaxed);
                thread::sleep(Duration::from_micros(100));
                continue;
            }

            decrypted_batch.clear();
            let drained_total = match self.poll_mode {
                PollMode::SpinYield {
                    spin_iters,
                    yield_iters,
                    idle_sleep,
                } => {
                    let drained =
                        self.drain_nonblocking_burst(&mut staged, &mut metas, &mut decrypted_batch);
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
                    let drained = self.recv_blocking_then_burst(
                        batch_cap,
                        &mut staged,
                        &mut metas,
                        &mut decrypted_batch,
                    );
                    if drained == 0 {
                        continue;
                    }
                    drained
                }
            };

            self.telemetry.rx_batches.fetch_add(1, Ordering::Relaxed);
            self.telemetry
                .rx_max_batch_size
                .fetch_max(drained_total as u64, Ordering::Relaxed);

            if !decrypted_batch.is_empty() {
                let dropped = self.rx_ring.try_push_batch(&mut decrypted_batch);
                if dropped > 0 {
                    self.telemetry
                        .rx_queue_drops
                        .fetch_add(dropped as u64, Ordering::Relaxed);
                }
            }
        }
    }

    fn recv_blocking_then_burst(
        &mut self,
        batch_cap: usize,
        staged: &mut Vec<PacketBuf>,
        metas: &mut [RecvMeta; quinn::udp::BATCH_SIZE],
        decrypted_batch: &mut Vec<ReceivedPacket>,
    ) -> usize {
        let mut pkt = staged.remove(0);
        if let Ok((n, src)) = self.socket.recv_from(pkt.as_full_mut()) {
            let recv_at = Instant::now();
            if let Some(received) = self.process_datagram(pkt, n, src, recv_at) {
                decrypted_batch.push(received);
            }
            let mut drained = 1usize;
            if self.max_rx_burst > 1 && self.socket.set_nonblocking(true).is_ok() {
                if staged.len() < batch_cap {
                    let need = batch_cap - staged.len();
                    self.pool.try_acquire_batch(staged, need);
                }
                drained += self.drain_nonblocking_burst_from(1, staged, metas, decrypted_batch);
                let _ = self.socket.set_nonblocking(false);
            }
            drained
        } else {
            staged.push(pkt);
            0
        }
    }

    fn drain_nonblocking_burst(
        &mut self,
        staged: &mut Vec<PacketBuf>,
        metas: &mut [RecvMeta; quinn::udp::BATCH_SIZE],
        decrypted_batch: &mut Vec<ReceivedPacket>,
    ) -> usize {
        self.drain_nonblocking_burst_from(0, staged, metas, decrypted_batch)
    }

    fn drain_nonblocking_burst_from(
        &mut self,
        initial: usize,
        staged: &mut Vec<PacketBuf>,
        metas: &mut [RecvMeta; quinn::udp::BATCH_SIZE],
        decrypted_batch: &mut Vec<ReceivedPacket>,
    ) -> usize {
        let mut drained = 0usize;
        while initial + drained < self.max_rx_burst {
            let remaining = self.max_rx_burst - (initial + drained);
            if staged.is_empty() {
                let need = remaining.min(quinn::udp::BATCH_SIZE);
                if self.pool.try_acquire_batch(staged, need) == 0 {
                    self.telemetry
                        .rx_queue_drops
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }

            let to_read = staged.len().min(quinn::udp::BATCH_SIZE).min(remaining);
            if self.udp_state.is_some() {
                let Some(n) = self.recv_batch_via_state(to_read, staged, metas, decrypted_batch)
                else {
                    break;
                };
                drained += n;
                let next_target =
                    (self.max_rx_burst - (initial + drained)).min(quinn::udp::BATCH_SIZE);
                if staged.len() < next_target {
                    let need = next_target - staged.len();
                    self.pool.try_acquire_batch(staged, need);
                }
            } else {
                let mut pkt = staged.remove(0);
                match self.socket.recv_from(pkt.as_full_mut()) {
                    Ok((n, src)) => {
                        let recv_at = Instant::now();
                        drained += 1;
                        if let Some(received) = self.process_datagram(pkt, n, src, recv_at) {
                            decrypted_batch.push(received);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                        staged.push(pkt);
                    }
                    Err(_) => {
                        staged.push(pkt);
                        break;
                    }
                }
            }
        }
        drained
    }

    fn recv_batch_via_state(
        &mut self,
        to_read: usize,
        staged: &mut Vec<PacketBuf>,
        metas: &mut [RecvMeta; quinn::udp::BATCH_SIZE],
        decrypted_batch: &mut Vec<ReceivedPacket>,
    ) -> Option<usize> {
        let st = self.udp_state.as_ref()?;
        let recv_res = {
            let mut io_slices: [IoSliceMut<'_>; quinn::udp::BATCH_SIZE] =
                std::array::from_fn(|_| IoSliceMut::new(&mut []));
            for (slot, pkt) in io_slices[..to_read]
                .iter_mut()
                .zip(staged[..to_read].iter_mut())
            {
                *slot = IoSliceMut::new(pkt.as_full_mut());
            }
            st.recv(
                UdpSockRef::from(&self.socket),
                &mut io_slices[..to_read],
                &mut metas[..to_read],
            )
        };

        match recv_res {
            Ok(n) if n > 0 => {
                let recv_at = Instant::now();
                for (mut pkt, meta) in staged.drain(0..n).zip(metas[..n].iter()) {
                    if meta.len == 0 {
                        continue;
                    }
                    if meta.stride > 0 && meta.stride < meta.len {
                        let valid_len = meta.len.min(pkt.capacity());
                        pkt.set_len(valid_len);
                        self.handle_gro_buffer(&pkt, meta, recv_at, decrypted_batch);
                    } else if let Some(received) =
                        self.process_datagram(pkt, meta.len, meta.addr, recv_at)
                    {
                        self.push_decrypted(received, decrypted_batch);
                    }
                }
                Some(n)
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Some(0),
            Ok(_) | Err(_) => None,
        }
    }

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

    fn handle_gro_buffer(
        &mut self,
        gro_buf: &PacketBuf,
        meta: &RecvMeta,
        recv_at: Instant,
        decrypted_batch: &mut Vec<ReceivedPacket>,
    ) {
        let backing = gro_buf.as_full_slice();
        let total = meta.len.min(backing.len());
        let stride = meta.stride.max(1);
        let mut offset = 0;
        while offset < total {
            let seg_len = (total - offset).min(stride);
            let Some(mut seg_buf) = self.pool.try_acquire() else {
                self.telemetry
                    .rx_queue_drops
                    .fetch_add(1, Ordering::Relaxed);
                break;
            };
            if seg_buf
                .copy_from_slice(&backing[offset..offset + seg_len])
                .is_ok()
                && let Some(received) = self.process_datagram(seg_buf, seg_len, meta.addr, recv_at)
            {
                self.push_decrypted(received, decrypted_batch);
            }
            offset += seg_len;
        }
    }

    #[inline]
    fn process_datagram(
        &mut self,
        mut pkt: PacketBuf,
        wire_len: usize,
        src: SocketAddr,
        recv_at: Instant,
    ) -> Option<ReceivedPacket> {
        if !self.allow_peer_roaming
            && let Ok(guard) = self.peer_addr.lock()
            && *guard != src
        {
            self.telemetry
                .rx_decrypt_failures
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if wire_len < USP_CRYPTO_OVERHEAD || wire_len > pkt.capacity() {
            self.telemetry
                .rx_decrypt_failures
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if (pkt.as_full_mut()[0] >> 4) != USP_VERSION {
            self.telemetry
                .rx_decrypt_failures
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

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

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer: SocketAddr = "127.0.0.1:42424".parse().unwrap();
        let pool = PacketPool::jumbo(16);
        let rx_ring = Arc::new(BoundedRing::with_capacity(16));
        let telemetry = Arc::new(TransportTelemetry::new());
        let mut ctx = RxLoopContext {
            socket,
            udp_state: None,
            rx_cipher,
            pool: pool.clone(),
            rx_ring: Arc::clone(&rx_ring),
            telemetry: Arc::clone(&telemetry),
            peer_addr: Arc::new(Mutex::new(peer)),
            shutdown: Arc::new(AtomicBool::new(false)),
            poll_mode: PollMode::default(),
            max_rx_burst: RX_BURST_MAX,
            allow_peer_roaming: false,
        };

        // Pack 3 sealed USP packets into a single GRO buffer (2 full-stride + 1 shorter tail).
        // Deliberately leave `gro_buf.len() == 0` (matching raw `as_full_mut()` socket recv).
        let stride = 128usize;
        let full_payload_len = stride - USP_CRYPTO_OVERHEAD;
        let tail_payload_len = 40usize;
        let mut gro_buf = pool.try_acquire().unwrap();
        assert_eq!(gro_buf.len(), 0);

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
            gro_buf.as_full_mut()[offset..offset + wire_len].copy_from_slice(&seg[..wire_len]);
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
        ctx.handle_gro_buffer(&gro_buf, &meta, Instant::now(), &mut decrypted_batch);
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

        let mut c_cfg = UdpTransportConfig::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            server.local_addr(),
        );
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
        // then enqueue an urgent AudioFrame (type 5).
        thread::sleep(Duration::from_millis(5));
        let t0 = Instant::now();
        let mut audio = client.pool().try_acquire().unwrap();
        WireHeader {
            packet_type: 5,
            packet_seq: 100,
            frame_id: 100,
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
}
