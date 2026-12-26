//! Upgraded 10x stability, concurrency, and platform performance gates:
//! - `m3.bulk_concurrent_screenshot_ms`: small screenshot latency during concurrent 32 MiB shelf file transfer
//! - `stability.bulk_fault_recovery`: Lane-3 recovery after malformed/path-traversal streams without reconnect
//! - `stability.slow_peer_isolation_p99_us`: healthy peer control RTT p99 while a stalled peer saturates broadcasts
//! - `stability.stale_warp_and_stuck_key_free`: out-of-order warp rejection, churn stuck-key immunity, and RPC disconnect cleanup
//! - `platform.capture_4k_resize_encode_ms`: 4K RGBA -> 720p bilinear downscale + PNG encode median latency
//! - `platform.clipboard_meta_poll_p99_us`: steady-state native local clipboard metadata polling p99 latency

use std::{
    hint::black_box,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{sync::mpsc, time::timeout};
use unbezel_platform::{
    InputInjector, MockPlatform, PlatformEvent,
    capture::{encode_rgba_png, generate_synthetic_png, resize_rgba_bilinear},
};
use unbezel_proto::{
    ButtonState, CapturedScreen, ControlMessage, DatagramFrame, DeviceCapabilities, DeviceId,
    DeviceInfo, DeviceRole, DisplaySpec, Edge, ImageFormat, KeyCode, KeyState, MouseButton,
    PayloadId, Platform, ScreenCaptureRequest,
};
use unbezel_runtime::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification, split_platform_bundle,
};
use unbezel_transport::{NodeIdentity, PeerSession, QuicConfig, QuicNode, TrustStore};

use crate::budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget};

const CONCURRENT_BULK_BYTES: usize = 32 * 1024 * 1024;
const SLOW_PEER_TIMEOUT_MS: u64 = 3_000;
const SLOW_PEER_SATURATION_COUNT: usize = 256;
const SLOW_PEER_PAYLOAD_BYTES: usize = 128 * 1024;
const SLOW_PEER_PROBE_COUNT: u64 = 50;

/// Runs stability, Lane-3 concurrency, and platform capture/clipboard performance gates.
pub fn run_stability_and_platform_gates(
    budget: &M0Budget,
    enforce_in_debug: bool,
) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !enforce_in_debug {
        return vec![GateCheckResult {
            name: "stability.release_required".to_owned(),
            category: GateCategory::Stability,
            measured: GateValue::ZERO,
            unit: "-".to_owned(),
            target: GateValue::ZERO,
            hard_gate: GateValue::ZERO,
            lower_is_better: true,
            detail: "run with `cargo perf-gate` (--release) to enforce stability & platform gates"
                .to_owned(),
            status: GateStatus::SkippedDebug,
        }];
    }

    let capture_check = measure_capture_4k_resize_encode(budget);
    let clipboard_check = measure_clipboard_meta_poll(budget);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for stability perf gates");

    let (concurrent_shot, fault_recovery, slow_peer, stale_warp_and_keys) = rt.block_on(async {
        let concurrent_shot = measure_bulk_concurrent_screenshot(budget).await;
        let fault_recovery = measure_bulk_fault_recovery(budget).await;
        let slow_peer = measure_slow_peer_isolation(budget).await;
        let stale_warp_and_keys = measure_stale_warp_and_stuck_key_free(budget).await;
        (
            concurrent_shot,
            fault_recovery,
            slow_peer,
            stale_warp_and_keys,
        )
    });

    vec![
        concurrent_shot,
        fault_recovery,
        slow_peer,
        stale_warp_and_keys,
        capture_check,
        clipboard_check,
    ]
}

