//! M2 + M3 performance gates:
//! - M2 `platform.hook_callback_p99`: non-blocking OS hook callback dwell time (`<= 500 us`)
//! - M3 `m3.lazy_clipboard_25mb_idle_wire`: bytes transmitted when copying 25 MiB screenshot before paste (`<= 512 B`)
//! - M3 `m3.shelf_file_blake3_mib_s`: 16 MiB disk-to-disk QUIC Lane-3 file transfer with streaming BLAKE3 (`>= 350 MiB/s`)

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use tokio::time::timeout;
use unbezel_platform::{HookDispatcher, HookLatencyTracker, MockPlatform, PlatformEvent};
use unbezel_proto::{
    ControlMessage, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge,
    Platform, encode_frame,
};
use unbezel_runtime::{LivePeerRuntime, RuntimeCommand, RuntimeConfig, RuntimeNotification};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

use crate::budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget};

/// Runs M2 hook callback latency and M3 lazy clipboard + BLAKE3 shelf throughput gates.
pub fn run_m2_m3_gates(budget: &M0Budget, enforce_in_debug: bool) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !enforce_in_debug {
        return vec![GateCheckResult {
            name: "m2_m3.release_required".to_owned(),
            category: GateCategory::PayloadM3,
            measured: GateValue::ZERO,
            unit: "-".to_owned(),
            target: GateValue::ZERO,
            hard_gate: GateValue::ZERO,
            lower_is_better: true,
            detail: "run with `cargo perf-gate` (--release) to enforce M2+M3 gates".to_owned(),
            status: GateStatus::SkippedDebug,
        }];
    }

    let hook_check = measure_hook_callback_gate(budget);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for M2/M3 gates");

    let (lazy_check, shelf_check) = rt.block_on(measure_m3_lazy_and_shelf_gates(budget));
    vec![hook_check, lazy_check, shelf_check]
}

fn measure_hook_callback_gate(budget: &M0Budget) -> GateCheckResult {
    let (tx, rx) = mpsc::sync_channel(4096);
    let tracker = Arc::new(HookLatencyTracker::new());
    let dispatcher = HookDispatcher::new(tx, Arc::clone(&tracker));

    // Drain receiver in background just like `LivePeerRuntime`'s event bridge thread.
    let drain = std::thread::spawn(move || while rx.recv().is_ok() {});

    for i in 0..4_000u64 {
        dispatcher.dispatch(PlatformEvent::PointerDelta {
            dx_px: 3.0,
            dy_px: -1.0,
            now_ms: i,
        });
    }
    drop(dispatcher);
    let _ = drain.join();

    let snap = tracker.snapshot();
    eval_upper(
        "platform.hook_callback_p99",
        GateCategory::PlatformM2,
        snap.p99_ns,
        "ns",
        budget.target_hook_callback_p99_ns,
        budget.max_hook_callback_p99_ns,
        format!(
            "p50={}ns p95={}ns p99={}ns max={}ns dropped={}",
            snap.p50_ns, snap.p95_ns, snap.p99_ns, snap.max_ns, snap.dropped_events
        ),
    )
}

async fn measure_m3_lazy_and_shelf_gates(budget: &M0Budget) -> (GateCheckResult, GateCheckResult) {
    let temp_dir = std::env::temp_dir().join(format!("unbezel-perf-m3-{}", std::process::id()));
    let win_inbox = temp_dir.join("win-inbox");
    let mac_inbox = temp_dir.join("mac-inbox");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    tokio::fs::create_dir_all(&win_inbox)
        .await
        .expect("mkdir win");
    tokio::fs::create_dir_all(&mac_inbox)
        .await
        .expect("mkdir mac");

    let win_dev = perf_device("win", Platform::Windows);
    let mac_dev = perf_device("mac", Platform::MacOs);

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        win_dev.clone(),
        NodeIdentity::generate("perf-m3-win").expect("win id"),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind win");
    let win_addr = win_node.local_addr().expect("addr");

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        mac_dev.clone(),
        NodeIdentity::generate("perf-m3-mac").expect("mac id"),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind mac");

    let accept_task = tokio::spawn({
        let n = win_node.clone();
        async move { n.accept().await.expect("accept").expect("session") }
    });
    let mac_session = mac_node.connect(win_addr).await.expect("connect");
    let win_session = accept_task.await.expect("join");

    let (win_mock, win_bundle) = MockPlatform::create();
    let (_mac_mock, mac_bundle) = MockPlatform::create();

    let mut win_cfg = RuntimeConfig::new(Edge::Right, win_inbox);
    win_cfg.poll_local_clipboard = false;
    let mut mac_cfg = RuntimeConfig::new(Edge::Left, mac_inbox);
    mac_cfg.poll_local_clipboard = false;

    let win_handle =
        LivePeerRuntime::spawn(win_dev, win_session, win_bundle, win_cfg).expect("win");
    let mut mac_handle =
        LivePeerRuntime::spawn(mac_dev, mac_session, mac_bundle, mac_cfg).expect("mac");

    let lazy_check =
        run_lazy_clipboard_check(budget, &win_mock, &win_handle, &mut mac_handle).await;
    let shelf_check = run_shelf_file_check(budget, &temp_dir, &win_handle, &mut mac_handle).await;

    win_handle.shutdown().await;
    mac_handle.shutdown().await;
    win_node.close("done");
    mac_node.close("done");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;

    (lazy_check, shelf_check)
}

