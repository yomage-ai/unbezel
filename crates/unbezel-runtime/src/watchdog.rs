//! Lightweight UI main-thread & input-hook stall watchdog.
//!
//! Tracks active UI frame / callback execution windows with zero heap allocation and zero lock
//! contention on the hot path (two relaxed/release atomic stores per frame). A quiet background
//! monitor thread detects in-flight stalls even if the main thread blocks completely, updating
//! monotonic counters surfaced in [`crate::telemetry::DiagnosticsSnapshot`] and recording
//! rate-limited [`crate::telemetry::FlightEventKind::StallDetected`] breadcrumbs.

use std::{
    sync::{
        Arc, Condvar, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use unbezel_core::{LockRank, OrderedMutex};

use crate::{
    crash::record_crash_breadcrumb,
    telemetry::{FlightEvent, FlightEventKind, StreamTraceRecorder},
};

/// Default main-thread UI stall threshold in milliseconds.
pub const DEFAULT_UI_STALL_THRESHOLD_MS: u64 = 250;
/// Default OS input-hook stall threshold in milliseconds (well below Windows LL hook timeout).
pub const DEFAULT_HOOK_STALL_THRESHOLD_MS: u64 = 150;
/// Minimum interval between repeated stall breadcrumb emissions while a single stall persists.
const STALL_LOG_COOLDOWN_MS: u64 = 1_000;

static GLOBAL_UI_STALL_EVENTS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_UI_MAX_STALL_MS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_HOOK_STALL_EVENTS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_HOOK_MAX_STALL_MS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_STALL_SEQ: AtomicU64 = AtomicU64::new(0);
static GLOBAL_STALL_TRACE_RECORDER: OnceLock<OrderedMutex<Option<Weak<StreamTraceRecorder>>>> =
    OnceLock::new();

fn stall_trace_hook() -> &'static OrderedMutex<Option<Weak<StreamTraceRecorder>>> {
    GLOBAL_STALL_TRACE_RECORDER
        .get_or_init(|| OrderedMutex::new(None, LockRank::LEAF, "watchdog::stall_trace_recorder"))
}

/// Binds the active [`StreamTraceRecorder`] so main-thread UI and OS input-hook stalls
/// automatically record a `UiStall` sample and trigger a black-box anomaly freeze.
pub fn bind_stall_trace_recorder(recorder: Weak<StreamTraceRecorder>) {
    let mut guard = stall_trace_hook()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = Some(recorder);
}

/// Snapshot of process-wide stall watchdog counters merged into [`crate::telemetry::TelemetryCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatchdogCounters {
    pub ui_stall_events: u64,
    pub ui_max_stall_ms: u64,
    pub hook_stall_events: u64,
    pub hook_max_stall_ms: u64,
}

/// Reads the current process-wide stall watchdog counters without locking.
#[must_use]
pub fn watchdog_counters_snapshot() -> WatchdogCounters {
    WatchdogCounters {
        ui_stall_events: GLOBAL_UI_STALL_EVENTS.load(Ordering::Relaxed),
        ui_max_stall_ms: GLOBAL_UI_MAX_STALL_MS.load(Ordering::Relaxed),
        hook_stall_events: GLOBAL_HOOK_STALL_EVENTS.load(Ordering::Relaxed),
        hook_max_stall_ms: GLOBAL_HOOK_MAX_STALL_MS.load(Ordering::Relaxed),
    }
}

/// Records an observed OS input-hook callback stall (milliseconds) into process-wide diagnostics.
pub fn record_hook_stall_ms(elapsed_ms: u64) {
    if elapsed_ms < DEFAULT_HOOK_STALL_THRESHOLD_MS {
        return;
    }
    GLOBAL_HOOK_STALL_EVENTS.fetch_add(1, Ordering::Relaxed);
    update_atomic_max(&GLOBAL_HOOK_MAX_STALL_MS, elapsed_ms);
    emit_stall_breadcrumb("input-hook", elapsed_ms, false);
}

