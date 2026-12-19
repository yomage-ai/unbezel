//! Single source of truth for M0 performance budgets and gate report types.

use serde::{Deserialize, Serialize};

/// M0 hard performance gates and engineering targets (synced with `docs/perf-budget.md`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct M0Budget {
    // Deterministic wire & memory size gates (bytes)
    pub max_pointer_delta_wire_bytes: usize,
    pub max_scroll_wire_bytes: usize,
    pub max_key_wire_bytes: usize,
    pub max_mouse_button_wire_bytes: usize,
    pub max_heartbeat_wire_bytes: usize,
    pub max_clipboard_offer_wire_bytes: usize,
    pub max_datagram_struct_bytes: usize,

    // Deterministic hot-path heap allocation gate
    pub max_hot_path_allocs: usize,

    // Release latency hard gates (nanoseconds, p99)
    pub max_local_pointer_p99_ns: u64,
    pub max_remote_delta_p99_ns: u64,
    pub max_key_translate_p99_ns: u64,
    pub max_wire_roundtrip_p99_ns: u64,

    // Release engineering targets (nanoseconds, p99)
    pub target_local_pointer_p99_ns: u64,
    pub target_remote_delta_p99_ns: u64,
    pub target_key_translate_p99_ns: u64,
    pub target_wire_roundtrip_p99_ns: u64,

    // Release sustained throughput hard gate & target (events/sec)
    pub min_pointer_pipeline_eps: u64,
    pub target_pointer_pipeline_eps: u64,

    // M1 QUIC transport gates (synced with docs/perf-budget.md)
    pub target_quic_datagram_rtt_p99_us: u64,
    pub max_quic_datagram_rtt_p99_us: u64,
    pub target_quic_under_bulk_p99_us: u64,
    pub max_quic_under_bulk_p99_us: u64,
    pub target_self_heal_reconnect_ms: u64,
    pub max_self_heal_reconnect_ms: u64,

    // M2 platform hook callback gate
    pub target_hook_callback_p99_ns: u64,
    pub max_hook_callback_p99_ns: u64,

    // M3 lazy clipboard, BLAKE3 file transfer & concurrent bulk isolation gates
    pub target_lazy_clipboard_idle_bytes: u64,
    pub max_lazy_clipboard_idle_bytes: u64,
    pub target_shelf_file_mib_s: u64,
    pub min_shelf_file_mib_s: u64,
    pub target_bulk_concurrent_screenshot_ms: u64,
    pub max_bulk_concurrent_screenshot_ms: u64,

    // Stability & fault-isolation gates
    pub target_bulk_fault_recovery: u64,
    pub min_bulk_fault_recovery: u64,
    pub target_slow_peer_isolation_p99_us: u64,
    pub max_slow_peer_isolation_p99_us: u64,
    pub target_stale_warp_and_stuck_key_anomalies: u64,
    pub max_stale_warp_and_stuck_key_anomalies: u64,

    // Platform capture & clipboard polling gates
    pub target_capture_4k_resize_encode_ms: u64,
    pub max_capture_4k_resize_encode_ms: u64,
    pub target_clipboard_meta_poll_p99_us: u64,
    pub max_clipboard_meta_poll_p99_us: u64,

    // Wave-2 performance & stability gates (synced with docs/perf-budget.md)
    pub target_zero_rtt_reconnect_ms: u64,
    pub max_zero_rtt_reconnect_ms: u64,
    pub target_compressible_bulk_mib_s: u64,
    pub min_compressible_bulk_mib_s: u64,
    pub target_large_file_64mb_mib_s: u64,
    pub min_large_file_64mb_mib_s: u64,
    pub target_chaos_loss_reorder_anomalies: u64,
    pub max_chaos_loss_reorder_anomalies: u64,
    pub target_glare_reconnect_convergence_ms: u64,
    pub max_glare_reconnect_convergence_ms: u64,
    pub target_native_capture_ms: u64,
    pub max_native_capture_ms: u64,
}

