//! Single source of truth for M0 performance budgets and gate report types.

use serde::{Deserialize, Serialize};

/// M0 hard performance gates and engineering targets (synced with `docs/perf-budget.md`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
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

    // USP (Unbezel Stream Protocol) deterministic & release gates (synced with docs/perf-budget.md)
    pub max_usp_header_wire_bytes: usize,
    pub max_usp_hot_path_allocs: usize,
    pub target_usp_header_throughput_mpps: f64,
    pub min_usp_header_throughput_mpps: f64,
    pub target_usp_fec_cauchy_k16_m4_gbps: f64,
    pub min_usp_fec_cauchy_k16_m4_gbps: f64,
    pub target_usp_reassembler_cc_mpps: f64,
    pub min_usp_reassembler_cc_mpps: f64,
    pub target_usp_hybrid_scroll_vs_20mbps_x: f64,
    pub min_usp_hybrid_scroll_vs_20mbps_x: f64,
    pub target_usp_hybrid_scroll_vs_png_x: f64,
    pub min_usp_hybrid_scroll_vs_png_x: f64,
    pub target_usp_udp_zero_rtt_setup_ms: f64,
    pub max_usp_udp_zero_rtt_setup_ms: f64,
    pub target_usp_udp_encrypted_rtt_p99_us: u64,
    pub max_usp_udp_encrypted_rtt_p99_us: u64,
    pub target_usp_chaos_5pct_freeze_frames: u64,
    pub max_usp_chaos_5pct_freeze_frames: u64,
    pub target_usp_concurrent_pointer_isolation_p99_us: u64,
    pub max_usp_concurrent_pointer_isolation_p99_us: u64,
    pub target_usp_e2e_hw_videotoolbox_p50_ms: f64,
    pub max_usp_e2e_hw_videotoolbox_p50_ms: f64,

    // USP v2 deterministic, release & Apple Silicon hardware gates (synced with docs/perf-budget.md)
    pub target_usp_gpu_metal_iosurface_present_p99_us: f64,
    pub max_usp_gpu_metal_iosurface_present_p99_us: f64,
    pub target_usp_viewer_rgba_prep_1080p_us: f64,
    pub max_usp_viewer_rgba_prep_1080p_us: f64,
    pub target_usp_mac_surface_nv12_rgba_1080p_us: f64,
    pub max_usp_mac_surface_nv12_rgba_1080p_us: f64,
    pub target_usp_hevc_444_10bit_hw_e2e_p50_ms: f64,
    pub max_usp_hevc_444_10bit_hw_e2e_p50_ms: f64,
    pub max_usp_autohybrid_settle_lossless_px_err: u64,
    pub target_usp_cursor_move_wire_bytes: u64,
    pub max_usp_cursor_move_wire_bytes: u64,
    pub target_usp_audio_low_latency_p99_us: u64,
    pub max_usp_audio_low_latency_p99_us: u64,
    pub target_usp_chaos_5pct_ltr_idr_count: u64,
    pub max_usp_chaos_5pct_ltr_idr_count: u64,

    // USP v2.1 cross-frame tile history cache, CPU breaker & Metal GPU hybrid CAS shader gates
    pub target_usp_hybrid_tab_switch_cache_hit_pct: f64,
    pub min_usp_hybrid_tab_switch_cache_hit_pct: f64,
    pub target_usp_gpu_metal_hybrid_cas_compose_p50_us: f64,
    pub max_usp_gpu_metal_hybrid_cas_compose_p50_us: f64,

    // Relay deterministic & release gates (synced with docs/perf-budget.md)
    pub target_relay_wire_overhead_bytes: usize,
    pub max_relay_wire_overhead_bytes: usize,
    pub target_relay_route_struct_bytes: usize,
    pub max_relay_route_struct_bytes: usize,
    pub max_relay_hot_path_allocs: usize,
    pub target_relay_full_table_bytes_per_grant: usize,
    pub max_relay_full_table_bytes_per_grant: usize,
    pub target_relay_router_forward_1200b_mpps: f64,
    pub min_relay_router_forward_1200b_mpps: f64,
    pub target_relay_router_forward_64b_mpps: f64,
    pub min_relay_router_forward_64b_mpps: f64,
    pub target_relay_worker_loopback_1200b_kpps: f64,
    pub min_relay_worker_loopback_1200b_kpps: f64,
    pub target_relay_worker_probe_p99_us: u64,
    pub max_relay_worker_probe_p99_us: u64,

    // Mobile authoritative UI snapshot projection, zero-copy presentation & gesture hot-path budgets
    pub target_mobile_snapshot_json_bytes: u64,
    pub max_mobile_snapshot_json_bytes: u64,
    pub max_mobile_hot_path_allocs: usize,
    pub target_mobile_projection_p99_us: u64,
    pub max_mobile_projection_p99_us: u64,
    pub target_mobile_viewport_cursor_120hz_p99_us: u64,
    pub max_mobile_viewport_cursor_120hz_p99_us: u64,
    pub target_mobile_dirty_present_1080p_p50_us: u64,
    pub max_mobile_dirty_present_1080p_p50_us: u64,
    pub target_mobile_audio_spsc_48khz_msps: f64,
    pub min_mobile_audio_spsc_48khz_msps: f64,
    pub target_mobile_gesture_120hz_p99_us: u64,
    pub max_mobile_gesture_120hz_p99_us: u64,
}