async fn measure_bulk_concurrent_screenshot(budget: &M0Budget) -> GateCheckResult {
    let temp_dir =
        std::env::temp_dir().join(format!("unbezel-perf-bulk-conc-{}", std::process::id()));
    let inbox_dir = temp_dir.join("inbox");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    tokio::fs::create_dir_all(&inbox_dir)
        .await
        .expect("create bulk concurrency inbox");

    let src_path = temp_dir.join("bulk_32mb.bin");
    write_pattern_file(&src_path, CONCURRENT_BULK_BYTES).await;

    let hub_dev = perf_device("hub-conc", Platform::Windows);
    let peer_dev = perf_device("peer-conc", Platform::MacOs);
    let hub_node = bind_loopback_node(&hub_dev);
    let hub_addr = hub_node.local_addr().expect("hub addr");
    let peer_node = bind_loopback_node(&peer_dev);

    let (hub_side, peer_side) = connect_pair(&hub_node, hub_addr, &peer_node).await;
    let (_hub_mock, mut hub) = spawn_mock_hub(&hub_dev, &inbox_dir);
    add_peer_and_wait(&hub, hub_side, Edge::Right, &peer_dev.id).await;

    let peer_responder = spawn_capture_responder(peer_side.clone(), synthetic_test_screenshot());

    // Warm up the control & screenshot bulk path before timing under 32 MiB load.
    let _ = timeout(
        Duration::from_secs(2),
        hub.client()
            .capture_remote_screen(peer_dev.id.clone(), small_capture_request()),
    )
    .await;

    let file_start = Instant::now();
    let file_task = tokio::spawn({
        let s = peer_side.clone();
        let path = src_path.clone();
        async move {
            s.send_shelf_file_bulk(PayloadId(7001), "bulk_32mb.bin".to_owned(), &path)
                .await
        }
    });

    // Give the 32 MiB stream a brief head start so it is accepted and actively streaming on Lane 3.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let overlapped = !file_task.is_finished();

    let shot_start = Instant::now();
    let shot_res = timeout(
        Duration::from_secs(5),
        hub.client()
            .capture_remote_screen(peer_dev.id.clone(), small_capture_request()),
    )
    .await;
    let shot_elapsed = shot_start.elapsed();

    let file_send_ok = matches!(
        timeout(Duration::from_secs(5), file_task).await,
        Ok(Ok(Ok(_)))
    );
    let file_landed =
        wait_for_shelf_received(&mut hub, PayloadId(7001), Duration::from_secs(5)).await;
    let file_ms = file_start.elapsed().as_millis();

    peer_responder.abort();
    peer_side.close("done");
    peer_node.close("done");
    hub_node.close("done");
    let _ = timeout(Duration::from_millis(500), hub.shutdown()).await;
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;

    let (measured_ms, detail) = format_concurrent_screenshot_outcome(
        shot_res,
        shot_elapsed,
        overlapped,
        file_ms,
        file_send_ok,
        file_landed,
    );

    eval_upper(
        "m3.bulk_concurrent_screenshot_ms",
        GateCategory::PayloadM3,
        measured_ms,
        "ms",
        budget.target_bulk_concurrent_screenshot_ms,
        budget.max_bulk_concurrent_screenshot_ms,
        detail,
    )
}

fn synthetic_test_screenshot() -> CapturedScreen {
    let shot_png = generate_synthetic_png(320, 180).expect("generate 320x180 synthetic png");
    CapturedScreen {
        request_id: 0,
        width: 320,
        height: 180,
        logical_width: 320,
        logical_height: 180,
        scale_factor: 1.0,
        mime_type: "image/png".to_owned(),
        bytes: shot_png,
    }
}

fn small_capture_request() -> ScreenCaptureRequest {
    ScreenCaptureRequest {
        request_id: 0,
        region: None,
        max_width: Some(320),
        format: ImageFormat::Png,
    }
}

fn format_concurrent_screenshot_outcome<E: std::fmt::Display>(
    shot_res: Result<Result<CapturedScreen, E>, tokio::time::error::Elapsed>,
    shot_elapsed: Duration,
    overlapped: bool,
    file_ms: u128,
    file_send_ok: bool,
    file_landed: bool,
) -> (u64, String) {
    match shot_res {
        Ok(Ok(cap)) if !cap.bytes.is_empty() && file_send_ok && file_landed => (
            shot_elapsed.as_millis() as u64,
            format!(
                "shot={:.1}ms ({} B) during 32MiB file (overlapped={overlapped}, file_ms={file_ms}, send_ok={file_send_ok}, landed={file_landed})",
                shot_elapsed.as_secs_f64() * 1000.0,
                cap.bytes.len()
            ),
        ),
        Ok(Ok(cap)) if !cap.bytes.is_empty() => (
            5_000,
            format!(
                "32MiB concurrent bulk file failed to complete (send_ok={file_send_ok}, landed={file_landed}, overlapped={overlapped}, file_ms={file_ms}, shot={:.1}ms/{} B)",
                shot_elapsed.as_secs_f64() * 1000.0,
                cap.bytes.len()
            ),
        ),
        Ok(Ok(_)) => (
            5_000,
            "screenshot payload returned empty bytes during 32MiB bulk transfer".to_owned(),
        ),
        Ok(Err(e)) => (
            5_000,
            format!("screenshot RPC failed during 32MiB bulk: {e}"),
        ),
        Err(_) => (
            5_000,
            format!(
                "screenshot timed out after 5000ms during 32MiB file (overlapped={overlapped}, file_ms={file_ms})"
            ),
        ),
    }
}

