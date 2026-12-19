//! Lightweight fixed-capacity in-process flight recorder and counters for `DeskHubRuntime`.
//!
//! Bounded memory (`DEFAULT_FLIGHT_RING_CAPACITY` = 256 events) with zero-allocation hot-path
//! counters for datagram tx/rx, input coalescing, stale warps, slow-peer evictions, glare
//! tie-breaks, modifier healings, display hot-plugs, bulk transfers, and per-peer RTT statistics.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use unbezel_platform::{CaptureDiagnostics, InjectorDiagnostics, WindowsElevatedInputStatus};
use unbezel_proto::{APP_VERSION, DisplaySpec};

/// Default bounded event ring buffer size for [`FlightRecorder`].
pub const DEFAULT_FLIGHT_RING_CAPACITY: usize = 256;

/// Category of a structured event recorded in [`FlightRecorder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlightEventKind {
    PeerConnected,
    PeerDisconnected,
    GlareResolved,
    SlowPeerEvicted,
    ModifierHealed,
    DisplayUpdated,
    StaleWarpDropped,
    FocusChanged,
    BulkCompleted,
    BulkError,
    DeadMansSwitch,
    PerfSummary,
    UipiBlocked,
    Warning,
}

/// Single timestamped entry stored in the bounded [`FlightRecorder`] ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: FlightEventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    pub detail: String,
}

/// Monotonic runtime telemetry counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryCounters {
    pub datagrams_tx: u64,
    pub datagrams_tx_errors: u64,
    pub datagrams_rx: u64,
    pub pointer_tx_frames: u64,
    pub pointer_rx_frames: u64,
    pub pointer_rx_coalesced_batches: u64,
    pub pointer_rx_coalesced_events: u64,
    pub pointer_rx_max_gap_ms: u64,
    pub coalesced_input_batches: u64,
    pub coalesced_input_events: u64,
    pub stale_warps_dropped: u64,
    pub slow_peer_evictions: u64,
    pub glare_tie_breaks_resolved: u64,
    pub modifier_healings: u64,
    pub display_updates: u64,
    pub bulk_bytes_rx: u64,
    pub bulk_bytes_tx: u64,
    pub bulk_errors: u64,
}

/// Per-peer QUIC RTT summary included in [`DiagnosticsSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerRttStats {
    pub peer_id: String,
    pub remote_addr: String,
    pub is_outbound: bool,
    pub rtt_ms: f64,
    pub min_rtt_ms: f64,
    pub max_rtt_ms: f64,
    pub samples: u64,
}

/// Serializable diagnostics snapshot exposed via `HubCommand::GetDiagnostics` and `IpcCommand::Diagnostics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticsSnapshot {
    pub local_device_id: String,
    pub os: String,
    pub app_version: String,
    pub uptime_ms: u64,
    pub connected_peers: usize,
    pub ring_capacity: usize,
    pub total_events_recorded: u64,
    pub counters: TelemetryCounters,
    pub capture: CaptureDiagnostics,
    pub injector: InjectorDiagnostics,
    pub windows_elevated: WindowsElevatedInputStatus,
    pub log_file_path: Option<String>,
    pub peer_rtt: Vec<PeerRttStats>,
    pub recent_events: Vec<FlightEvent>,
}

impl Default for DiagnosticsSnapshot {
    fn default() -> Self {
        Self::idle("", 0)
    }
}

