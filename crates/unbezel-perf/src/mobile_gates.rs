//! Mobile UI snapshot size and projection latency performance gates.

use std::{hint::black_box, time::Instant};

use serde_json::json;
use unbezel_mobile::{MobileUiConfig, MobileUiStore};

use crate::budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget};

fn build_typical_mobile_store() -> MobileUiStore {
    let mut store = MobileUiStore::new(MobileUiConfig::ios(), "SELF-FP-0001".to_owned());
    store.apply_runtime_event(&json!({
        "type": "personal",
        "event": "roster",
        "joined": true,
        "blocked": false,
        "pairing": false,
        "remaining": 0,
        "pending": null,
        "updates": null,
        "members": [
            {
                "fingerprint": "FP-MAC-0001",
                "name": "Unbezel (Mac Studio)",
                "platform": "macos",
                "code": "AAAA-1111",
                "paused": false,
                "input": true,
                "route": "route-mac",
                "id": "mac-studio",
                "connection_path": "lan",
                "rtt_ms": 1.2,
                "wan_reachable": true,
                "screen_off": false,
                "monitor_count": 2
            },
            {
                "fingerprint": "FP-WIN-0002",
                "name": "Unbezel (Workstation PC)",
                "platform": "windows",
                "code": "BBBB-2222",
                "paused": false,
                "input": true,
                "route": "route-win",
                "id": "win-pc",
                "connection_path": "p2p",
                "rtt_ms": 14.5,
                "wan_reachable": true,
                "screen_off": false,
                "monitor_count": 1
            }
        ],
        "relay": {
            "enabled": true,
            "mode": "custom",
            "control_addr": "relay.example.com:44781",
            "tls_sha256_pin": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "node_name": "Home Relay",
            "has_token": true,
            "on_demand_only": true,
            "sync_clipboard_over_wan": false,
            "auto_upgrade_lan": true,
            "enable_p2p": true,
            "state": "ready",
            "tls_rtt_ms": 12.0,
            "udp_rtt_ms": 18.0,
            "error": null,
            "online_peer_count": 2,
            "last_probe": null
        }
    }));
    store
}

/// Deterministic gate ensuring `MobileUiSnapshot` JSON payload stays compact across JNI / C-ABI.
pub fn run_mobile_deterministic_gates(budget: &M0Budget) -> Vec<GateCheckResult> {
    let mut store = build_typical_mobile_store();
    let snap = store.next_snapshot();
    let json_bytes = serde_json::to_vec(&snap).expect("serialize MobileUiSnapshot").len() as u64;

    let status = if json_bytes <= budget.target_mobile_snapshot_json_bytes {
        GateStatus::PassTarget
    } else if json_bytes <= budget.max_mobile_snapshot_json_bytes {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };

    vec![GateCheckResult {
        name: "mobile.snapshot_json_bytes".to_owned(),
        category: GateCategory::Mobile,
        measured: GateValue::Int(json_bytes),
        unit: "B".to_owned(),
        target: GateValue::Int(budget.target_mobile_snapshot_json_bytes),
        hard_gate: GateValue::Int(budget.max_mobile_snapshot_json_bytes),
        lower_is_better: true,
        detail: "typical 2-peer + relay MobileUiSnapshot compact JSON size across JNI/C-ABI"
            .to_owned(),
        status,
    }]
}

/// Release latency gate for `MobileUiStore` incremental event application + JSON projection.
pub fn run_mobile_release_gates(budget: &M0Budget, allow_debug: bool) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !allow_debug {
        return vec![GateCheckResult {
            name: "mobile.projection_update_p99_us".to_owned(),
            category: GateCategory::Mobile,
            measured: GateValue::ZERO,
            unit: "us".to_owned(),
            target: GateValue::Int(budget.target_mobile_projection_p99_us),
            hard_gate: GateValue::Int(budget.max_mobile_projection_p99_us),
            lower_is_better: true,
            detail: "skipped in debug profile (run with --release)".to_owned(),
            status: GateStatus::SkippedDebug,
        }];
    }

    let mut store = build_typical_mobile_store();
    let mut samples_ns = Vec::with_capacity(500);
    for seq in 0..500u64 {
        let ev = json!({
            "type": "usp_stream_stats",
            "active": true,
            "session_id": 7,
            "width": 1920,
            "height": 1080,
            "fps": 60.0,
            "rtt_ms": 12.0 + (seq % 5) as f64,
            "bitrate_kbps": 8500 + (seq % 100),
            "transport": "udp",
            "codec": "HEVC"
        });
        let t0 = Instant::now();
        store.apply_runtime_event(&ev);
        let snap = store.next_snapshot();
        let encoded = serde_json::to_vec(&snap).expect("encode snapshot");
        black_box(encoded.len());
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }

    samples_ns.sort_unstable();
    let p99_ns = samples_ns[(samples_ns.len() * 99) / 100];
    let p99_us = p99_ns.div_ceil(1_000);
    let p50_us = samples_ns[samples_ns.len() / 2].div_ceil(1_000);

    let status = if p99_us <= budget.target_mobile_projection_p99_us {
        GateStatus::PassTarget
    } else if p99_us <= budget.max_mobile_projection_p99_us {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };

    vec![GateCheckResult {
        name: "mobile.projection_update_p99_us".to_owned(),
        category: GateCategory::Mobile,
        measured: GateValue::Int(p99_us),
        unit: "us".to_owned(),
        target: GateValue::Int(budget.target_mobile_projection_p99_us),
        hard_gate: GateValue::Int(budget.max_mobile_projection_p99_us),
        lower_is_better: true,
        detail: format!("500 incremental MobileUiStore event+JSON projections (p50={p50_us} us)"),
        status,
    }]
}