impl Default for M0Budget {
    #[allow(clippy::too_many_lines)]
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
            min_compressible_bulk_mib_s: 450,
            target_large_file_64mb_mib_s: 1_100,
            min_large_file_64mb_mib_s: 350,
            target_chaos_loss_reorder_anomalies: 0,
            max_chaos_loss_reorder_anomalies: 0,
            target_glare_reconnect_convergence_ms: 100,
            max_glare_reconnect_convergence_ms: 500,
            target_native_capture_ms: 50,
            max_native_capture_ms: 120,

            max_usp_header_wire_bytes: 16,
            max_usp_hot_path_allocs: 0,
            target_usp_header_throughput_mpps: 100.0,
            min_usp_header_throughput_mpps: 30.0,
            target_usp_fec_cauchy_k16_m4_gbps: 2.0,
            min_usp_fec_cauchy_k16_m4_gbps: 0.8,
            target_usp_reassembler_cc_mpps: 10.0,
            min_usp_reassembler_cc_mpps: 3.0,
            target_usp_hybrid_scroll_vs_20mbps_x: 150.0,
            min_usp_hybrid_scroll_vs_20mbps_x: 100.0,
            target_usp_hybrid_scroll_vs_png_x: 500.0,
            min_usp_hybrid_scroll_vs_png_x: 200.0,
            target_usp_udp_zero_rtt_setup_ms: 2.0,
            max_usp_udp_zero_rtt_setup_ms: 5.0,
            target_usp_udp_encrypted_rtt_p99_us: 200,
            max_usp_udp_encrypted_rtt_p99_us: 500,
            target_usp_chaos_5pct_freeze_frames: 0,
            max_usp_chaos_5pct_freeze_frames: 0,
            target_usp_concurrent_pointer_isolation_p99_us: 300,
            max_usp_concurrent_pointer_isolation_p99_us: 1_000,
            target_usp_e2e_hw_videotoolbox_p50_ms: 5.0,
            max_usp_e2e_hw_videotoolbox_p50_ms: 10.0,