impl DiagnosticsSnapshot {
    /// Constructs an empty idle snapshot when no `DeskHubRuntime` is currently active.
    pub fn idle(local_device_id: impl Into<String>, connected_peers: usize) -> Self {
        Self {
            local_device_id: local_device_id.into(),
            os: std::env::consts::OS.to_owned(),
            app_version: APP_VERSION.to_owned(),
            uptime_ms: 0,
            connected_peers,
            ring_capacity: DEFAULT_FLIGHT_RING_CAPACITY,
            total_events_recorded: 0,
            counters: TelemetryCounters::default(),
            capture: CaptureDiagnostics::default(),
            injector: InjectorDiagnostics::default(),
            windows_elevated: WindowsElevatedInputStatus::default(),
            log_file_path: None,
            peer_rtt: Vec::new(),
            recent_events: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RttAccumulator {
    min_ms: f64,
    max_ms: f64,
    last_ms: f64,
    samples: u64,
}

impl RttAccumulator {
    fn new(rtt_ms: f64) -> Self {
        Self {
            min_ms: rtt_ms,
            max_ms: rtt_ms,
            last_ms: rtt_ms,
            samples: 1,
        }
    }

    fn observe(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        self.last_ms = rtt_ms;
        self.min_ms = self.min_ms.min(rtt_ms);
        self.max_ms = self.max_ms.max(rtt_ms);
        self.samples = self.samples.saturating_add(1);
    }
}

/// Live metadata for an active peer passed into [`FlightRecorder::snapshot`].
#[derive(Debug, Clone, Copy)]
pub struct ActivePeerRttInput<'a> {
    pub peer_id: &'a str,
    pub remote_addr: &'a str,
    pub is_outbound: bool,
    pub current_rtt_ms: f64,
}

/// Fixed-capacity in-process telemetry ring buffer + runtime counters.
#[derive(Debug)]
pub struct FlightRecorder {
    capacity: usize,
    next_seq: u64,
    events: VecDeque<FlightEvent>,
    counters: TelemetryCounters,
    interval_pointer_rx_max_gap_ms: u64,
    bulk_bytes_tx_atomic: Arc<AtomicU64>,
    rtt_stats: HashMap<String, RttAccumulator>,
}

impl Default for FlightRecorder {
    fn default() -> Self {
        Self::with_default_capacity()
    }
}

impl FlightRecorder {
    /// Creates a new [`FlightRecorder`] with the default 256-slot ring buffer.
    pub fn with_default_capacity() -> Self {
        Self::new(DEFAULT_FLIGHT_RING_CAPACITY)
    }

    /// Creates a new [`FlightRecorder`] bounded to at most `capacity` buffered events.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            next_seq: 0,
            events: VecDeque::with_capacity(capacity),
            counters: TelemetryCounters::default(),
            interval_pointer_rx_max_gap_ms: 0,
            bulk_bytes_tx_atomic: Arc::new(AtomicU64::new(0)),
            rtt_stats: HashMap::new(),
        }
    }