/// Records an observed UI main-thread stall (milliseconds) into process-wide diagnostics.
pub fn record_ui_stall_ms(elapsed_ms: u64) {
    GLOBAL_UI_STALL_EVENTS.fetch_add(1, Ordering::Relaxed);
    update_atomic_max(&GLOBAL_UI_MAX_STALL_MS, elapsed_ms);
    emit_stall_breadcrumb("ui-main", elapsed_ms, false);
}

fn update_atomic_max(slot: &AtomicU64, value: u64) {
    let mut cur = slot.load(Ordering::Relaxed);
    while value > cur {
        match slot.compare_exchange_weak(cur, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn emit_stall_breadcrumb(component: &str, elapsed_ms: u64, ongoing: bool) {
    let seq = GLOBAL_STALL_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let detail = if ongoing {
        format!("{component} thread stalled in-flight for {elapsed_ms}ms")
    } else {
        format!("{component} frame/callback took {elapsed_ms}ms")
    };
    record_crash_breadcrumb(&FlightEvent {
        seq,
        ts_ms: now_epoch_ms(),
        kind: FlightEventKind::StallDetected,
        peer_id: None,
        detail,
    });
    let bound = {
        let guard = stall_trace_hook()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().and_then(Weak::upgrade)
    };
    if let Some(recorder) = bound {
        recorder.record_stall(component, elapsed_ms, ongoing);
    }
}

#[derive(Debug)]
struct WatchdogShared {
    label: &'static str,
    origin: Instant,
    threshold_ms: u64,
    /// `0` when idle; otherwise `elapsed_ms_since_origin + 1` of the active in-flight frame.
    in_flight_since_ms: AtomicU64,
    local_stall_events: AtomicU64,
    local_max_stall_ms: AtomicU64,
    stopped: AtomicBool,
    wake_lock: OrderedMutex<bool>,
    wake_cv: Condvar,
}

impl WatchdogShared {
    fn relative_ms(&self) -> u64 {
        (self.origin.elapsed().as_millis() as u64).saturating_add(1)
    }

    fn record_local_and_global_stall(&self, elapsed_ms: u64, ongoing: bool) {
        self.local_stall_events.fetch_add(1, Ordering::Relaxed);
        update_atomic_max(&self.local_max_stall_ms, elapsed_ms);
        GLOBAL_UI_STALL_EVENTS.fetch_add(1, Ordering::Relaxed);
        update_atomic_max(&GLOBAL_UI_MAX_STALL_MS, elapsed_ms);
        emit_stall_breadcrumb(self.label, elapsed_ms, ongoing);
    }
}

/// Background monitor detecting UI main-thread or callback stalls without blocking the hot path.
#[derive(Debug)]
pub struct MainThreadWatchdog {
    shared: Arc<WatchdogShared>,
    handle: Option<JoinHandle<()>>,
}

impl MainThreadWatchdog {
    /// Spawns a quiet watchdog monitoring `label` for frames exceeding `threshold_ms`.
    #[must_use]
    pub fn spawn(label: &'static str, threshold_ms: u64, poll_interval: Duration) -> Self {
        let shared = Arc::new(WatchdogShared {
            label,
            origin: Instant::now(),
            threshold_ms: threshold_ms.max(10),
            in_flight_since_ms: AtomicU64::new(0),
            local_stall_events: AtomicU64::new(0),
            local_max_stall_ms: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            wake_lock: OrderedMutex::new(false, LockRank::LEAF, "watchdog::wake_lock"),
            wake_cv: Condvar::new(),
        });
        let bg = Arc::clone(&shared);
        let poll = poll_interval.max(Duration::from_millis(10));
        let handle = thread::Builder::new()
            .name(format!("unbezel-watchdog-{label}"))
            .spawn(move || {
                let mut last_reported_start: u64 = 0;
                let mut last_report_ms: u64 = 0;
                loop {
                    if bg.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let start_tag = bg.in_flight_since_ms.load(Ordering::Acquire);
                    if start_tag != 0 {
                        let now_tag = bg.relative_ms();
                        let elapsed = now_tag.saturating_sub(start_tag);
                        if elapsed >= bg.threshold_ms {
                            let should_emit = start_tag != last_reported_start
                                || now_tag.saturating_sub(last_report_ms) >= STALL_LOG_COOLDOWN_MS;
                            if should_emit {
                                bg.record_local_and_global_stall(elapsed, true);
                                last_reported_start = start_tag;
                                last_report_ms = now_tag;
                            }
                        }
                    }

                    let guard = bg.wake_lock.lock().unwrap_or_else(PoisonError::into_inner);
                    if *guard || bg.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = guard.wait_condvar_timeout(&bg.wake_cv, poll);
                }
            })
            .ok();
        Self { shared, handle }
    }

    /// Spawns a UI watchdog with default 250ms stall threshold and 100ms quiet poll interval.
    #[must_use]
    pub fn spawn_ui_default() -> Self {
        Self::spawn(
            "ui-main",
            DEFAULT_UI_STALL_THRESHOLD_MS,
            Duration::from_millis(100),
        )
    }

    /// Marks the start of a UI frame / callback; dropping the returned guard marks completion.
    ///
    /// Returns an owned RAII guard (`Arc`-backed) so callers may continue mutably borrowing
    /// `self` during the frame without lifetime conflicts.
    #[inline]
    #[must_use]
    pub fn enter_frame(&self) -> WatchdogFrameGuard {
        let start_tag = self.shared.relative_ms();
        self.shared
            .in_flight_since_ms
            .store(start_tag, Ordering::Release);
        WatchdogFrameGuard {
            shared: Arc::clone(&self.shared),
            start_tag,
        }
    }

    /// Total stall events detected by this watchdog instance.
    #[must_use]
    pub fn local_stall_events(&self) -> u64 {
        self.shared.local_stall_events.load(Ordering::Relaxed)
    }

    /// Longest stall duration (milliseconds) observed by this watchdog instance.
    #[must_use]
    pub fn local_max_stall_ms(&self) -> u64 {
        self.shared.local_max_stall_ms.load(Ordering::Relaxed)
    }
}

impl Drop for MainThreadWatchdog {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        {
            let mut stop = self
                .shared
                .wake_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *stop = true;
            self.shared.wake_cv.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// RAII scope guard returned by [`MainThreadWatchdog::enter_frame`].
#[derive(Debug)]
pub struct WatchdogFrameGuard {
    shared: Arc<WatchdogShared>,
    start_tag: u64,
}

impl Drop for WatchdogFrameGuard {
    #[inline]
    fn drop(&mut self) {
        self.shared.in_flight_since_ms.store(0, Ordering::Release);
        let elapsed = self.shared.relative_ms().saturating_sub(self.start_tag);
        if elapsed >= self.shared.threshold_ms {
            self.shared.record_local_and_global_stall(elapsed, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_detects_in_flight_stall_and_stops_cleanly_on_drop() {
        let wd = MainThreadWatchdog::spawn("test-ui", 25, Duration::from_millis(10));
        {
            let _frame = wd.enter_frame();
            thread::sleep(Duration::from_millis(75));
            assert!(
                wd.local_stall_events() >= 1,
                "monitor thread should detect in-flight stall before frame exits"
            );
        }
        assert!(wd.local_max_stall_ms() >= 25);
        drop(wd);
    }

    #[test]
    fn watchdog_fast_frames_emit_zero_stalls() {
        let wd = MainThreadWatchdog::spawn("test-fast", 100, Duration::from_millis(15));
        for _ in 0..50 {
            let _frame = wd.enter_frame();
        }
        assert_eq!(wd.local_stall_events(), 0);
        assert_eq!(wd.local_max_stall_ms(), 0);
    }
}