async fn measure_bulk_fault_recovery(budget: &M0Budget) -> GateCheckResult {
    let temp_dir =
        std::env::temp_dir().join(format!("unbezel-perf-bulk-fault-{}", std::process::id()));
    let inbox_dir = temp_dir.join("inbox");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    tokio::fs::create_dir_all(&inbox_dir)
        .await
        .expect("create bulk fault inbox");

    let tiny_src = temp_dir.join("tiny_fault_src.txt");
    tokio::fs::write(&tiny_src, b"fault-injection")
        .await
        .expect("write tiny fault file");

    let hub_dev = perf_device("hub-fault", Platform::Windows);
    let peer_dev = perf_device("peer-fault", Platform::MacOs);
    let hub_node = bind_loopback_node(&hub_dev);
    let hub_addr = hub_node.local_addr().expect("hub addr");
    let peer_node = bind_loopback_node(&peer_dev);

    let (hub_side, peer_side) = connect_pair(&hub_node, hub_addr, &peer_node).await;
    let (hub_mock, mut hub) = spawn_mock_hub(&hub_dev, &inbox_dir);

    hub.send(HubCommand::AddPeer {
        session: hub_side,
        preferred_edge: Some(Edge::Right),
        origin_mm: None,
    })
    .expect("add peer");
    wait_for_peer_listed(&hub, &peer_dev.id, Duration::from_secs(2)).await;

    // 1. Inject path-traversal Lane-3 stream (`../escape.txt`).
    let _ = timeout(
        Duration::from_secs(2),
        peer_side.send_shelf_file_bulk(PayloadId(9001), "../escape.txt".to_owned(), &tiny_src),
    )
    .await;

    // 2. Inject wrong-tag Lane-3 stream (`STREAM_TAG_BULK` instead of `STREAM_TAG_TYPED_BULK`).
    let _ = timeout(
        Duration::from_secs(2),
        peer_side.send_bulk_stream(9002, 128, 128),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;

    let escaped = tokio::fs::try_exists(temp_dir.join("escape.txt"))
        .await
        .unwrap_or(false);

    // 3. Send a valid clipboard bulk payload on the SAME session without reconnecting.
    let valid_payload = b"unbezel-bulk-fault-recovery-ok";
    let send_ok = matches!(
        timeout(
            Duration::from_secs(2),
            peer_side.send_clipboard_bulk(PayloadId(9003), "text/plain".to_owned(), valid_payload,),
        )
        .await,
        Ok(Ok(_))
    );

    let mut warnings_seen = 0usize;
    let arrived = timeout(Duration::from_secs(2), async {
        while let Some(note) = hub.notifications.recv().await {
            match note {
                HubNotification::Warning(_) => warnings_seen += 1,
                HubNotification::ClipboardMaterialized {
                    offer_id,
                    bytes_len,
                    ..
                } if offer_id == PayloadId(9003) && bytes_len == valid_payload.len() => {
                    return true;
                }
                _ => {}
            }
        }
        false
    })
    .await
    .unwrap_or(false);

    let bytes_match =
        hub_mock.get_clipboard_bytes("text/plain").as_deref() == Some(valid_payload.as_slice());
    let recovered = !escaped && send_ok && arrived && bytes_match;

    peer_side.close("done");
    peer_node.close("done");
    hub_node.close("done");
    let _ = timeout(Duration::from_millis(500), hub.shutdown()).await;
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;

    eval_lower(
        "stability.bulk_fault_recovery",
        GateCategory::Stability,
        u64::from(recovered),
        "ok",
        budget.target_bulk_fault_recovery,
        budget.min_bulk_fault_recovery,
        format!(
            "escaped={escaped} warnings={warnings_seen} send_ok={send_ok} arrived={arrived} bytes_match={bytes_match}"
        ),
    )
}

async fn measure_slow_peer_isolation(budget: &M0Budget) -> GateCheckResult {
    let hub_dev = perf_device("hub-iso", Platform::Windows);
    let healthy_dev = perf_device("peer-healthy", Platform::MacOs);
    let stalled_dev = perf_device("peer-stalled", Platform::Android);

    let hub_node = bind_loopback_node(&hub_dev);
    let hub_addr = hub_node.local_addr().expect("hub addr");
    let healthy_node = bind_loopback_node(&healthy_dev);
    let stalled_node = bind_loopback_node(&stalled_dev);

    let (hub_a, peer_a) = connect_pair(&hub_node, hub_addr, &healthy_node).await;
    // Peer B completes the Hello handshake inside `connect`, then NEVER reads its control stream.
    let (hub_b, peer_b_stalled) = connect_pair(&hub_node, hub_addr, &stalled_node).await;

    let (hub_mock, hub) = spawn_mock_hub(&hub_dev, &std::env::temp_dir());
    add_peer_and_wait(&hub, hub_a, Edge::Left, &healthy_dev.id).await;
    add_peer_and_wait(&hub, hub_b, Edge::Right, &stalled_dev.id).await;

    let max_sat_seen = Arc::new(AtomicUsize::new(0));
    let (peer_a_reader, mut ack_rx) =
        spawn_healthy_peer_reader(peer_a.clone(), Arc::clone(&max_sat_seen));

    // Warm up healthy peer control path before saturation.
    for i in 0..5u64 {
        let token = 0xAA00_0000 + i;
        let _ = peer_a
            .send_control(&ControlMessage::Heartbeat { sent_at_ms: token })
            .await;
        let _ = wait_for_ack(&mut ack_rx, token, Duration::from_millis(500)).await;
    }

    let probe_result = timeout(
        Duration::from_millis(SLOW_PEER_TIMEOUT_MS),
        run_slow_peer_saturation_probes(&hub_mock, &peer_a, &mut ack_rx, &max_sat_seen),
    )
    .await;

    // Close peer endpoints FIRST so a wedged hub `send_control` unblocks immediately on cleanup.
    peer_a_reader.abort();
    peer_b_stalled.close("done");
    stalled_node.close("done");
    peer_a.close("done");
    healthy_node.close("done");
    hub_node.close("done");
    let _ = timeout(Duration::from_millis(500), hub.shutdown()).await;

    let (measured_us, detail) = match probe_result {
        Ok(Ok(samples)) => {
            let p99 = percentile(&samples, 99);
            (
                p99,
                format!(
                    "{} (healthy peer A during 32MiB stalled peer B saturation, sat_seen={})",
                    format_us_summary(&samples),
                    max_sat_seen.load(Ordering::Relaxed)
                ),
            )
        }
        Ok(Err(e)) => (
            SLOW_PEER_TIMEOUT_MS * 1_000,
            format!("healthy peer A control probe failed: {e}"),
        ),
        Err(_) => (
            SLOW_PEER_TIMEOUT_MS * 1_000,
            format!(
                "stalled peer B blocked hub control loop; timed out after {SLOW_PEER_TIMEOUT_MS}ms (sat_seen={})",
                max_sat_seen.load(Ordering::Relaxed)
            ),
        ),
    };

    eval_upper(
        "stability.slow_peer_isolation_p99_us",
        GateCategory::Stability,
        measured_us,
        "us",
        budget.target_slow_peer_isolation_p99_us,
        budget.max_slow_peer_isolation_p99_us,
        detail,
    )
}

fn spawn_healthy_peer_reader(
    session: PeerSession,
    max_seen: Arc<AtomicUsize>,
) -> (tokio::task::JoinHandle<()>, mpsc::UnboundedReceiver<u64>) {
    let (ack_tx, ack_rx) = mpsc::unbounded_channel::<u64>();
    let handle = tokio::spawn(async move {
        while let Ok(Some(msg)) = session.recv_control().await {
            match msg {
                ControlMessage::HeartbeatAck { sent_at_ms } => {
                    let _ = ack_tx.send(sent_at_ms);
                }
                ControlMessage::ForegroundAppChanged {
                    app_name: Some(ref name),
                    ..
                } => {
                    if let Some(rest) = name.strip_prefix("sat-")
                        && let Some(num_str) = rest.split('-').next()
                        && let Ok(idx) = num_str.parse::<usize>()
                    {
                        max_seen.fetch_max(idx, Ordering::Relaxed);
                    }
                }
                _ => {}
            }
        }
    });
    (handle, ack_rx)
}

async fn run_slow_peer_saturation_probes(
    hub_mock: &MockPlatform,
    peer_a: &PeerSession,
    ack_rx: &mut mpsc::UnboundedReceiver<u64>,
    max_sat_seen: &AtomicUsize,
) -> Result<Vec<u64>, String> {
    let pad = "X".repeat(SLOW_PEER_PAYLOAD_BYTES);
    // Saturate Peer B's control stream well beyond QUIC flow-control windows (32 MiB total).
    for idx in 1..=SLOW_PEER_SATURATION_COUNT {
        hub_mock.emit_event(PlatformEvent::ForegroundApp {
            app_name: Some(format!("sat-{idx:04}-{pad}")),
            fullscreen: false,
        });
    }

    // Let a healthy hub finish pumping the saturation burst to Peer A before measuring RTT.
    let drain_deadline = tokio::time::Instant::now() + Duration::from_millis(400);
    while tokio::time::Instant::now() < drain_deadline
        && max_sat_seen.load(Ordering::Relaxed) < SLOW_PEER_SATURATION_COUNT - 4
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Barrier probe ensures the hub control loop is still responsive after saturating Peer B.
    let barrier = 0xBB00_0001;
    peer_a
        .send_control(&ControlMessage::Heartbeat {
            sent_at_ms: barrier,
        })
        .await
        .map_err(|e| e.to_string())?;
    if !wait_for_ack(ack_rx, barrier, Duration::from_secs(3)).await {
        return Err("barrier ack missing".to_owned());
    }

    let small_pad = "Y".repeat(1024);
    let mut samples = Vec::with_capacity(SLOW_PEER_PROBE_COUNT as usize);
    for i in 0..SLOW_PEER_PROBE_COUNT {
        if i % 5 == 0 {
            hub_mock.emit_event(PlatformEvent::ForegroundApp {
                app_name: Some(format!("live-{i:03}-{small_pad}")),
                fullscreen: false,
            });
        }
        let token = 0xCC00_0000 + i;
        let t0 = Instant::now();
        peer_a
            .send_control(&ControlMessage::Heartbeat { sent_at_ms: token })
            .await
            .map_err(|e| e.to_string())?;
        if !wait_for_ack(ack_rx, token, Duration::from_secs(3)).await {
            return Err(format!("probe {i} ack missing"));
        }
        samples.push(t0.elapsed().as_micros() as u64);
    }
    samples.sort_unstable();
    Ok(samples)
}

async fn measure_stale_warp_and_stuck_key_free(budget: &M0Budget) -> GateCheckResult {
    let hub_dev = perf_device("hub-stab", Platform::Windows);
    let bystander_dev = perf_device("peer-bystander", Platform::Android);

    let hub_node = bind_loopback_node(&hub_dev);
    let hub_addr = hub_node.local_addr().expect("hub addr");
    let bystander_node = bind_loopback_node(&bystander_dev);

    let (hub_bystander, peer_bystander) = connect_pair(&hub_node, hub_addr, &bystander_node).await;
    let (hub_mock, hub) = spawn_mock_hub(&hub_dev, &std::env::temp_dir());
    hub.send(HubCommand::AddPeer {
        session: hub_bystander,
        preferred_edge: Some(Edge::Left),
        origin_mm: None,
    })
    .expect("add bystander");
    wait_for_peer_listed(&hub, &bystander_dev.id, Duration::from_secs(2)).await;

    // (i) Stale out-of-order PointerWarp rejection.
    let (stale_warp_anomalies, final_cursor) =
        check_stale_pointer_warp(&hub_node, hub_addr, &hub, &hub_mock).await;

    // (ii) 5 rapid disconnect/reconnect churn cycles with keys & buttons held.
    let stuck_input_anomalies =
        check_churn_stuck_inputs(&hub_node, hub_addr, &hub, &hub_mock).await;

    // (iii) Pending remote capture/state RPC fails cleanly when peer disconnects (no hang).
    let rpc_anomalies = check_rpc_disconnect_cleanup(&hub_node, hub_addr, &hub).await;

    peer_bystander.close("done");
    bystander_node.close("done");
    hub_node.close("done");
    let _ = timeout(Duration::from_millis(500), hub.shutdown()).await;

    let total_anomalies = stale_warp_anomalies + stuck_input_anomalies + rpc_anomalies;
    eval_upper(
        "stability.stale_warp_and_stuck_key_free",
        GateCategory::Stability,
        total_anomalies,
        "err",
        budget.target_stale_warp_and_stuck_key_anomalies,
        budget.max_stale_warp_and_stuck_key_anomalies,
        format!(
            "stale_warp={stale_warp_anomalies} (cursor=({:.0},{:.0})), stuck_inputs={stuck_input_anomalies} (5 churn cycles), rpc_hangs={rpc_anomalies}",
            final_cursor.0, final_cursor.1
        ),
    )
}

async fn check_stale_pointer_warp(
    hub_node: &QuicNode,
    hub_addr: SocketAddr,
    hub: &DeskHubHandle,
    hub_mock: &MockPlatform,
) -> (u64, (f32, f32)) {
    let warp_dev = perf_device("peer-warp", Platform::MacOs);
    let warp_node = bind_loopback_node(&warp_dev);
    let (hub_side, peer_side) = connect_pair(hub_node, hub_addr, &warp_node).await;
    hub.send(HubCommand::AddPeer {
        session: hub_side,
        preferred_edge: Some(Edge::Right),
        origin_mm: None,
    })
    .expect("add warp peer");
    wait_for_peer_listed(hub, &warp_dev.id, Duration::from_secs(2)).await;

    let _ = peer_side.send_datagram(&DatagramFrame::PointerWarp {
        seq: 10,
        x_px: 500.0,
        y_px: 400.0,
    });
    let reached_initial = wait_until(Duration::from_millis(500), || {
        let (x, y) = hub_mock.cursor_position();
        (x - 500.0).abs() < 0.5 && (y - 400.0).abs() < 0.5
    })
    .await;

    // Now send stale out-of-order PointerWarp (seq=5 < seq=10).
    let _ = peer_side.send_datagram(&DatagramFrame::PointerWarp {
        seq: 5,
        x_px: 10.0,
        y_px: 10.0,
    });
    tokio::time::sleep(Duration::from_millis(15)).await;
    let _ = peer_side.send_datagram(&DatagramFrame::Ping {
        seq: 1001,
        sent_at_us: 1,
    });
    let _ = timeout(Duration::from_millis(500), async {
        loop {
            if let Ok(DatagramFrame::Pong { seq: 1001, .. }) = peer_side.recv_datagram().await {
                break;
            }
        }
    })
    .await;
    let _ = hub.client().local_state().await;

    let final_cursor = hub_mock.cursor_position();
    let anomaly = u64::from(
        !reached_initial
            || (final_cursor.0 - 500.0).abs() > 0.5
            || (final_cursor.1 - 400.0).abs() > 0.5,
    );

    peer_side.close("done");
    warp_node.close("done");
    wait_for_peer_removed(hub, &warp_dev.id, Duration::from_secs(1)).await;
    (anomaly, final_cursor)
}

async fn check_churn_stuck_inputs(
    hub_node: &QuicNode,
    hub_addr: SocketAddr,
    hub: &DeskHubHandle,
    hub_mock: &MockPlatform,
) -> u64 {
    let churn_dev = perf_device("peer-churn", Platform::MacOs);
    let mut anomalies = 0u64;

    for cycle in 0..5u32 {
        let node1 = bind_loopback_node(&churn_dev);
        let (hub_s1, peer_s1) = connect_pair(hub_node, hub_addr, &node1).await;
        hub.send(HubCommand::AddPeer {
            session: hub_s1,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .expect("add churn peer");
        wait_for_peer_listed(hub, &churn_dev.id, Duration::from_secs(2)).await;

        let _ = peer_s1
            .send_control(&ControlMessage::Key {
                code: KeyCode::ShiftLeft,
                state: KeyState::Down,
            })
            .await;
        let _ = peer_s1
            .send_control(&ControlMessage::Key {
                code: KeyCode::KeyA,
                state: KeyState::Down,
            })
            .await;
        let _ = peer_s1
            .send_control(&ControlMessage::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Down,
            })
            .await;

        let held_ready = wait_until(Duration::from_millis(500), || {
            let keys = hub_mock.held_keys();
            let btns = InputInjector::held_buttons(hub_mock);
            keys.contains(&KeyCode::ShiftLeft)
                && keys.contains(&KeyCode::KeyA)
                && btns.contains(&MouseButton::Left)
        })
        .await;
        if !held_ready {
            anomalies += 1;
        }

        if cycle % 2 == 0 {
            // Abrupt disconnect while another peer (bystander) stays connected.
            peer_s1.close("abrupt churn drop");
            node1.close("abrupt churn drop");
            wait_for_peer_removed(hub, &churn_dev.id, Duration::from_secs(1)).await;
        } else {
            // Fast reconnect replacement before old connection closes.
            let node2 = bind_loopback_node(&churn_dev);
            let (hub_s2, peer_s2) = connect_pair(hub_node, hub_addr, &node2).await;
            hub.send(HubCommand::AddPeer {
                session: hub_s2,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .expect("replace churn peer");
            // `local_state()` is FIFO behind `AddPeer`, ensuring replacement completed.
            let _ = hub.client().local_state().await;

            let leftover_replace =
                hub_mock.held_keys().len() + InputInjector::held_buttons(hub_mock).len();
            if leftover_replace > 0 {
                anomalies += leftover_replace as u64;
                let _ = hub_mock.release_all();
            }

            peer_s1.close("replaced");
            node1.close("replaced");
            peer_s2.close("cycle end");
            node2.close("cycle end");
            wait_for_peer_removed(hub, &churn_dev.id, Duration::from_secs(1)).await;
        }

        let leftover = hub_mock.held_keys().len() + InputInjector::held_buttons(hub_mock).len();
        if leftover > 0 {
            anomalies += leftover as u64;
            let _ = hub_mock.release_all();
        }
    }

    anomalies
}

async fn check_rpc_disconnect_cleanup(
    hub_node: &QuicNode,
    hub_addr: SocketAddr,
    hub: &DeskHubHandle,
) -> u64 {
    let rpc_dev = perf_device("peer-rpc", Platform::MacOs);
    let rpc_node = bind_loopback_node(&rpc_dev);
    let (hub_side, peer_side) = connect_pair(hub_node, hub_addr, &rpc_node).await;
    hub.send(HubCommand::AddPeer {
        session: hub_side,
        preferred_edge: Some(Edge::Right),
        origin_mm: None,
    })
    .expect("add rpc peer");
    wait_for_peer_listed(hub, &rpc_dev.id, Duration::from_secs(2)).await;

    let client = hub.client();
    let cap_task = tokio::spawn({
        let c = client.clone();
        let target = rpc_dev.id.clone();
        async move {
            c.capture_remote_screen(
                target,
                ScreenCaptureRequest {
                    request_id: 0,
                    region: None,
                    max_width: Some(320),
                    format: ImageFormat::Png,
                },
            )
            .await
        }
    });
    let state_task = tokio::spawn({
        let c = client;
        let target = rpc_dev.id.clone();
        async move { c.remote_state(target).await }
    });

    // Ensure both RPC requests are registered in the hub before dropping the peer.
    tokio::time::sleep(Duration::from_millis(40)).await;
    peer_side.close("disconnect during pending RPC");
    rpc_node.close("disconnect during pending RPC");

    let mut anomalies = 0u64;
    if !matches!(
        timeout(Duration::from_secs(2), cap_task).await,
        Ok(Ok(Err(_)))
    ) {
        anomalies += 1;
    }
    if !matches!(
        timeout(Duration::from_secs(2), state_task).await,
        Ok(Ok(Err(_)))
    ) {
        anomalies += 1;
    }

    wait_for_peer_removed(hub, &rpc_dev.id, Duration::from_secs(1)).await;
    anomalies
}

fn measure_capture_4k_resize_encode(budget: &M0Budget) -> GateCheckResult {
    const SRC_W: u32 = 3840;
    const SRC_H: u32 = 2160;
    const DST_W: u32 = 1280;
    const DST_H: u32 = 720;

    let rgba_4k = build_synthetic_4k_desktop_rgba(SRC_W, SRC_H);

    let mut runs = Vec::with_capacity(3);
    for _ in 0..3 {
        let t0 = Instant::now();
        let resized = resize_rgba_bilinear(SRC_W, SRC_H, &rgba_4k, DST_W, DST_H);
        let resize_dur = t0.elapsed();
        let encoded = encode_rgba_png(DST_W, DST_H, &resized).expect("encode 720p png");
        let total_dur = t0.elapsed();
        let encode_dur = total_dur.saturating_sub(resize_dur);
        black_box(encoded.len());
        runs.push((total_dur, resize_dur, encode_dur, encoded.len()));
    }
    runs.sort_by_key(|r| r.0);

    let median = runs[1];
    let measured_ms = median.0.as_millis() as u64;
    let detail = format!(
        "median={:.1}ms (resize={:.1}ms encode={:.1}ms png={}KiB) | runs=[{:.1},{:.1},{:.1}]ms",
        median.0.as_secs_f64() * 1000.0,
        median.1.as_secs_f64() * 1000.0,
        median.2.as_secs_f64() * 1000.0,
        median.3 / 1024,
        runs[0].0.as_secs_f64() * 1000.0,
        runs[1].0.as_secs_f64() * 1000.0,
        runs[2].0.as_secs_f64() * 1000.0,
    );

    eval_upper(
        "platform.capture_4k_resize_encode_ms",
        GateCategory::PlatformM2,
        measured_ms,
        "ms",
        budget.target_capture_4k_resize_encode_ms,
        budget.max_capture_4k_resize_encode_ms,
        detail,
    )
}

fn measure_clipboard_meta_poll(budget: &M0Budget) -> GateCheckResult {
    let clipboard = unbezel_platform::create_local_clipboard();

    // Warm up once to establish steady-state change counter/hash and verify availability.
    if let Err(err) = clipboard.read_local_meta() {
        return skipped_unavailable(
            "platform.clipboard_meta_poll_p99_us",
            GateCategory::PlatformM2,
            "us",
            budget.target_clipboard_meta_poll_p99_us,
            budget.max_clipboard_meta_poll_p99_us,
            format!("skipped: local clipboard unavailable ({err})"),
        );
    }

    let mut samples_us = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        match clipboard.read_local_meta() {
            Ok(meta) => {
                black_box(meta);
                samples_us.push(t0.elapsed().as_micros() as u64);
            }
            Err(err) => {
                return skipped_unavailable(
                    "platform.clipboard_meta_poll_p99_us",
                    GateCategory::PlatformM2,
                    "us",
                    budget.target_clipboard_meta_poll_p99_us,
                    budget.max_clipboard_meta_poll_p99_us,
                    format!("skipped: local clipboard unavailable during poll ({err})"),
                );
            }
        }
    }
    samples_us.sort_unstable();
    let p99 = percentile(&samples_us, 99);

    eval_upper(
        "platform.clipboard_meta_poll_p99_us",
        GateCategory::PlatformM2,
        p99,
        "us",
        budget.target_clipboard_meta_poll_p99_us,
        budget.max_clipboard_meta_poll_p99_us,
        format!(
            "{} (20 consecutive steady-state read_local_meta calls)",
            format_us_summary(&samples_us)
        ),
    )
}

fn build_synthetic_4k_desktop_rgba(width: u32, height: u32) -> Vec<u8> {
    let width_us = width as usize;
    let height_us = height as usize;
    let mut rgba = vec![0u8; width_us * height_us * 4];
    for py in 0..height_us {
        let row = py * width_us * 4;
        let green = ((py * 220) / height_us) as u8;
        let in_window_y = py >= 240 && py < height_us - 240;
        let is_text_band = in_window_y && ((py % 32) < 12);
        for px in 0..width_us {
            let offset = row + px * 4;
            if is_text_band && px >= 480 && px < width_us - 480 {
                let ink =
                    u8::from((px.wrapping_mul(37) ^ py.wrapping_mul(17)).trailing_zeros() >= 3);
                let luma = if ink == 1 { 235 } else { 30 };
                rgba[offset] = luma;
                rgba[offset + 1] = luma;
                rgba[offset + 2] = luma.saturating_add(12);
                rgba[offset + 3] = 255;
            } else {
                rgba[offset] = ((px * 200) / width_us) as u8;
                rgba[offset + 1] = green;
                rgba[offset + 2] = 148;
                rgba[offset + 3] = 255;
            }
        }
    }
    rgba
}

async fn write_pattern_file(path: &Path, total_bytes: usize) {
    let payload = vec![0x5Au8; total_bytes];
    tokio::fs::write(path, &payload)
        .await
        .expect("write 32 MiB bulk fixture");
}

fn bind_loopback_node(dev: &DeviceInfo) -> QuicNode {
    QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        dev.clone(),
        NodeIdentity::generate(&dev.name).expect("generate identity"),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .expect("bind loopback node")
}

async fn connect_pair(
    hub_node: &QuicNode,
    hub_addr: SocketAddr,
    peer_node: &QuicNode,
) -> (PeerSession, PeerSession) {
    let (accepted, connected) = tokio::join!(hub_node.accept(), peer_node.connect(hub_addr));
    let hub_side = accepted.expect("hub accept").expect("hub accepted session");
    let peer_side = connected.expect("peer connect");
    (hub_side, peer_side)
}

fn spawn_mock_hub(dev: &DeviceInfo, inbox_dir: &Path) -> (MockPlatform, DeskHubHandle) {
    let (mock, bundle) = MockPlatform::create();
    let (services, rx) = split_platform_bundle(bundle).expect("split platform bundle");
    let mut cfg = HubConfig::new(Edge::Right, inbox_dir.to_path_buf());
    cfg.poll_local_clipboard = false;
    cfg.allow_agent = true;
    let hub = DeskHubRuntime::spawn(dev.clone(), services, rx, cfg).expect("spawn desk hub");
    (mock, hub)
}

fn spawn_capture_responder(
    session: PeerSession,
    template: CapturedScreen,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok(Some(msg)) = session.recv_control().await {
            match msg {
                ControlMessage::AgentCaptureRequest(req) => {
                    let s = session.clone();
                    let mut cap = template.clone();
                    cap.request_id = req.request_id;
                    tokio::spawn(async move {
                        let _ = s.send_screenshot_bulk(&cap).await;
                    });
                }
                ControlMessage::Heartbeat { sent_at_ms } => {
                    let _ = session
                        .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                        .await;
                }
                _ => {}
            }
        }
    })
}

async fn add_peer_and_wait(
    hub: &DeskHubHandle,
    session: PeerSession,
    edge: Edge,
    peer_id: &DeviceId,
) {
    hub.send(HubCommand::AddPeer {
        session,
        preferred_edge: Some(edge),
        origin_mm: None,
    })
    .expect("add peer");
    wait_for_peer_listed(hub, peer_id, Duration::from_secs(2)).await;
}

async fn wait_for_peer_listed(hub: &DeskHubHandle, peer_id: &DeviceId, limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if let Ok(peers) = hub.client().list_peers().await
            && peers.iter().any(|p| &p.device.id == peer_id)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for peer `{peer_id}` to appear in hub");
}

async fn wait_for_peer_removed(hub: &DeskHubHandle, peer_id: &DeviceId, limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if let Ok(peers) = hub.client().list_peers().await
            && !peers.iter().any(|p| &p.device.id == peer_id)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_for_shelf_received(
    hub: &mut DeskHubHandle,
    expected_id: PayloadId,
    limit: Duration,
) -> bool {
    timeout(limit, async {
        while let Some(note) = hub.notifications.recv().await {
            if let HubNotification::ShelfFileReceived { payload_id, .. } = note
                && payload_id == expected_id
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

async fn wait_for_ack(
    ack_rx: &mut mpsc::UnboundedReceiver<u64>,
    expected: u64,
    limit: Duration,
) -> bool {
    timeout(limit, async {
        while let Some(token) = ack_rx.recv().await {
            if token == expected {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

async fn wait_until(limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    pred()
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[((sorted.len() - 1) * pct) / 100]
}

fn format_us_summary(sorted: &[u64]) -> String {
    format!(
        "p50={}us p95={}us p99={}us max={}us",
        percentile(sorted, 50),
        percentile(sorted, 95),
        percentile(sorted, 99),
        *sorted.last().unwrap_or(&0)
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

fn skipped_unavailable(
    name: &str,
    category: GateCategory,
    unit: &str,
    target: u64,
    hard_gate: u64,
    detail: impl Into<String>,
) -> GateCheckResult {
    GateCheckResult {
        name: name.to_owned(),
        category,
        measured: GateValue::ZERO,
        unit: unit.to_owned(),
        target: GateValue::Int(target),
        hard_gate: GateValue::Int(hard_gate),
        lower_is_better: true,
        detail: detail.into(),
        status: GateStatus::SkippedUnavailable,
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