impl Default for M0Budget {
    fn default() -> Self {
        Self {
            max_pointer_delta_wire_bytes: 16,
            max_scroll_wire_bytes: 16,
            max_key_wire_bytes: 8,
            max_mouse_button_wire_bytes: 8,
            max_heartbeat_wire_bytes: 12,
            max_clipboard_offer_wire_bytes: 160,
            max_datagram_struct_bytes: 24,

            max_hot_path_allocs: 0,

            max_local_pointer_p99_ns: 10_000,
            max_remote_delta_p99_ns: 10_000,
            max_key_translate_p99_ns: 15_000,
            max_wire_roundtrip_p99_ns: 5_000,

            target_local_pointer_p99_ns: 1_000,
            target_remote_delta_p99_ns: 1_000,
            target_key_translate_p99_ns: 2_000,
            target_wire_roundtrip_p99_ns: 500,

            min_pointer_pipeline_eps: 200_000,
            target_pointer_pipeline_eps: 1_000_000,

            target_quic_datagram_rtt_p99_us: 2_500,
            max_quic_datagram_rtt_p99_us: 5_000,
            target_quic_under_bulk_p99_us: 300,
            max_quic_under_bulk_p99_us: 1_000,
            target_self_heal_reconnect_ms: 30,
            max_self_heal_reconnect_ms: 150,

            target_hook_callback_p99_ns: 100_000,
            max_hook_callback_p99_ns: 500_000,

            target_lazy_clipboard_idle_bytes: 256,
            max_lazy_clipboard_idle_bytes: 512,
            target_shelf_file_mib_s: 600,
            min_shelf_file_mib_s: 350,
            target_bulk_concurrent_screenshot_ms: 15,
            max_bulk_concurrent_screenshot_ms: 40,

            target_bulk_fault_recovery: 1,
            min_bulk_fault_recovery: 1,
            target_slow_peer_isolation_p99_us: 1_000,
            max_slow_peer_isolation_p99_us: 5_000,
            target_stale_warp_and_stuck_key_anomalies: 0,
            max_stale_warp_and_stuck_key_anomalies: 0,

            target_capture_4k_resize_encode_ms: 25,
            max_capture_4k_resize_encode_ms: 60,
            target_clipboard_meta_poll_p99_us: 200,
            max_clipboard_meta_poll_p99_us: 1_000,

            target_zero_rtt_reconnect_ms: 8,
            max_zero_rtt_reconnect_ms: 20,
            target_compressible_bulk_mib_s: 2_000,
            min_compressible_bulk_mib_s: 1_200,
            target_large_file_64mb_mib_s: 1_100,
            min_large_file_64mb_mib_s: 950,
            target_chaos_loss_reorder_anomalies: 0,
            max_chaos_loss_reorder_anomalies: 0,
            target_glare_reconnect_convergence_ms: 100,
            max_glare_reconnect_convergence_ms: 500,
            target_native_capture_ms: 50,
            max_native_capture_ms: 120,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateCategory {
    WireSize,
    ZeroAlloc,
    LatencyP99,
    Throughput,
    TransportM1,
    PlatformM2,
    PayloadM3,
    Stability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateStatus {
    PassTarget,
    PassHardGate,
    Fail,
    SkippedDebug,
    SkippedUnavailable,
}

impl GateStatus {
    pub const fn is_failure(self) -> bool {
        matches!(self, Self::Fail)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateCheckResult {
    pub name: String,
    pub category: GateCategory,
    pub measured: u64,
    pub unit: String,
    pub target: u64,
    pub hard_gate: u64,
    pub lower_is_better: bool,
    pub detail: String,
    pub status: GateStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateReport {
    pub profile: String,
    pub passed: bool,
    pub budget: M0Budget,
    pub checks: Vec<GateCheckResult>,
}

impl GateReport {
    pub fn build(profile: impl Into<String>, budget: M0Budget, checks: Vec<GateCheckResult>) -> Self {
        let passed = checks.iter().all(|c| !c.status.is_failure());
        Self {
            profile: profile.into(),
            passed,
            budget,
            checks,
        }
    }
}