    /// Returns a shared atomic counter incremented by spawned async bulk send tasks.
    pub fn bulk_bytes_tx_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.bulk_bytes_tx_atomic)
    }

    /// Returns the fixed maximum number of events retained in the ring buffer.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of events currently buffered (always `<= capacity`).
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns `true` if no events are currently buffered.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Records a bounded structured event into the ring buffer, evicting the oldest entry if full.
    pub fn record_event(
        &mut self,
        ts_ms: u64,
        kind: FlightEventKind,
        peer_id: Option<&str>,
        detail: impl Into<String>,
    ) {
        self.next_seq = self.next_seq.saturating_add(1);
        if self.capacity == 0 {
            return;
        }
        while self.events.len() >= self.capacity {
            self.events.pop_front();
        }
        self.events.push_back(FlightEvent {
            seq: self.next_seq,
            ts_ms,
            kind,
            peer_id: peer_id.map(ToOwned::to_owned),
            detail: detail.into(),
        });
    }

    /// Increments the outgoing unreliable datagram counter (hot-path, zero-alloc).
    pub fn inc_datagrams_tx(&mut self) {
        self.counters.datagrams_tx = self.counters.datagrams_tx.saturating_add(1);
    }

    /// Increments the outgoing unreliable datagram send-error counter (hot-path, zero-alloc).
    pub fn inc_datagrams_tx_error(&mut self) {
        self.counters.datagrams_tx_errors = self.counters.datagrams_tx_errors.saturating_add(1);
    }

    /// Increments the incoming unreliable datagram counter (hot-path, zero-alloc).
    pub fn inc_datagrams_rx(&mut self) {
        self.counters.datagrams_rx = self.counters.datagrams_rx.saturating_add(1);
    }

    /// Increments the incoming unreliable datagram counter by `count` (used for coalesced bursts).
    pub fn inc_datagrams_rx_by(&mut self, count: u64) {
        self.counters.datagrams_rx = self.counters.datagrams_rx.saturating_add(count);
    }

    /// Increments outgoing pointer datagram count (`PointerDelta` / `PointerWarp`).
    pub fn inc_pointer_tx(&mut self) {
        self.counters.pointer_tx_frames = self.counters.pointer_tx_frames.saturating_add(1);
    }

    /// Increments incoming pointer datagram count and updates coalescing & inter-arrival gap stats.
    pub fn record_pointer_rx(&mut self, merged_count: usize, gap_ms: Option<u64>) {
        self.counters.pointer_rx_frames = self
            .counters
            .pointer_rx_frames
            .saturating_add(merged_count as u64);
        if merged_count > 1 {
            self.counters.pointer_rx_coalesced_batches =
                self.counters.pointer_rx_coalesced_batches.saturating_add(1);
            self.counters.pointer_rx_coalesced_events = self
                .counters
                .pointer_rx_coalesced_events
                .saturating_add(merged_count as u64);
        }
        if let Some(gap) = gap_ms
            && gap <= 500
        {
            if gap > self.counters.pointer_rx_max_gap_ms {
                self.counters.pointer_rx_max_gap_ms = gap;
            }
            if gap > self.interval_pointer_rx_max_gap_ms {
                self.interval_pointer_rx_max_gap_ms = gap;
            }
        }
    }

    /// Returns and resets the maximum incoming pointer inter-arrival gap observed in the current
    /// periodic reporting window (distinct from the lifetime maximum in [`TelemetryCounters`]).
    pub const fn take_interval_pointer_rx_max_gap_ms(&mut self) -> u64 {
        let v = self.interval_pointer_rx_max_gap_ms;
        self.interval_pointer_rx_max_gap_ms = 0;
        v
    }

    /// Returns a read-only view of current monotonic counters.
    pub const fn counters(&self) -> &TelemetryCounters {
        &self.counters
    }

    /// Records an input coalescing batch when `merged_count > 1` consecutive events were folded.
    pub fn record_coalesced_batch(&mut self, merged_count: usize) {
        if merged_count > 1 {
            self.counters.coalesced_input_batches =
                self.counters.coalesced_input_batches.saturating_add(1);
            self.counters.coalesced_input_events = self
                .counters
                .coalesced_input_events
                .saturating_add(merged_count as u64);
        }
    }

    /// Records a stale out-of-order `PointerWarp` dropped by the monotonic sequence guard.
    pub fn record_stale_warp_dropped(&mut self, ts_ms: u64, peer_id: &str, seq: u32) {
        self.counters.stale_warps_dropped = self.counters.stale_warps_dropped.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::StaleWarpDropped,
            Some(peer_id),
            format!("dropped stale PointerWarp seq={seq}"),
        );
    }

    /// Records a slow-peer backpressure eviction.
    pub fn record_slow_peer_eviction(&mut self, ts_ms: u64, peer_id: &str, reason: &str) {
        self.counters.slow_peer_evictions = self.counters.slow_peer_evictions.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::SlowPeerEvicted,
            Some(peer_id),
            reason.to_owned(),
        );
    }

    /// Records a deterministic simultaneous-connect glare tie-break resolution.
    pub fn record_glare_resolved(
        &mut self,
        ts_ms: u64,
        peer_id: &str,
        detail: impl Into<String>,
    ) {
        self.counters.glare_tie_breaks_resolved =
            self.counters.glare_tie_breaks_resolved.saturating_add(1);
        self.record_event(ts_ms, FlightEventKind::GlareResolved, Some(peer_id), detail);
    }

    /// Records receiver-side self-healing of drifted modifier keys via `ModifierSync`.
    pub fn record_modifier_healing(
        &mut self,
        ts_ms: u64,
        peer_id: &str,
        healed_count: u64,
        mask: u8,
    ) {
        if healed_count == 0 {
            return;
        }
        self.counters.modifier_healings = self
            .counters
            .modifier_healings
            .saturating_add(healed_count);
        self.record_event(
            ts_ms,
            FlightEventKind::ModifierHealed,
            Some(peer_id),
            format!("released {healed_count} drifted modifier(s) (sync mask=0x{mask:02x})"),
        );
    }

    /// Records a live display topology / DPI / resolution update.
    pub fn record_display_update(&mut self, ts_ms: u64, device_id: &str, display: DisplaySpec) {
        self.counters.display_updates = self.counters.display_updates.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::DisplayUpdated,
            Some(device_id),
            format!(
                "{}x{}px ({:.0}x{:.0}mm, scale={:.2})",
                display.pixel_width,
                display.pixel_height,
                display.physical_width_mm,
                display.physical_height_mm,
                display.scale_factor
            ),
        );
    }

    /// Records completed incoming bulk payload bytes.
    pub fn record_bulk_rx(&mut self, ts_ms: u64, peer_id: &str, bytes: u64, kind: &str) {
        self.counters.bulk_bytes_rx = self.counters.bulk_bytes_rx.saturating_add(bytes);
        self.record_event(
            ts_ms,
            FlightEventKind::BulkCompleted,
            Some(peer_id),
            format!("rx {kind} ({bytes} B)"),
        );
    }

    /// Records a bulk stream receive error.
    pub fn record_bulk_error(&mut self, ts_ms: u64, peer_id: &str, error: &str) {
        self.counters.bulk_errors = self.counters.bulk_errors.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::BulkError,
            Some(peer_id),
            error.to_owned(),
        );
    }

    /// Observes a new RTT sample (milliseconds) for `peer_id`.
    pub fn observe_peer_rtt(&mut self, peer_id: &str, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        if let Some(acc) = self.rtt_stats.get_mut(peer_id) {
            acc.observe(rtt_ms);
        } else {
            self.rtt_stats
                .insert(peer_id.to_owned(), RttAccumulator::new(rtt_ms));
        }
    }

    /// Clears RTT accumulator state when a peer disconnects.
    pub fn remove_peer_rtt(&mut self, peer_id: &str) {
        self.rtt_stats.remove(peer_id);
    }

    /// Builds a serializable diagnostics snapshot combining counters, RTT stats, and recent ring events.
    pub fn snapshot(
        &self,
        local_device_id: &str,
        uptime_ms: u64,
        active_peers: &[ActivePeerRttInput<'_>],
    ) -> DiagnosticsSnapshot {
        let mut counters = self.counters.clone();
        counters.bulk_bytes_tx = counters
            .bulk_bytes_tx
            .saturating_add(self.bulk_bytes_tx_atomic.load(Ordering::Relaxed));

        let mut peer_rtt: Vec<PeerRttStats> = active_peers
            .iter()
            .map(|p| {
                if let Some(acc) = self.rtt_stats.get(p.peer_id) {
                    PeerRttStats {
                        peer_id: p.peer_id.to_owned(),
                        remote_addr: p.remote_addr.to_owned(),
                        is_outbound: p.is_outbound,
                        rtt_ms: p.current_rtt_ms,
                        min_rtt_ms: acc.min_ms.min(p.current_rtt_ms),
                        max_rtt_ms: acc.max_ms.max(p.current_rtt_ms),
                        samples: acc.samples,
                    }
                } else {
                    PeerRttStats {
                        peer_id: p.peer_id.to_owned(),
                        remote_addr: p.remote_addr.to_owned(),
                        is_outbound: p.is_outbound,
                        rtt_ms: p.current_rtt_ms,
                        min_rtt_ms: p.current_rtt_ms,
                        max_rtt_ms: p.current_rtt_ms,
                        samples: 1,
                    }
                }
            })
            .collect();
        peer_rtt.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));

        DiagnosticsSnapshot {
            local_device_id: local_device_id.to_owned(),
            os: std::env::consts::OS.to_owned(),
            app_version: APP_VERSION.to_owned(),
            uptime_ms,
            connected_peers: active_peers.len(),
            ring_capacity: self.capacity,
            total_events_recorded: self.next_seq,
            counters,
            capture: CaptureDiagnostics::default(),
            injector: InjectorDiagnostics::default(),
            windows_elevated: WindowsElevatedInputStatus::default(),
            log_file_path: None,
            peer_rtt,
            recent_events: self.events.iter().cloned().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_recorder_ring_buffer_is_strictly_bounded_and_evicts_oldest() {
        let mut rec = FlightRecorder::new(16);
        for i in 0..100u64 {
            rec.record_event(
                i * 10,
                FlightEventKind::FocusChanged,
                Some("peer-a"),
                format!("event-{i}"),
            );
            assert!(rec.len() <= 16, "ring length must never exceed capacity");
        }
        assert_eq!(rec.len(), 16);

        let snap = rec.snapshot("local-win", 1_000, &[]);
        assert_eq!(snap.ring_capacity, 16);
        assert_eq!(snap.total_events_recorded, 100);
        assert_eq!(snap.recent_events.len(), 16);
        // Oldest 84 events evicted -> first remaining is seq 85 (event-84), last is seq 100 (event-99).
        assert_eq!(snap.recent_events.first().unwrap().seq, 85);
        assert_eq!(snap.recent_events.first().unwrap().detail, "event-84");
        assert_eq!(snap.recent_events.last().unwrap().seq, 100);
        assert_eq!(snap.recent_events.last().unwrap().detail, "event-99");
    }

    #[test]
    fn flight_recorder_tracks_all_counters_rtt_and_serde_roundtrip() {
        let mut rec = FlightRecorder::with_default_capacity();
        assert_eq!(rec.capacity(), DEFAULT_FLIGHT_RING_CAPACITY);

        rec.inc_datagrams_tx();
        rec.inc_datagrams_tx();
        rec.inc_datagrams_rx();
        rec.record_coalesced_batch(1); // single event is not a coalesced batch
        rec.record_coalesced_batch(5);
        rec.record_stale_warp_dropped(10, "peer-a", 7);
        rec.record_slow_peer_eviction(20, "peer-slow", "slow peer control backpressure");
        rec.record_glare_resolved(30, "peer-b", "kept outbound winner");
        rec.record_modifier_healing(40, "peer-a", 2, 0x01);
        rec.record_display_update(
            50,
            "peer-a",
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
        );
        rec.record_bulk_rx(60, "peer-a", 4096, "shelf_file");
        rec.record_bulk_error(70, "peer-a", "checksum mismatch");
        rec.bulk_bytes_tx_counter()
            .fetch_add(8192, Ordering::Relaxed);
        rec.observe_peer_rtt("peer-a", 2.5);
        rec.observe_peer_rtt("peer-a", 1.2);
        rec.observe_peer_rtt("peer-a", 4.8);

        let snap = rec.snapshot(
            "local-win",
            500,
            &[ActivePeerRttInput {
                peer_id: "peer-a",
                remote_addr: "192.168.1.20:54466",
                is_outbound: true,
                current_rtt_ms: 2.0,
            }],
        );
        assert_eq!(snap.counters.datagrams_tx, 2);
        assert_eq!(snap.counters.datagrams_rx, 1);
        assert_eq!(snap.counters.coalesced_input_batches, 1);
        assert_eq!(snap.counters.coalesced_input_events, 5);
        assert_eq!(snap.counters.stale_warps_dropped, 1);
        assert_eq!(snap.counters.slow_peer_evictions, 1);
        assert_eq!(snap.counters.glare_tie_breaks_resolved, 1);
        assert_eq!(snap.counters.modifier_healings, 2);
        assert_eq!(snap.counters.display_updates, 1);
        assert_eq!(snap.counters.bulk_bytes_rx, 4096);
        assert_eq!(snap.counters.bulk_bytes_tx, 8192);
        assert_eq!(snap.counters.bulk_errors, 1);
        assert_eq!(snap.peer_rtt.len(), 1);
        assert_eq!(snap.peer_rtt[0].samples, 3);
        assert!((snap.peer_rtt[0].min_rtt_ms - 1.2).abs() < 1e-6);
        assert!((snap.peer_rtt[0].max_rtt_ms - 4.8).abs() < 1e-6);

        let json = serde_json::to_string(&snap).expect("serialize diagnostics");
        let parsed: DiagnosticsSnapshot =
            serde_json::from_str(&json).expect("deserialize diagnostics");
        assert_eq!(parsed, snap);
    }
}
