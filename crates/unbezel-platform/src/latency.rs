//! Lock-free, zero-allocation hook callback latency instrumentation and dispatcher.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{SyncSender, TrySendError},
    },
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::traits::PlatformEvent;

const RING_CAPACITY: usize = 1024;

/// Summary of OS hook callback dwell times (used by M2 performance gate `<= 500 us`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookLatencySnapshot {
    pub samples: usize,
    pub dropped_events: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
}

/// Platform-level input capture telemetry for diagnosing pointer stutter, event tap timeouts,
/// recenter warps, and anchor-jump suppressions without leaking user input content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureDiagnostics {
    pub backend: String,
    pub hook_latency: HookLatencySnapshot,
    pub pointer_move_events: u64,
    pub pointer_delta_events: u64,
    pub anchor_recenter_warps: u64,
    pub tap_disabled_by_timeout: u64,
    pub anchor_jumps_suppressed: u64,
    pub input_monitoring_fallback: bool,
}

/// Platform-level synthetic input injection telemetry (latency, UIPI blocks, elevated helper status).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InjectorDiagnostics {
    pub backend: String,
    pub move_delta_calls: u64,
    pub warp_calls: u64,
    pub inject_latency: HookLatencySnapshot,
    pub uipi_blocked_count: u64,
    pub helper_failed_count: u64,
    pub elevated_helper_connected: bool,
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

    /// Dispatches a hook event using non-blocking `try_send` and records `try_send` dwell time.
    pub fn dispatch(&self, event: PlatformEvent) {
        let start = Instant::now();
        if let Err(TrySendError::Full(_)) = self.tx.try_send(event) {
            self.tracker.record_drop();
        }
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        self.tracker.record_ns(elapsed_ns);
    }

    /// Dispatches a hook event without recording a standalone timing sample; pair with
    /// [`Self::record_callback_duration`] at callback exit to measure total OS hook dwell time
    /// including cursor warps and anchor checks.
    pub fn dispatch_unmeasured(&self, event: PlatformEvent) {
        let _ = self.try_dispatch_unmeasured(event);
    }

    /// Non-blocking dispatch without recording a latency sample, returning `true` only when the
    /// event was actually enqueued. Stateful pollers (e.g. foreground fullscreen trackers) use
    /// this to avoid advancing cached state when a momentary channel backpressure drops an update.
    pub fn try_dispatch_unmeasured(&self, event: PlatformEvent) -> bool {
        match self.tx.try_send(event) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.tracker.record_drop();
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Records the full elapsed wall-clock duration of an OS input hook callback.
    pub fn record_callback_duration(&self, callback_start: Instant) {
        self.tracker
            .record_ns(callback_start.elapsed().as_nanos() as u64);
    }

    /// Starts a scoped guard that records the entire callback duration upon drop (even across
    /// early returns and OS cursor warp calls).
    pub fn measure_callback(&self) -> CallbackDurationGuard<'_> {
        CallbackDurationGuard {
            dispatcher: self,
            start: Instant::now(),
        }
    }
}

/// RAII timer that records total OS hook callback duration on drop.
#[derive(Debug)]
pub struct CallbackDurationGuard<'a> {
    dispatcher: &'a HookDispatcher,
    start: Instant,
}

impl Drop for CallbackDurationGuard<'_> {
    fn drop(&mut self) {
        self.dispatcher.record_callback_duration(self.start);
    }
}