            target_usp_gpu_metal_iosurface_present_p99_us: 150.0,
            max_usp_gpu_metal_iosurface_present_p99_us: 500.0,
            target_usp_viewer_rgba_prep_1080p_us: 400.0,
            max_usp_viewer_rgba_prep_1080p_us: 1_200.0,
            target_usp_mac_surface_nv12_rgba_1080p_us: 350.0,
            max_usp_mac_surface_nv12_rgba_1080p_us: 1_200.0,
            target_usp_hevc_444_10bit_hw_e2e_p50_ms: 7.0,
            max_usp_hevc_444_10bit_hw_e2e_p50_ms: 12.0,
            max_usp_autohybrid_settle_lossless_px_err: 0,
            target_usp_cursor_move_wire_bytes: 64,
            max_usp_cursor_move_wire_bytes: 64,
            target_usp_audio_low_latency_p99_us: 300,
            max_usp_audio_low_latency_p99_us: 1_000,
            target_usp_chaos_5pct_ltr_idr_count: 0,
            max_usp_chaos_5pct_ltr_idr_count: 2,

            target_usp_hybrid_tab_switch_cache_hit_pct: 95.0,
            min_usp_hybrid_tab_switch_cache_hit_pct: 80.0,
            target_usp_gpu_metal_hybrid_cas_compose_p50_us: 600.0,
            max_usp_gpu_metal_hybrid_cas_compose_p50_us: 2_200.0,

            target_relay_wire_overhead_bytes: 40,
            max_relay_wire_overhead_bytes: 40,
            target_relay_route_struct_bytes: 432,
            max_relay_route_struct_bytes: 448,
            max_relay_hot_path_allocs: 0,
            target_relay_full_table_bytes_per_grant: 640,
            max_relay_full_table_bytes_per_grant: 1_024,
            target_relay_router_forward_1200b_mpps: 2.1,
            min_relay_router_forward_1200b_mpps: 0.9,
            target_relay_router_forward_64b_mpps: 9.0,
            min_relay_router_forward_64b_mpps: 3.0,
            target_relay_worker_loopback_1200b_kpps: 160.0,
            min_relay_worker_loopback_1200b_kpps: 110.0,
            target_relay_worker_probe_p99_us: 500,
            max_relay_worker_probe_p99_us: 1_500,

            target_mobile_snapshot_json_bytes: 8_192,
            max_mobile_snapshot_json_bytes: 16_384,
            max_mobile_hot_path_allocs: 0,
            target_mobile_projection_p99_us: 150,
            max_mobile_projection_p99_us: 500,
            target_mobile_viewport_cursor_120hz_p99_us: 100,
            max_mobile_viewport_cursor_120hz_p99_us: 1_000,
            target_mobile_dirty_present_1080p_p50_us: 800,
            max_mobile_dirty_present_1080p_p50_us: 4_000,
            target_mobile_audio_spsc_48khz_msps: 200.0,
            min_mobile_audio_spsc_48khz_msps: 50.0,
            target_mobile_gesture_120hz_p99_us: 150,
            max_mobile_gesture_120hz_p99_us: 1_500,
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
    StreamUsp,
    Relay,
    Mobile,
}

/// Numeric metric value supporting exact integer counts/bytes/microseconds and
/// floating-point rates/ratios/milliseconds in table reports and JSON output.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GateValue {
    Int(u64),
    Float(f64),
}

impl GateValue {
    pub const ZERO: Self = Self::Int(0);

    pub fn as_f64(self) -> f64 {
        match self {
            Self::Int(v) => v as f64,
            Self::Float(v) => v,
        }
    }
}

impl From<u64> for GateValue {
    fn from(value: u64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for GateValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl std::fmt::Display for GateValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Int(v) => write!(f, "{v}"),
            Self::Float(v) => {
                if v.abs() >= 100.0 || (v * 10.0).fract().abs() < 1e-6 {
                    write!(f, "{v:.1}")
                } else {
                    write!(f, "{v:.2}")
                }
            }
        }
    }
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
    pub measured: GateValue,
    pub unit: String,
    pub target: GateValue,
    pub hard_gate: GateValue,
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
    pub fn build(
        profile: impl Into<String>,
        budget: M0Budget,
        checks: Vec<GateCheckResult>,
    ) -> Self {
        let passed = checks.iter().all(|c| !c.status.is_failure());
        Self {
            profile: profile.into(),
            passed,
            budget,
            checks,
        }
    }
}
