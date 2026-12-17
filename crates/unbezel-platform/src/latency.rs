//! Lock-free, zero-allocation hook callback latency instrumentation and dispatcher.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{SyncSender, TrySendError},
    },
    time::Instant,
};

use crate::traits::PlatformEvent;

const RING_CAPACITY: usize = 1024;

/// Summary of OS hook callback dwell times (used by M2 performance gate `<= 500 us`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookLatencySnapshot {
    pub samples: usize,
    pub dropped_events: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
}

/// Fixed-size atomic ring buffer recording hook callback durations without locks or heap allocations.
#[derive(Debug)]
pub struct HookLatencyTracker {
    ring: [AtomicU64; RING_CAPACITY],
    write_idx: AtomicUsize,
    total_recorded: AtomicU64,
    dropped_events: AtomicU64,
}

impl Default for HookLatencyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HookLatencyTracker {
    pub fn new() -> Self {
        Self {
            ring: std::array::from_fn(|_| AtomicU64::new(0)),
            write_idx: AtomicUsize::new(0),
            total_recorded: AtomicU64::new(0),
            dropped_events: AtomicU64::new(0),
        }
    }

    /// Records a single callback duration in nanoseconds (O(1), lock-free, 0 allocations).
    pub fn record_ns(&self, duration_ns: u64) {
        let slot = self.write_idx.fetch_add(1, Ordering::Relaxed) % RING_CAPACITY;
        self.ring[slot].store(duration_ns, Ordering::Relaxed);
        self.total_recorded.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_drop(&self) {
        self.dropped_events.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> HookLatencySnapshot {
        let total = self.total_recorded.load(Ordering::Relaxed) as usize;
        let count = total.min(RING_CAPACITY);
        let dropped = self.dropped_events.load(Ordering::Relaxed);
        if count == 0 {
            return HookLatencySnapshot {
                dropped_events: dropped,
                ..HookLatencySnapshot::default()
            };
        }

        let mut samples = Vec::with_capacity(count);
        for slot in self.ring.iter().take(count) {
            samples.push(slot.load(Ordering::Relaxed));
        }
        samples.sort_unstable();

        let p = |pct: usize| samples[((samples.len() - 1) * pct) / 100];
        HookLatencySnapshot {
            samples: count,
            dropped_events: dropped,
            p50_ns: p(50),
            p95_ns: p(95),
            p99_ns: p(99),
            max_ns: *samples.last().unwrap_or(&0),
        }
    }
}

/// Non-blocking callback dispatcher shared across Windows hooks, macOS event taps, and M2 gates.
#[derive(Debug, Clone)]
pub struct HookDispatcher {
    tx: SyncSender<PlatformEvent>,
    tracker: Arc<HookLatencyTracker>,
}

impl HookDispatcher {
    pub fn new(tx: SyncSender<PlatformEvent>, tracker: Arc<HookLatencyTracker>) -> Self {
        Self { tx, tracker }
    }

    pub fn tracker(&self) -> &Arc<HookLatencyTracker> {
        &self.tracker
    }

    /// Dispatches a hook event using non-blocking `try_send` and records exact callback dwell time.
    pub fn dispatch(&self, event: PlatformEvent) {
        let start = Instant::now();
        if let Err(TrySendError::Full(_)) = self.tx.try_send(event) {
            self.tracker.record_drop();
        }
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        self.tracker.record_ns(elapsed_ns);
    }
}