async fn run_lazy_clipboard_check(
    budget: &M0Budget,
    win_mock: &MockPlatform,
    win_handle: &unbezel_runtime::LivePeerHandle,
    mac_handle: &mut unbezel_runtime::LivePeerHandle,
) -> GateCheckResult {
    let big_png = vec![0x7Au8; 25 * 1024 * 1024];
    win_mock.set_local_clipboard("image/png", big_png);
    win_handle
        .send(RuntimeCommand::PublishLocalClipboardNow)
        .expect("publish");

    let offer = timeout(Duration::from_secs(2), async {
        while let Some(n) = mac_handle.notifications.recv().await {
            if let RuntimeNotification::ClipboardOfferReceived(o) = n {
                return o;
            }
        }
        panic!("no clipboard offer received");
    })
    .await
    .expect("clipboard offer timeout");

    let wire_bytes = encode_frame(&ControlMessage::ClipboardOffer(offer.clone()))
        .expect("encode offer")
        .len() as u64;
    let eager_reads = win_mock.clipboard_read_count();
    let lazy_measured = if eager_reads == 0 {
        wire_bytes
    } else {
        offer.total_bytes
    };
    eval_upper(
        "m3.lazy_clipboard_25mb_idle_wire",
        GateCategory::PayloadM3,
        lazy_measured,
        "B",
        budget.target_lazy_clipboard_idle_bytes,
        budget.max_lazy_clipboard_idle_bytes,
        format!(
            "25 MiB PNG offer wire={wire_bytes} B, eager_reads={eager_reads} (body fetched only on paste)"
        ),
    )
}

async fn run_shelf_file_check(
    budget: &M0Budget,
    temp_dir: &std::path::Path,
    win_handle: &unbezel_runtime::LivePeerHandle,
    mac_handle: &mut unbezel_runtime::LivePeerHandle,
) -> GateCheckResult {
    let file_size_bytes: usize = 16 * 1024 * 1024;
    let src_path = temp_dir.join("perf_16mb_footage.bin");
    let payload: Vec<u8> = (0..file_size_bytes).map(|i| (i & 0xFF) as u8).collect();
    let expected_hash = blake3::hash(&payload).to_hex().to_string();
    tokio::fs::write(&src_path, &payload)
        .await
        .expect("write 16mb fixture");

    win_handle
        .send(RuntimeCommand::DropFilesToEdge {
            edge: Edge::Right,
            paths: vec![src_path],
        })
        .expect("drop");

    let parked = timeout(Duration::from_secs(2), async {
        while let Some(n) = mac_handle.notifications.recv().await {
            if let RuntimeNotification::ShelfParked(item) = n {
                return item;
            }
        }
        panic!("no shelf park");
    })
    .await
    .expect("shelf park timeout");

    let transfer_start = Instant::now();
    mac_handle
        .send(RuntimeCommand::TakeShelfItem {
            payload_id: parked.offer.id,
        })
        .expect("take");

    let (received_hash, landed_bytes) = timeout(Duration::from_secs(10), async {
        while let Some(n) = mac_handle.notifications.recv().await {
            if let RuntimeNotification::ShelfFileReceived {
                bytes_transferred,
                blake3_hex,
                ..
            } = n
            {
                return (blake3_hex, bytes_transferred);
            }
        }
        panic!("no shelf file received");
    })
    .await
    .expect("shelf transfer timeout");

    let elapsed = transfer_start.elapsed();
    let hash_ok = received_hash == expected_hash && landed_bytes == file_size_bytes as u64;
    let mib_s = if hash_ok {
        ((landed_bytes as f64) / (1024.0 * 1024.0) / elapsed.as_secs_f64().max(1e-9)) as u64
    } else {
        0
    };

    eval_lower(
        "m3.shelf_file_blake3_mib_s",
        GateCategory::PayloadM3,
        mib_s,
        "MiB/s",
        budget.target_shelf_file_mib_s,
        budget.min_shelf_file_mib_s,
        format!(
            "16 MiB disk->QUIC->disk in {:.1}ms | blake3_verified={hash_ok}",
            elapsed.as_secs_f64() * 1000.0
        ),
    )
}

fn eval_upper(
    name: &str,
    category: GateCategory,
    measured: u64,
    unit: &str,
    target: u64,
    hard_gate: u64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let status = if measured <= target {
        GateStatus::PassTarget
    } else if measured <= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status,
    }
}

fn eval_lower(
    name: &str,
    category: GateCategory,
    measured: u64,
    unit: &str,
    target: u64,
    hard_gate: u64,
    detail: impl Into<String>,
) -> GateCheckResult {
    let status = if measured >= target {
        GateStatus::PassTarget
    } else if measured >= hard_gate {
        GateStatus::PassHardGate
    } else {
        GateStatus::Fail
    };
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::Int(measured),
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: false,
        detail: detail.into(),
        status,
    }
}

fn perf_device(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        id,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
        DeviceCapabilities::desktop_full(),
    )
}
