//! Wave-2 performance and stability gates:
//! - `net.zero_rtt_reconnect_ms`: warm session-ticket QUIC reconnect + first Pong (median of 3 cycles)
//! - `m3.compressible_bulk_mib_s`: 32 MiB structured JSONL log disk->QUIC->BLAKE3->disk throughput (median of 3)
//! - `m3.large_file_64mb_mib_s`: 64 MiB incompressible xorshift64* binary disk->QUIC->BLAKE3->disk throughput (median of 3)
//! - `stability.chaos_loss_reorder_anomalies`: deterministic in-process UDP Chaos Proxy (3% drop, 5% reorder, 2-8ms jitter)
//! - `stability.glare_reconnect_convergence_ms`: 3 consecutive simultaneous A<->B reconnect glare races
//! - `platform.native_capture_ms`: real local OS screen capture (`max_width=1280`, warmup + median of 3)

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    io::{Read as _, Write as _},
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    net::UdpSocket,
    sync::mpsc,
    task::JoinHandle,
    time::{self, timeout},
};
use unbezel_platform::{InputInjector, MockPlatform, PlatformError, PlatformEvent};
use unbezel_proto::{
    ButtonState, CapturedScreen, DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, Edge, ImageFormat, KeyCode, KeyState, MouseButton, PayloadId,
    Platform, ScreenCaptureRequest,
};
use unbezel_runtime::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification, LivePeerRuntime,
    RuntimeCommand, RuntimeConfig, RuntimeNotification, split_platform_bundle,
};
use unbezel_transport::{NodeIdentity, PeerSession, QuicConfig, QuicNode, TrustStore};

use crate::budget::{GateCategory, GateCheckResult, GateStatus, GateValue, M0Budget};

const ZERO_RTT_CYCLES: u32 = 3;
const ZERO_RTT_TIMEOUT: Duration = Duration::from_secs(3);

const COMPRESSIBLE_BULK_BYTES: usize = 32 * 1024 * 1024;
const LARGE_FILE_64MB_BYTES: usize = 64 * 1024 * 1024;
/// Minimum striped-transfer warmup size (`16 MiB == STRIPED_MIN_BYTES`) so warmup primes the exact
/// 4-stream striped QUIC + APFS path without burning an extra 64 MiB of SSD pSLC write cache.
const BULK_WARMUP_BYTES: usize = 16 * 1024 * 1024;
const BULK_TRANSFER_RUNS: usize = 3;
const BULK_TRANSFER_TIMEOUT: Duration = Duration::from_secs(20);

const CHAOS_FILE_BYTES: usize = 4 * 1024 * 1024;
const CHAOS_TIMEOUT: Duration = Duration::from_secs(10);
const CHAOS_DROP_PCT: u64 = 3;
const CHAOS_REORDER_PCT: u64 = 5;
const CHAOS_JITTER_MIN_MS: u64 = 2;
const CHAOS_JITTER_SPAN_MS: u64 = 7; // 2..=8 ms inclusive
const CHAOS_REORDER_EXTRA_MS: u64 = 4;
const CHAOS_UDP_BUF_BYTES: usize = 65_535;

const GLARE_ROUNDS: u32 = 3;
const GLARE_SETTLE_DELAY: Duration = Duration::from_millis(50);
const GLARE_ROUND_TIMEOUT: Duration = Duration::from_millis(1_500);
const GLARE_FAIL_MS: u64 = 1_500;

const NATIVE_CAPTURE_MAX_WIDTH: u32 = 1_280;
const NATIVE_CAPTURE_RUNS: usize = 3;
const NATIVE_CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Runs all 6 Wave-2 performance and stability gates (release-mode enforced).
pub fn run_wave2_gates(budget: &M0Budget, enforce_in_debug: bool) -> Vec<GateCheckResult> {
    if cfg!(debug_assertions) && !enforce_in_debug {
        return vec![GateCheckResult {
            name: "wave2.release_required".to_owned(),
            category: GateCategory::Stability,
            measured: GateValue::ZERO,
            unit: "-".to_owned(),
            target: GateValue::ZERO,
            hard_gate: GateValue::ZERO,
            lower_is_better: true,
            detail: "run with `cargo perf-gate` (--release) to enforce Wave-2 gates".to_owned(),
            status: GateStatus::SkippedDebug,
        }];
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for Wave-2 gates");

    rt.block_on(async {
        let zero_rtt = measure_zero_rtt_reconnect(budget).await;
        let compressible = measure_compressible_bulk(budget).await;
        // Run network-only chaos/glare gates between the 32 MiB and 64 MiB disk benchmarks so
        // entry-level SSD writeback buffers drain naturally instead of piling 480 MiB back-to-back.
        let chaos = measure_chaos_loss_reorder(budget).await;
        let glare = measure_glare_reconnect_convergence(budget).await;
        let large_64mb = measure_large_file_64mb(budget).await;
        let native_cap = measure_native_capture(budget).await;

        vec![zero_rtt, compressible, large_64mb, chaos, glare, native_cap]
    })
}

// ---------------------------------------------------------------------------
// Gate 1: net.zero_rtt_reconnect_ms
// ---------------------------------------------------------------------------

async fn measure_zero_rtt_reconnect(budget: &M0Budget) -> GateCheckResult {
    match run_zero_rtt_reconnect_cycles().await {
        Ok(mut cycle_durations) => {
            cycle_durations.sort_unstable();
            let median = cycle_durations[1];
            let detail = format!(
                "median={:.2}ms | runs=[{:.2},{:.2},{:.2}]ms (warm client QuicNode + same server NodeIdentity)",
                median.as_secs_f64() * 1000.0,
                cycle_durations[0].as_secs_f64() * 1000.0,
                cycle_durations[1].as_secs_f64() * 1000.0,
                cycle_durations[2].as_secs_f64() * 1000.0,
            );
            eval_upper(
                "net.zero_rtt_reconnect_ms",
                GateCategory::TransportM1,
                median.as_millis() as u64,
                "ms",
                budget.target_zero_rtt_reconnect_ms,
                budget.max_zero_rtt_reconnect_ms,
                detail,
            )
        }
        Err(reason) => eval_upper(
            "net.zero_rtt_reconnect_ms",
            GateCategory::TransportM1,
            ZERO_RTT_TIMEOUT.as_millis() as u64,
            "ms",
            budget.target_zero_rtt_reconnect_ms,
            budget.max_zero_rtt_reconnect_ms,
            reason,
        ),
    }
}

async fn run_zero_rtt_reconnect_cycles() -> Result<Vec<Duration>, String> {
    let srv_id = NodeIdentity::generate("w2-0rtt-srv").expect("server identity");
    let cli_id = NodeIdentity::generate("w2-0rtt-cli").expect("client identity");
    let srv_dev = perf_device("w2-0rtt-srv", Platform::Windows);
    let cli_dev = perf_device("w2-0rtt-cli", Platform::MacOs);

    // Reuse the SAME client QuicNode across warmup and all cycles so TLS 1.3 tickets stay cached.
    let client = bind_node_with_id(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), &cli_dev, cli_id);
    let mut server = bind_node_with_id(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        &srv_dev,
        srv_id.clone(),
    );
    let srv_addr = server.local_addr().expect("server addr");
    let mut responder = spawn_single_responder(&server);

    let warm_res = timeout(ZERO_RTT_TIMEOUT, async {
        let s = client.connect(srv_addr).await.map_err(|e| e.to_string())?;
        exchange_ping_pong(&s, 1).await?;
        Ok::<PeerSession, String>(s)
    })
    .await;

    let mut active_session = match warm_res {
        Ok(Ok(s)) => s,
        other => {
            server.close("warmup failed");
            client.close("warmup failed");
            responder.abort();
            return Err(format!("warmup handshake failed: {other:?}"));
        }
    };

    // Allow post-handshake TLS 1.3 NewSessionTicket CRYPTO frame to settle in client cache.
    time::sleep(Duration::from_millis(10)).await;

    let mut cycle_durations = Vec::with_capacity(ZERO_RTT_CYCLES as usize);

    for cycle in 0..ZERO_RTT_CYCLES {
        active_session.close("simulated server drop");
        server.close("simulated server drop");
        let _ = timeout(Duration::from_millis(500), server.wait_idle()).await;
        let _ = timeout(Duration::from_millis(500), responder).await;
        drop(server);

        server = match rebind_node(srv_addr, &srv_dev, srv_id.clone()).await {
            Ok(n) => n,
            Err(err) => {
                client.close("rebind failed");
                return Err(err);
            }
        };

        let recovery_start = Instant::now();
        responder = spawn_single_responder(&server);

        let seq = 100 + cycle;
        let reconnect_res = timeout(ZERO_RTT_TIMEOUT, async {
            let s = client.connect(srv_addr).await.map_err(|e| e.to_string())?;
            exchange_ping_pong(&s, seq).await?;
            Ok::<PeerSession, String>(s)
        })
        .await;

        match reconnect_res {
            Ok(Ok(s)) => {
                cycle_durations.push(recovery_start.elapsed());
                active_session = s;
                // Outside timing: let fresh session ticket arrive before next cycle drop.
                time::sleep(Duration::from_millis(5)).await;
            }
            Ok(Err(e)) => {
                server.close("cycle failed");
                responder.abort();
                client.close("cycle failed");
                return Err(format!("cycle {cycle} error: {e}"));
            }
            Err(_) => {
                server.close("cycle timeout");
                responder.abort();
                client.close("cycle timeout");
                return Err(format!(
                    "cycle {cycle} timed out after {}ms",
                    ZERO_RTT_TIMEOUT.as_millis()
                ));
            }
        }
    }

    active_session.close("done");
    server.close("done");
    client.close("done");
    responder.abort();
    Ok(cycle_durations)
}

fn spawn_single_responder(node: &QuicNode) -> JoinHandle<()> {
    let n = node.clone();
    tokio::spawn(async move {
        let accepted = n.accept().await;
        drop(n);
        if let Ok(Some(session)) = accepted {
            let _ = session.spawn_responder().await;
        }
    })
}

async fn exchange_ping_pong(session: &PeerSession, seq: u32) -> Result<(), String> {
    session
        .send_datagram(&DatagramFrame::Ping { seq, sent_at_us: 1 })
        .map_err(|e| format!("send ping failed: {e}"))?;
    loop {
        match session.recv_datagram().await {
            Ok(DatagramFrame::Pong { seq: r_seq, .. }) if r_seq == seq => return Ok(()),
            Ok(_) => {}
            Err(e) => return Err(format!("recv pong failed: {e}")),
        }
    }
}

async fn rebind_node(
    addr: SocketAddr,
    dev: &DeviceInfo,
    id: NodeIdentity,
) -> Result<QuicNode, String> {
    for _ in 0..40 {
        if let Ok(node) = QuicNode::bind(
            addr,
            dev.clone(),
            id.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        ) {
            return Ok(node);
        }
        time::sleep(Duration::from_millis(5)).await;
    }
    Err(format!("failed to rebind server QuicNode on {addr}"))
}

// ---------------------------------------------------------------------------
// Gates 2 & 3: m3.compressible_bulk_mib_s & m3.large_file_64mb_mib_s
// ---------------------------------------------------------------------------

async fn measure_compressible_bulk(budget: &M0Budget) -> GateCheckResult {
    let payload = generate_compressible_jsonl(COMPRESSIBLE_BULK_BYTES);
    run_shelf_file_transfer_gate(
        "m3.compressible_bulk_mib_s",
        "w2-comp32",
        "structured_logs_32mb.jsonl",
        &payload,
        budget.target_compressible_bulk_mib_s,
        budget.min_compressible_bulk_mib_s,
    )
    .await
}

async fn measure_large_file_64mb(budget: &M0Budget) -> GateCheckResult {
    let payload = generate_incompressible_bytes(LARGE_FILE_64MB_BYTES, 0xD1B5_4A32_D192_ED03);
    run_shelf_file_transfer_gate(
        "m3.large_file_64mb_mib_s",
        "w2-incomp64",
        "entropy_64mb.bin",
        &payload,
        budget.target_large_file_64mb_mib_s,
        budget.min_large_file_64mb_mib_s,
    )
    .await
}

async fn run_shelf_file_transfer_gate(
    gate_name: &str,
    dir_tag: &str,
    file_name: &str,
    payload: &[u8],
    target_mib_s: u64,
    min_mib_s: u64,
) -> GateCheckResult {
    // `.noindex` keeps macOS Spotlight (`mds_stores`) from indexing 32-64 MiB temp fixtures mid-run.
    let temp_dir = std::env::temp_dir().join(format!(
        "unbezel-perf-{dir_tag}-{}.noindex",
        std::process::id()
    ));
    let win_inbox = temp_dir.join("win-inbox");
    let mac_inbox = temp_dir.join("mac-inbox");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    tokio::fs::create_dir_all(&win_inbox)
        .await
        .expect("mkdir win inbox");
    tokio::fs::create_dir_all(&mac_inbox)
        .await
        .expect("mkdir mac inbox");

    let expected_hash = blake3::hash(payload).to_hex().to_string();
    let expected_bytes = payload.len() as u64;
    let src_path = temp_dir.join(file_name);
    tokio::fs::write(&src_path, payload)
        .await
        .expect("write bulk transfer fixture");
    let warmup_slice = &payload[..payload.len().min(BULK_WARMUP_BYTES)];
    let warmup_hash = blake3::hash(warmup_slice).to_hex().to_string();
    let warmup_bytes = warmup_slice.len() as u64;
    let warmup_path = temp_dir.join(format!("warmup_{file_name}"));
    tokio::fs::write(&warmup_path, warmup_slice)
        .await
        .expect("write bulk transfer warmup fixture");

    let win_dev = perf_device("w2-bulk-win", Platform::Windows);
    let mac_dev = perf_device("w2-bulk-mac", Platform::MacOs);
    let win_node = bind_loopback_node(&win_dev);
    let win_addr = win_node.local_addr().expect("win addr");
    let mac_node = bind_loopback_node(&mac_dev);

    let (win_session, mac_session) = connect_pair(&win_node, win_addr, &mac_node).await;

    let (_win_mock, win_bundle) = MockPlatform::create();
    let (_mac_mock, mac_bundle) = MockPlatform::create();
    let mut win_cfg = RuntimeConfig::new(Edge::Right, win_inbox);
    win_cfg.poll_local_clipboard = false;
    let mut mac_cfg = RuntimeConfig::new(Edge::Left, mac_inbox);
    mac_cfg.poll_local_clipboard = false;

    let win_handle =
        LivePeerRuntime::spawn(win_dev, win_session, win_bundle, win_cfg).expect("spawn win");
    let mut mac_handle =
        LivePeerRuntime::spawn(mac_dev, mac_session, mac_bundle, mac_cfg).expect("spawn mac");

    let transfer_outcome = execute_shelf_transfer_series(
        &win_handle,
        &mut mac_handle,
        (&warmup_path, warmup_bytes, &warmup_hash),
        (&src_path, expected_bytes, &expected_hash),
        BULK_TRANSFER_RUNS,
    )
    .await;

    let _ = timeout(Duration::from_secs(1), win_handle.shutdown()).await;
    let _ = timeout(Duration::from_secs(1), mac_handle.shutdown()).await;
    win_node.close("done");
    mac_node.close("done");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;

    let mib_total = (expected_bytes as f64) / (1024.0 * 1024.0);
    let (measured, detail) = format_bulk_transfer_outcome(mib_total, transfer_outcome);

    eval_lower(
        gate_name,
        GateCategory::PayloadM3,
        measured,
        "MiB/s",
        target_mib_s,
        min_mib_s,
        detail,
    )
}

async fn execute_shelf_transfer_series(
    win_handle: &unbezel_runtime::LivePeerHandle,
    mac_handle: &mut unbezel_runtime::LivePeerHandle,
    warmup: (&Path, u64, &str),
    measured: (&Path, u64, &str),
    runs: usize,
) -> Result<Vec<Duration>, String> {
    let mut durations = Vec::with_capacity(runs);
    // Warm up the striped QUIC + disk path with a 16 MiB transfer, then measure `runs` steady-state
    // full transfers back-to-back so QUIC CWND and CPU frequency stay warm.
    for run in 0..=runs {
        let (path, expected_bytes, expected_hash) = if run == 0 { warmup } else { measured };
        let (elapsed, notify_ok, disk_ok) = execute_shelf_transfer(
            win_handle,
            mac_handle,
            path.to_path_buf(),
            expected_bytes,
            expected_hash,
        )
        .await
        .map_err(|reason| format!("run {run}: {reason}"))?;

        if !notify_ok || !disk_ok {
            return Err(format!(
                "run {run} verification failed in {:.1}ms (notify_ok={notify_ok}, disk_ok={disk_ok})",
                elapsed.as_secs_f64() * 1000.0
            ));
        }
        if run != 0 {
            durations.push(elapsed);
        }
    }
    Ok(durations)
}

fn format_bulk_transfer_outcome(
    mib_total: f64,
    outcome: Result<Vec<Duration>, String>,
) -> (u64, String) {
    match outcome {
        Ok(durations) if !durations.is_empty() => {
            let mut sorted = durations.clone();
            sorted.sort_unstable();
            let median_elapsed = sorted[sorted.len() / 2];
            let mib_s = (mib_total / median_elapsed.as_secs_f64().max(1e-9)) as u64;
            let runs_ms = durations
                .iter()
                .map(|d| format!("{:.1}", d.as_secs_f64() * 1000.0))
                .collect::<Vec<_>>()
                .join(",");
            let count = durations.len();
            (
                mib_s,
                format!(
                    "{mib_total:.0} MiB disk->QUIC->disk median={:.1}ms | runs=[{runs_ms}]ms | blake3_verified={count}/{count} disk_verified={count}/{count}",
                    median_elapsed.as_secs_f64() * 1000.0
                ),
            )
        }
        Ok(_) => (
            0,
            format!("{mib_total:.0} MiB transfer produced no samples"),
        ),
        Err(reason) => (0, format!("{mib_total:.0} MiB transfer failed: {reason}")),
    }
}

async fn execute_shelf_transfer(
    win_handle: &unbezel_runtime::LivePeerHandle,
    mac_handle: &mut unbezel_runtime::LivePeerHandle,
    src_path: std::path::PathBuf,
    expected_bytes: u64,
    expected_hash: &str,
) -> Result<(Duration, bool, bool), String> {
    while mac_handle.notifications.try_recv().is_ok() {}

    win_handle
        .send(RuntimeCommand::DropFilesToEdge {
            edge: Edge::Right,
            paths: vec![src_path],
        })
        .map_err(|e| format!("drop file command failed: {e}"))?;

    let parked = timeout(Duration::from_secs(5), async {
        while let Some(n) = mac_handle.notifications.recv().await {
            if let RuntimeNotification::ShelfParked(item) = n {
                return Ok(item);
            }
        }
        Err("mac notification channel closed before ShelfParked".to_owned())
    })
    .await
    .map_err(|_| "timed out waiting for ShelfParked".to_owned())??;

    let expected_payload_id = parked.offer.id;
    let transfer_start = Instant::now();
    mac_handle
        .send(RuntimeCommand::TakeShelfItem {
            payload_id: expected_payload_id,
        })
        .map_err(|e| format!("take shelf command failed: {e}"))?;

    let (saved_path, landed_bytes, received_hash) = timeout(BULK_TRANSFER_TIMEOUT, async {
        while let Some(n) = mac_handle.notifications.recv().await {
            if let RuntimeNotification::ShelfFileReceived {
                payload_id,
                saved_path,
                bytes_transferred,
                blake3_hex,
                ..
            } = n
                && payload_id == expected_payload_id
            {
                return Ok((saved_path, bytes_transferred, blake3_hex));
            }
        }
        Err("mac notification channel closed before ShelfFileReceived".to_owned())
    })
    .await
    .map_err(|_| {
        format!(
            "timed out waiting for ShelfFileReceived after {}s",
            BULK_TRANSFER_TIMEOUT.as_secs()
        )
    })??;

    let elapsed = transfer_start.elapsed();
    let notify_ok = received_hash == expected_hash && landed_bytes == expected_bytes;

    // Independently verify full uncompressed file bytes and BLAKE3 hash on disk after timing ends.
    let saved_for_verify = saved_path.clone();
    let expected_owned = expected_hash.to_owned();
    let disk_ok = tokio::task::spawn_blocking(move || {
        verify_file_blake3(&saved_for_verify, expected_bytes, &expected_owned)
    })
    .await
    .unwrap_or(false);

    // Clean up landed file between back-to-back runs so temp inbox paths stay fresh.
    let _ = tokio::fs::remove_file(&saved_path).await;

    Ok((elapsed, notify_ok, disk_ok))
}

fn verify_file_blake3(path: &Path, expected_bytes: u64, expected_hash: &str) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if meta.len() != expected_bytes {
        return false;
    }
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    total == expected_bytes && hasher.finalize().to_hex().as_str() == expected_hash
}

fn generate_compressible_jsonl(total_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(total_bytes);
    let levels = ["INFO", "DEBUG", "INFO", "WARN"];
    let events = [
        "pointer_sync",
        "clipboard_offer",
        "heartbeat_ack",
        "shelf_transfer",
    ];
    let mut seq = 0u64;
    let mut scratch = Vec::with_capacity(256);

    while out.len() < total_bytes {
        let level = levels[(seq as usize) % levels.len()];
        let event = events[(seq as usize) % events.len()];
        scratch.clear();
        let _ = writeln!(
            scratch,
            "{{\"ts\":\"2026-12-19T09:{:02}:{:02}.{:03}Z\",\"level\":\"{level}\",\"service\":\"unbezel-runtime\",\"peer\":\"mac-studio-01\",\"req_id\":{seq},\"event\":\"{event}\",\"latency_us\":{},\"bytes\":{},\"status\":\"ok\",\"msg\":\"dispatched cross-device frame cleanly\"}}",
            (seq / 60) % 60,
            seq % 60,
            (seq * 17) % 1_000,
            50 + (seq * 31) % 450,
            128 + (seq % 16) * 64,
        );
        let remaining = total_bytes - out.len();
        let take = scratch.len().min(remaining);
        out.extend_from_slice(&scratch[..take]);
        seq += 1;
    }
    out
}

fn generate_incompressible_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = Xorshift64Star::new(seed);
    let mut out = vec![0u8; len];
    let (chunks, rem) = out.as_chunks_mut::<8>();
    for chunk in chunks {
        *chunk = rng.next_u64().to_le_bytes();
    }
    if !rem.is_empty() {
        let tail = rng.next_u64().to_le_bytes();
        rem.copy_from_slice(&tail[..rem.len()]);
    }
    out
}

#[derive(Debug, Clone)]
struct Xorshift64Star {
    state: u64,
}

impl Xorshift64Star {
    const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    const fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

// ---------------------------------------------------------------------------
// Gate 4: stability.chaos_loss_reorder_anomalies
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ChaosStats {
    forwarded: AtomicU64,
    dropped: AtomicU64,
    reordered: AtomicU64,
}

impl ChaosStats {
    fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.forwarded.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
            self.reordered.load(Ordering::Relaxed),
        )
    }
}

#[derive(Debug)]
struct ScheduledPacket {
    deadline: time::Instant,
    seq: u64,
    payload: Vec<u8>,
    target: SocketAddr,
}

impl PartialEq for ScheduledPacket {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.seq == other.seq
    }
}

impl Eq for ScheduledPacket {}

impl PartialOrd for ScheduledPacket {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledPacket {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deadline
            .cmp(&other.deadline)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct UdpChaosProxy {
    addr: SocketAddr,
    stats: Arc<ChaosStats>,
    tasks: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
}

impl UdpChaosProxy {
    async fn start(upstream_target: SocketAddr, seed: u64) -> Self {
        let front = Arc::new(
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind chaos proxy front socket"),
        );
        let addr = front.local_addr().expect("chaos proxy local addr");
        let stats = Arc::new(ChaosStats::default());
        let tasks: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let front_task = tokio::spawn(run_chaos_front(
            Arc::clone(&front),
            upstream_target,
            seed,
            Arc::clone(&stats),
            Arc::clone(&tasks),
        ));
        if let Ok(mut guard) = tasks.lock() {
            guard.push(front_task);
        }

        Self { addr, stats, tasks }
    }

    const fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn stats_snapshot(&self) -> (u64, u64, u64) {
        self.stats.snapshot()
    }

    fn shutdown(self) {
        if let Ok(mut guard) = self.tasks.lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }
}

async fn run_chaos_front(
    front: Arc<UdpSocket>,
    upstream_target: SocketAddr,
    seed: u64,
    stats: Arc<ChaosStats>,
    tasks: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
) {
    let mut flows: HashMap<SocketAddr, mpsc::UnboundedSender<(Vec<u8>, SocketAddr)>> =
        HashMap::new();
    let mut buf = vec![0u8; CHAOS_UDP_BUF_BYTES];
    let mut flow_idx = 0u64;

    while let Ok((n, client_addr)) = front.recv_from(&mut buf).await {
        let tx = if let Some(existing) = flows.get(&client_addr) {
            existing.clone()
        } else {
            flow_idx += 1;
            let Ok(upstream_sock) =
                UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await
            else {
                continue;
            };
            let upstream = Arc::new(upstream_sock);

            let (c2s_tx, c2s_rx) = mpsc::unbounded_channel();
            let (s2c_tx, s2c_rx) = mpsc::unbounded_channel();

            let c2s_seed = seed ^ flow_idx.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let s2c_seed = seed ^ flow_idx.wrapping_mul(0xBF58_476D_1CE4_E5B9);

            let h_c2s = tokio::spawn(run_chaos_scheduler(
                Arc::clone(&upstream),
                c2s_rx,
                c2s_seed,
                Arc::clone(&stats),
            ));
            let h_s2c = tokio::spawn(run_chaos_scheduler(
                Arc::clone(&front),
                s2c_rx,
                s2c_seed,
                Arc::clone(&stats),
            ));
            let h_rev = tokio::spawn(async move {
                let mut rbuf = vec![0u8; CHAOS_UDP_BUF_BYTES];
                while let Ok((rn, _)) = upstream.recv_from(&mut rbuf).await {
                    if s2c_tx.send((rbuf[..rn].to_vec(), client_addr)).is_err() {
                        break;
                    }
                }
            });

            if let Ok(mut guard) = tasks.lock() {
                guard.push(h_c2s);
                guard.push(h_s2c);
                guard.push(h_rev);
            }

            flows.insert(client_addr, c2s_tx.clone());
            c2s_tx
        };

        let _ = tx.send((buf[..n].to_vec(), upstream_target));
    }
}

async fn run_chaos_scheduler(
    sock: Arc<UdpSocket>,
    mut rx: mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>,
    seed: u64,
    stats: Arc<ChaosStats>,
) {
    let mut rng = Xorshift64Star::new(seed);
    let mut heap: BinaryHeap<Reverse<ScheduledPacket>> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut last_normal_deadline: Option<time::Instant> = None;

    loop {
        if let Some(Reverse(next)) = heap.peek() {
            let wake_at = next.deadline;
            tokio::select! {
                biased;
                () = time::sleep_until(wake_at) => {
                    flush_due_packets(&sock, &mut heap, &stats).await;
                }
                maybe_pkt = rx.recv() => {
                    let Some((payload, target)) = maybe_pkt else {
                        break;
                    };
                    enqueue_chaos_packet(
                        &mut rng,
                        &mut heap,
                        &mut seq,
                        &mut last_normal_deadline,
                        payload,
                        target,
                        &stats,
                    );
                }
            }
        } else {
            let Some((payload, target)) = rx.recv().await else {
                break;
            };
            enqueue_chaos_packet(
                &mut rng,
                &mut heap,
                &mut seq,
                &mut last_normal_deadline,
                payload,
                target,
                &stats,
            );
        }
    }
}

fn enqueue_chaos_packet(
    rng: &mut Xorshift64Star,
    heap: &mut BinaryHeap<Reverse<ScheduledPacket>>,
    seq: &mut u64,
    last_normal_deadline: &mut Option<time::Instant>,
    payload: Vec<u8>,
    target: SocketAddr,
    stats: &ChaosStats,
) {
    if rng.next_u64() % 100 < CHAOS_DROP_PCT {
        stats.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let now = time::Instant::now();
    let base_jitter =
        Duration::from_millis(CHAOS_JITTER_MIN_MS + (rng.next_u64() % CHAOS_JITTER_SPAN_MS));
    let max_normal = now + Duration::from_millis(CHAOS_JITTER_MIN_MS + CHAOS_JITTER_SPAN_MS - 1);
    // Preserve FIFO ordering across the 95% non-reordered packets while applying 2-8ms jitter,
    // so reordering rate stays faithfully ~5% rather than degrading bursts into ~50% chaos.
    let normal_deadline = last_normal_deadline
        .map_or(now + base_jitter, |prev| (now + base_jitter).max(prev))
        .min(max_normal);

    let reordered = (rng.next_u64() % 100) < CHAOS_REORDER_PCT;
    let deadline = if reordered {
        stats.reordered.fetch_add(1, Ordering::Relaxed);
        normal_deadline + Duration::from_millis(CHAOS_REORDER_EXTRA_MS)
    } else {
        *last_normal_deadline = Some(normal_deadline);
        normal_deadline
    };

    *seq += 1;
    heap.push(Reverse(ScheduledPacket {
        deadline,
        seq: *seq,
        payload,
        target,
    }));
}

async fn flush_due_packets(
    sock: &UdpSocket,
    heap: &mut BinaryHeap<Reverse<ScheduledPacket>>,
    stats: &ChaosStats,
) {
    let now = time::Instant::now();
    while let Some(Reverse(top)) = heap.peek() {
        if top.deadline > now {
            break;
        }
        if let Some(Reverse(pkt)) = heap.pop() {
            let _ = sock.send_to(&pkt.payload, pkt.target).await;
            stats.forwarded.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct ChaosRunSummary {
    stale_warp_anomalies: u64,
    stuck_input_anomalies: u64,
    file_anomalies: u64,
    conn_anomalies: u64,
    detail_note: String,
}

impl ChaosRunSummary {
    const fn total(&self) -> u64 {
        self.stale_warp_anomalies
            + self.stuck_input_anomalies
            + self.file_anomalies
            + self.conn_anomalies
    }
}

async fn measure_chaos_loss_reorder(budget: &M0Budget) -> GateCheckResult {
    let temp_dir =
        std::env::temp_dir().join(format!("unbezel-perf-w2-chaos-{}", std::process::id()));
    let inbox_a = temp_dir.join("inbox-a");
    let inbox_b = temp_dir.join("inbox-b");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    tokio::fs::create_dir_all(&inbox_a)
        .await
        .expect("mkdir chaos inbox a");
    tokio::fs::create_dir_all(&inbox_b)
        .await
        .expect("mkdir chaos inbox b");

    let file_bytes = generate_incompressible_bytes(CHAOS_FILE_BYTES, 0xCA05_4D1B_0000_0042);
    let expected_hash = blake3::hash(&file_bytes).to_hex().to_string();
    let src_path = temp_dir.join("chaos_4mb.bin");
    tokio::fs::write(&src_path, &file_bytes)
        .await
        .expect("write chaos 4 MiB fixture");

    let dev_a = perf_device("chaos-a", Platform::Windows);
    let dev_b = perf_device("chaos-b", Platform::MacOs);
    let node_a = bind_loopback_node(&dev_a);
    let node_b = bind_loopback_node(&dev_b);
    let addr_b = node_b.local_addr().expect("node b addr");

    let proxy = UdpChaosProxy::start(addr_b, 0xCA05_2026_1219_0001).await;
    let (mock_a, hub_a) = spawn_mock_hub(&dev_a, &inbox_a);
    let (mock_b, mut hub_b) = spawn_mock_hub(&dev_b, &inbox_b);

    let run_res = timeout(
        CHAOS_TIMEOUT,
        run_chaos_workload(
            &node_a,
            &node_b,
            proxy.addr(),
            &dev_a,
            &dev_b,
            &mock_a,
            &mock_b,
            &hub_a,
            &mut hub_b,
            src_path,
            &expected_hash,
        ),
    )
    .await;

    let (fwd, dropped, reordered) = proxy.stats_snapshot();
    proxy.shutdown();
    node_a.close("done");
    node_b.close("done");
    let _ = timeout(Duration::from_millis(500), hub_a.shutdown()).await;
    let _ = timeout(Duration::from_millis(500), hub_b.shutdown()).await;
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;

    let (anomalies, detail) = match run_res {
        Ok(Ok(s)) => (
            s.total(),
            format!(
                "stale_warp={} stuck_inputs={} file_err={} conn_err={} ({}) | proxy(fwd={fwd} drop={dropped} reorder={reordered})",
                s.stale_warp_anomalies,
                s.stuck_input_anomalies,
                s.file_anomalies,
                s.conn_anomalies,
                s.detail_note
            ),
        ),
        Ok(Err(e)) => (
            1,
            format!(
                "chaos setup/execution error: {e} | proxy(fwd={fwd} drop={dropped} reorder={reordered})"
            ),
        ),
        Err(_) => (
            1,
            format!(
                "chaos gate timed out after {}s | proxy(fwd={fwd} drop={dropped} reorder={reordered})",
                CHAOS_TIMEOUT.as_secs()
            ),
        ),
    };

    eval_upper(
        "stability.chaos_loss_reorder_anomalies",
        GateCategory::Stability,
        anomalies,
        "err",
        budget.target_chaos_loss_reorder_anomalies,
        budget.max_chaos_loss_reorder_anomalies,
        detail,
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_chaos_workload(
    node_a: &QuicNode,
    node_b: &QuicNode,
    proxy_addr: SocketAddr,
    dev_a: &DeviceInfo,
    dev_b: &DeviceInfo,
    mock_a: &MockPlatform,
    mock_b: &MockPlatform,
    hub_a: &DeskHubHandle,
    hub_b: &mut DeskHubHandle,
    src_path: std::path::PathBuf,
    expected_hash: &str,
) -> Result<ChaosRunSummary, String> {
    let (accepted, connected) = tokio::join!(node_b.accept(), node_a.connect(proxy_addr));
    let session_b = accepted
        .map_err(|e| format!("node_b accept failed: {e}"))?
        .ok_or_else(|| "node_b accept returned None".to_owned())?;
    let session_a = connected.map_err(|e| format!("node_a connect via proxy failed: {e}"))?;
    let session_a_warp = session_a.clone();

    add_peer_and_wait(hub_a, session_a, Edge::Right, &dev_b.id).await?;
    add_peer_and_wait(hub_b, session_b, Edge::Left, &dev_a.id).await?;

    hub_a
        .send(HubCommand::FocusDevice {
            target: dev_b.id.clone(),
        })
        .map_err(|e| format!("focus peer b failed: {e}"))?;
    let _ = hub_a.client().local_state().await;
    let _ = hub_a.client().remote_state(dev_b.id.clone()).await;

    // 1. Kick off concurrent 4 MiB ShelfFile transfer across the chaos proxy.
    hub_a
        .send(HubCommand::DropFilesToEdge {
            edge: Edge::Right,
            paths: vec![src_path],
        })
        .map_err(|e| format!("drop chaos file failed: {e}"))?;

    let parked_id = wait_for_hub_shelf_parked(hub_b, Duration::from_secs(3)).await?;
    hub_b
        .send(HubCommand::TakeShelfItem {
            payload_id: parked_id,
            from: Some(dev_a.id.clone()),
        })
        .map_err(|e| format!("take chaos shelf item failed: {e}"))?;

    // 2. Establish baseline PointerWarp(seq=50) while 4 MiB file streams concurrently.
    let warp_50_applied = establish_warp_seq50(&session_a_warp, mock_b).await;

    // 3. Emit 150 real PointerDelta datagrams + stale PointerWarp(seq=20) + 30 key/modifier down/up + mouse button.
    let (keys_flowed, saw_stale_jump) =
        emit_chaos_input_burst(mock_a, mock_b, &session_a_warp).await;

    // 4. Wait for 4 MiB ShelfFile completion and verify BLAKE3 on notification & disk.
    let file_ok =
        wait_and_verify_chaos_file(hub_b, parked_id, CHAOS_FILE_BYTES as u64, expected_hash).await;

    // 5. Verify both connections stayed alive and bidirectional RPC drains reliable control queue.
    let client_a = hub_a.client();
    let client_b = hub_b.client();
    let (rpc_ab, rpc_ba) = tokio::join!(
        client_a.remote_state(dev_b.id.clone()),
        client_b.remote_state(dev_a.id.clone()),
    );
    let peers_a_ok = hub_a
        .client()
        .list_peers()
        .await
        .is_ok_and(|p| p.iter().any(|x| x.device.id == dev_b.id && x.connected));
    let peers_b_ok = hub_b
        .client()
        .list_peers()
        .await
        .is_ok_and(|p| p.iter().any(|x| x.device.id == dev_a.id && x.connected));
    let conn_alive = rpc_ab.is_ok() && rpc_ba.is_ok() && peers_a_ok && peers_b_ok;

    // Give the platform-event bridge a brief window to finish delivering the final release frames.
    let _ = wait_until(Duration::from_millis(800), || {
        mock_b.held_keys().is_empty() && InputInjector::held_buttons(mock_b).is_empty()
    })
    .await;

    let final_cursor = mock_b.cursor_position();
    // 150 PointerDelta(dx=1.0, dy=0.5) from (800, 600) with ~3% drop lands near (~945, ~672).
    // Stale PointerWarp(seq=20) targets (10, 10); rejecting it keeps cursor cleanly inside expected band.
    let deltas_progressed = final_cursor.0 > 850.0 && final_cursor.1 > 625.0;
    let stale_cursor =
        !(800.0..=1_000.0).contains(&final_cursor.0) || !(600.0..=720.0).contains(&final_cursor.1);
    let stale_warp_anomalies =
        u64::from(!warp_50_applied || saw_stale_jump || stale_cursor || !deltas_progressed);

    let leftover_inputs =
        (mock_b.held_keys().len() + InputInjector::held_buttons(mock_b).len()) as u64;
    let stuck_input_anomalies = leftover_inputs + u64::from(!keys_flowed);

    Ok(ChaosRunSummary {
        stale_warp_anomalies,
        stuck_input_anomalies,
        file_anomalies: u64::from(!file_ok),
        conn_anomalies: u64::from(!conn_alive),
        detail_note: format!(
            "cursor=({:.0},{:.0}) warp50={warp_50_applied} deltas_ok={deltas_progressed} keys_flowed={keys_flowed} file_ok={file_ok} conn={conn_alive}",
            final_cursor.0, final_cursor.1
        ),
    })
}

async fn establish_warp_seq50(session_a: &PeerSession, mock_b: &MockPlatform) -> bool {
    for _ in 0..8 {
        let _ = session_a.send_datagram(&DatagramFrame::PointerWarp {
            seq: 50,
            x_px: 800.0,
            y_px: 600.0,
        });
        if wait_until(Duration::from_millis(60), || {
            let (x, y) = mock_b.cursor_position();
            (x - 800.0).abs() < 2.0 && (y - 600.0).abs() < 2.0
        })
        .await
        {
            return true;
        }
    }
    false
}

async fn emit_chaos_input_burst(
    mock_a: &MockPlatform,
    mock_b: &MockPlatform,
    session_a_warp: &PeerSession,
) -> (bool, bool) {
    // 15 key/modifier pairs = 30 key events ending in clean release.
    let key_sequence: [(KeyCode, KeyState); 30] = [
        (KeyCode::ShiftLeft, KeyState::Down),
        (KeyCode::KeyA, KeyState::Down),
        (KeyCode::KeyA, KeyState::Up),
        (KeyCode::ShiftLeft, KeyState::Up),
        (KeyCode::ControlLeft, KeyState::Down),
        (KeyCode::KeyC, KeyState::Down),
        (KeyCode::KeyC, KeyState::Up),
        (KeyCode::ControlLeft, KeyState::Up),
        (KeyCode::AltLeft, KeyState::Down),
        (KeyCode::KeyV, KeyState::Down),
        (KeyCode::KeyV, KeyState::Up),
        (KeyCode::AltLeft, KeyState::Up),
        (KeyCode::ShiftLeft, KeyState::Down),
        (KeyCode::KeyS, KeyState::Down),
        (KeyCode::KeyS, KeyState::Up),
        (KeyCode::ShiftLeft, KeyState::Up),
        (KeyCode::KeyB, KeyState::Down),
        (KeyCode::KeyB, KeyState::Up),
        (KeyCode::KeyD, KeyState::Down),
        (KeyCode::KeyD, KeyState::Up),
        (KeyCode::KeyE, KeyState::Down),
        (KeyCode::KeyE, KeyState::Up),
        (KeyCode::KeyF, KeyState::Down),
        (KeyCode::KeyF, KeyState::Up),
        (KeyCode::KeyG, KeyState::Down),
        (KeyCode::KeyG, KeyState::Up),
        (KeyCode::KeyH, KeyState::Down),
        (KeyCode::KeyH, KeyState::Up),
        (KeyCode::KeyZ, KeyState::Down),
        (KeyCode::KeyZ, KeyState::Up),
    ];

    // Confirm first key press actually traverses hub_a -> QUIC -> chaos proxy -> hub_b -> mock_b.
    mock_a.emit_event(PlatformEvent::Key {
        code: key_sequence[0].0,
        state: key_sequence[0].1,
        now_ms: 1_000,
    });
    let keys_flowed = wait_until(Duration::from_secs(1), || {
        mock_b.held_keys().contains(&KeyCode::ShiftLeft)
    })
    .await;

    mock_a.emit_event(PlatformEvent::MouseButton {
        button: MouseButton::Left,
        state: ButtonState::Down,
    });

    let mut key_idx = 1usize;
    let mut saw_stale_jump = false;

    for step in 0..150u32 {
        // Send 150 distinct PointerDelta datagrams directly over QUIC Lane-1 so every frame
        // traverses the UDP chaos proxy without local channel coalescing.
        let _ = session_a_warp.send_datagram(&DatagramFrame::PointerDelta {
            seq: 100 + step,
            dx: 1.0,
            dy: 0.5,
        });

        // Inject stale out-of-order PointerWarp(seq=20 < seq=50) multiple times so 3% drop cannot mask a bug.
        if matches!(step, 30 | 60 | 90 | 120) {
            let _ = session_a_warp.send_datagram(&DatagramFrame::PointerWarp {
                seq: 20,
                x_px: 10.0,
                y_px: 10.0,
            });
        }

        if step % 5 == 0 && key_idx < key_sequence.len() {
            let (code, state) = key_sequence[key_idx];
            mock_a.emit_event(PlatformEvent::Key {
                code,
                state,
                now_ms: 1_011 + u64::from(step) * 2,
            });
            key_idx += 1;
        }

        if step % 15 == 14 {
            time::sleep(Duration::from_millis(2)).await;
            let (cx, cy) = mock_b.cursor_position();
            if cx < 400.0 || cy < 300.0 {
                saw_stale_jump = true;
            }
        }
    }

    while key_idx < key_sequence.len() {
        let (code, state) = key_sequence[key_idx];
        mock_a.emit_event(PlatformEvent::Key {
            code,
            state,
            now_ms: 2_000 + key_idx as u64,
        });
        key_idx += 1;
    }

    mock_a.emit_event(PlatformEvent::MouseButton {
        button: MouseButton::Left,
        state: ButtonState::Up,
    });

    (keys_flowed, saw_stale_jump)
}

async fn wait_for_hub_shelf_parked(
    hub: &mut DeskHubHandle,
    limit: Duration,
) -> Result<PayloadId, String> {
    timeout(limit, async {
        while let Some(note) = hub.notifications.recv().await {
            if let HubNotification::ShelfParked(item) = note {
                return Ok(item.offer.id);
            }
        }
        Err("hub notification stream closed before ShelfParked".to_owned())
    })
    .await
    .map_err(|_| "timed out waiting for hub ShelfParked".to_owned())?
}

async fn wait_and_verify_chaos_file(
    hub: &mut DeskHubHandle,
    expected_id: PayloadId,
    expected_bytes: u64,
    expected_hash: &str,
) -> bool {
    let landed = timeout(Duration::from_millis(8_500), async {
        while let Some(note) = hub.notifications.recv().await {
            if let HubNotification::ShelfFileReceived {
                payload_id,
                saved_path,
                bytes_transferred,
                blake3_hex,
                ..
            } = note
                && payload_id == expected_id
            {
                return Some((saved_path, bytes_transferred, blake3_hex));
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    let Some((saved_path, bytes_transferred, blake3_hex)) = landed else {
        return false;
    };
    if bytes_transferred != expected_bytes || blake3_hex != expected_hash {
        return false;
    }

    let expected_owned = expected_hash.to_owned();
    tokio::task::spawn_blocking(move || {
        verify_file_blake3(&saved_path, expected_bytes, &expected_owned)
    })
    .await
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Gate 5: stability.glare_reconnect_convergence_ms
// ---------------------------------------------------------------------------

async fn measure_glare_reconnect_convergence(budget: &M0Budget) -> GateCheckResult {
    let dev_a = perf_device("peer-a", Platform::Windows);
    let dev_b = perf_device("peer-b", Platform::MacOs);
    let node_a = bind_loopback_node(&dev_a);
    let node_b = bind_loopback_node(&dev_b);
    let addr_a = node_a.local_addr().expect("node a addr");
    let addr_b = node_b.local_addr().expect("node b addr");

    let (_mock_a, hub_a) = spawn_mock_hub(&dev_a, &std::env::temp_dir());
    let (_mock_b, hub_b) = spawn_mock_hub(&dev_b, &std::env::temp_dir());

    let mut round_results = Vec::with_capacity(GLARE_ROUNDS as usize);
    let mut failed_rounds = 0u32;
    let mut first_failure: Option<String> = None;

    for round in 0..GLARE_ROUNDS {
        if round > 0 {
            let _ = hub_a.send(HubCommand::RemovePeer {
                device_id: dev_b.id.clone(),
            });
            let _ = hub_b.send(HubCommand::RemovePeer {
                device_id: dev_a.id.clone(),
            });
            wait_for_peer_removed(&hub_a, &dev_b.id, Duration::from_millis(500)).await;
            wait_for_peer_removed(&hub_b, &dev_a.id, Duration::from_millis(500)).await;
        }

        let inbound_first = round % 2 == 1;
        match run_single_glare_round(
            &node_a,
            addr_a,
            &node_b,
            addr_b,
            &hub_a,
            &hub_b,
            &dev_a.id,
            &dev_b.id,
            inbound_first,
        )
        .await
        {
            Ok(ms) => round_results.push(ms),
            Err(reason) => {
                failed_rounds += 1;
                if first_failure.is_none() {
                    first_failure = Some(format!("r{round}: {reason}"));
                }
                round_results.push(GLARE_FAIL_MS);
            }
        }
    }

    node_a.close("done");
    node_b.close("done");
    let _ = timeout(Duration::from_millis(500), hub_a.shutdown()).await;
    let _ = timeout(Duration::from_millis(500), hub_b.shutdown()).await;

    let measured_ms = if failed_rounds > 0 {
        GLARE_FAIL_MS
    } else {
        round_results.iter().copied().max().unwrap_or(GLARE_FAIL_MS)
    };

    let detail = if let Some(err) = first_failure {
        format!("failed={failed_rounds}/{GLARE_ROUNDS} | rounds={round_results:?}ms | {err}")
    } else {
        format!(
            "3/3 simultaneous glare races converged cleanly | rounds={round_results:?}ms (includes 50ms cascade settle + bidirectional GetRemoteState)"
        )
    };

    eval_upper(
        "stability.glare_reconnect_convergence_ms",
        GateCategory::Stability,
        measured_ms,
        "ms",
        budget.target_glare_reconnect_convergence_ms,
        budget.max_glare_reconnect_convergence_ms,
        detail,
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_single_glare_round(
    node_a: &QuicNode,
    addr_a: SocketAddr,
    node_b: &QuicNode,
    addr_b: SocketAddr,
    hub_a: &DeskHubHandle,
    hub_b: &DeskHubHandle,
    id_a: &DeviceId,
    id_b: &DeviceId,
    inbound_first: bool,
) -> Result<u64, String> {
    let round_start = Instant::now();
    timeout(GLARE_ROUND_TIMEOUT, async {
        let ((a_out_res, b_in_res), (b_out_res, a_in_res)) = tokio::join!(
            async { tokio::join!(node_a.connect(addr_b), node_b.accept()) },
            async { tokio::join!(node_b.connect(addr_a), node_a.accept()) },
        );

        let a_out = a_out_res.map_err(|e| format!("a->b connect failed: {e}"))?;
        let b_in = b_in_res
            .map_err(|e| format!("b accept failed: {e}"))?
            .ok_or_else(|| "b accept returned None".to_owned())?;
        let b_out = b_out_res.map_err(|e| format!("b->a connect failed: {e}"))?;
        let a_in = a_in_res
            .map_err(|e| format!("a accept failed: {e}"))?
            .ok_or_else(|| "a accept returned None".to_owned())?;

        // Submit both outbound and inbound sessions on both hubs simultaneously.
        let (a_first, a_second, b_first, b_second) = if inbound_first {
            (a_in, a_out, b_in, b_out)
        } else {
            (a_out, a_in, b_out, b_in)
        };

        hub_a
            .send(HubCommand::AddPeer {
                session: a_first,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .map_err(|e| format!("hub_a first AddPeer failed: {e}"))?;
        hub_b
            .send(HubCommand::AddPeer {
                session: b_first,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .map_err(|e| format!("hub_b first AddPeer failed: {e}"))?;
        hub_a
            .send(HubCommand::AddPeer {
                session: a_second,
                preferred_edge: Some(Edge::Right),
                origin_mm: None,
            })
            .map_err(|e| format!("hub_a second AddPeer failed: {e}"))?;
        hub_b
            .send(HubCommand::AddPeer {
                session: b_second,
                preferred_edge: Some(Edge::Left),
                origin_mm: None,
            })
            .map_err(|e| format!("hub_b second AddPeer failed: {e}"))?;

        // Wait briefly for any mutual-replacement disconnect cascade to play out.
        time::sleep(GLARE_SETTLE_DELAY).await;

        let client_a = hub_a.client();
        let client_b = hub_b.client();
        let (peers_a, peers_b) = tokio::join!(client_a.list_peers(), client_b.list_peers());
        let peers_a = peers_a.map_err(|e| format!("hub_a list_peers failed: {e}"))?;
        let peers_b = peers_b.map_err(|e| format!("hub_b list_peers failed: {e}"))?;

        let a_live = peers_a
            .iter()
            .filter(|p| p.connected && &p.device.id == id_b)
            .count();
        let b_live = peers_b
            .iter()
            .filter(|p| p.connected && &p.device.id == id_a)
            .count();
        if a_live != 1 || b_live != 1 {
            return Err(format!(
                "mutual annihilation left hubs disconnected (peers_a={a_live}, peers_b={b_live})"
            ));
        }

        let (state_b, state_a) = tokio::join!(
            client_a.remote_state(id_b.clone()),
            client_b.remote_state(id_a.clone()),
        );
        state_b.map_err(|e| format!("a->b GetRemoteState failed: {e}"))?;
        state_a.map_err(|e| format!("b->a GetRemoteState failed: {e}"))?;

        Ok(round_start.elapsed().as_millis() as u64)
    })
    .await
    .map_err(|_| format!("glare round timed out after {GLARE_FAIL_MS}ms"))?
}

// ---------------------------------------------------------------------------
// Gate 6: platform.native_capture_ms
// ---------------------------------------------------------------------------

enum CaptureOutcome {
    Ok(Duration, CapturedScreen),
    PermissionDenied(String),
    Failed(String),
    TimedOut,
}

enum CaptureRunError {
    PermissionDenied(String),
    Failed(String),
}

async fn measure_native_capture(budget: &M0Budget) -> GateCheckResult {
    match collect_native_capture_samples().await {
        Ok(mut runs) => {
            runs.sort_by_key(|r| r.0);
            let median = runs[1];
            let detail = format!(
                "median={:.1}ms ({}x{}, {}KiB) | runs=[{:.1},{:.1},{:.1}]ms",
                median.0.as_secs_f64() * 1000.0,
                median.1,
                median.2,
                median.3 / 1024,
                runs[0].0.as_secs_f64() * 1000.0,
                runs[1].0.as_secs_f64() * 1000.0,
                runs[2].0.as_secs_f64() * 1000.0,
            );
            eval_upper(
                "platform.native_capture_ms",
                GateCategory::PlatformM2,
                median.0.as_millis() as u64,
                "ms",
                budget.target_native_capture_ms,
                budget.max_native_capture_ms,
                detail,
            )
        }
        Err(CaptureRunError::PermissionDenied(err)) => skipped_unavailable(
            "platform.native_capture_ms",
            GateCategory::PlatformM2,
            "ms",
            budget.target_native_capture_ms,
            budget.max_native_capture_ms,
            format!("skipped: {err}"),
        ),
        Err(CaptureRunError::Failed(err)) => eval_upper(
            "platform.native_capture_ms",
            GateCategory::PlatformM2,
            NATIVE_CAPTURE_TIMEOUT.as_millis() as u64,
            "ms",
            budget.target_native_capture_ms,
            budget.max_native_capture_ms,
            err,
        ),
    }
}

async fn collect_native_capture_samples()
-> Result<Vec<(Duration, u32, u32, usize)>, CaptureRunError> {
    let capture = unbezel_platform::create_local_screen_capture();

    // 1 warmup run to initialize OS capture handles and verify Screen Recording permission.
    let _ = run_validated_capture(&capture, 1, "warmup").await?;

    let mut runs = Vec::with_capacity(NATIVE_CAPTURE_RUNS);
    for idx in 0..NATIVE_CAPTURE_RUNS {
        let label = format!("run {idx}");
        let (dur, cap) = run_validated_capture(&capture, 2 + idx as u64, &label).await?;
        runs.push((dur, cap.width, cap.height, cap.bytes.len()));
    }
    Ok(runs)
}

async fn run_validated_capture(
    capture: &Arc<dyn unbezel_platform::ScreenCapture>,
    request_id: u64,
    label: &str,
) -> Result<(Duration, CapturedScreen), CaptureRunError> {
    match run_one_native_capture(capture, request_id).await {
        CaptureOutcome::Ok(dur, cap) => {
            if let Some(err) = validate_captured_screen(&cap) {
                Err(CaptureRunError::Failed(format!(
                    "{label} capture invalid: {err}"
                )))
            } else {
                Ok((dur, cap))
            }
        }
        CaptureOutcome::PermissionDenied(err) => Err(CaptureRunError::PermissionDenied(err)),
        CaptureOutcome::Failed(err) => Err(CaptureRunError::Failed(format!(
            "{label} capture error: {err}"
        ))),
        CaptureOutcome::TimedOut => Err(CaptureRunError::Failed(format!(
            "{label} capture timed out after {}ms",
            NATIVE_CAPTURE_TIMEOUT.as_millis()
        ))),
    }
}

async fn run_one_native_capture(
    capture: &Arc<dyn unbezel_platform::ScreenCapture>,
    request_id: u64,
) -> CaptureOutcome {
    let cap = Arc::clone(capture);
    let req = ScreenCaptureRequest {
        request_id,
        region: None,
        max_width: Some(NATIVE_CAPTURE_MAX_WIDTH),
        format: ImageFormat::Png,
    };

    let joined = timeout(
        NATIVE_CAPTURE_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let t0 = Instant::now();
            let res = cap.capture_screen(&req);
            (t0.elapsed(), res)
        }),
    )
    .await;

    match joined {
        Ok(Ok((dur, Ok(screen)))) => CaptureOutcome::Ok(dur, screen),
        Ok(Ok((_, Err(err @ PlatformError::PermissionDenied(_))))) => {
            CaptureOutcome::PermissionDenied(err.to_string())
        }
        Ok(Ok((_, Err(err)))) => CaptureOutcome::Failed(err.to_string()),
        Ok(Err(join_err)) => CaptureOutcome::Failed(format!("capture task panicked: {join_err}")),
        Err(_) => CaptureOutcome::TimedOut,
    }
}

fn validate_captured_screen(cap: &CapturedScreen) -> Option<String> {
    if cap.bytes.is_empty() {
        return Some("returned empty image bytes".to_owned());
    }
    if cap.width == 0 || cap.height == 0 {
        return Some(format!("invalid dimensions {}x{}", cap.width, cap.height));
    }
    if cap.width > NATIVE_CAPTURE_MAX_WIDTH {
        return Some(format!(
            "width {} exceeds max_width {NATIVE_CAPTURE_MAX_WIDTH}",
            cap.width
        ));
    }
    if !cap.bytes.starts_with(PNG_MAGIC) {
        return Some("payload does not start with valid PNG signature".to_owned());
    }
    None
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn bind_loopback_node(dev: &DeviceInfo) -> QuicNode {
    bind_node_with_id(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        dev,
        NodeIdentity::generate(&dev.name).expect("generate identity"),
    )
}

fn bind_node_with_id(addr: SocketAddr, dev: &DeviceInfo, id: NodeIdentity) -> QuicNode {
    QuicNode::bind(
        addr,
        dev.clone(),
        id,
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

async fn add_peer_and_wait(
    hub: &DeskHubHandle,
    session: PeerSession,
    edge: Edge,
    peer_id: &DeviceId,
) -> Result<(), String> {
    hub.send(HubCommand::AddPeer {
        session,
        preferred_edge: Some(edge),
        origin_mm: None,
    })
    .map_err(|e| format!("add peer failed: {e}"))?;

    let deadline = time::Instant::now() + Duration::from_secs(3);
    while time::Instant::now() < deadline {
        if let Ok(peers) = hub.client().list_peers().await
            && peers.iter().any(|p| &p.device.id == peer_id)
        {
            return Ok(());
        }
        time::sleep(Duration::from_millis(5)).await;
    }
    Err(format!("timed out waiting for peer `{peer_id}` in hub"))
}

async fn wait_for_peer_removed(hub: &DeskHubHandle, peer_id: &DeviceId, limit: Duration) {
    let deadline = time::Instant::now() + limit;
    while time::Instant::now() < deadline {
        if let Ok(peers) = hub.client().list_peers().await
            && !peers.iter().any(|p| &p.device.id == peer_id)
        {
            return;
        }
        time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_until(limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = time::Instant::now() + limit;
    while time::Instant::now() < deadline {
        if pred() {
            return true;
        }
        time::sleep(Duration::from_millis(2)).await;
    }
    pred()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompressible_generator_produces_exact_high_entropy_bytes() {
        let a = generate_incompressible_bytes(65_539, 0xD1B5_4A32_D192_ED03);
        let b = generate_incompressible_bytes(65_539, 0xD1B5_4A32_D192_ED03);
        assert_eq!(a.len(), 65_539);
        assert_eq!(a, b, "PRNG fixture must be 100% deterministic");

        // All 256 byte values must appear roughly uniformly (~256 times each in 64 KiB).
        let mut hist = [0u32; 256];
        for &byte in &a {
            hist[usize::from(byte)] += 1;
        }
        assert!(
            hist.iter().all(|&c| c > 150 && c < 370),
            "expected uniform high-entropy byte distribution"
        );
    }

    #[test]
    fn compressible_jsonl_generator_has_exact_size_and_valid_json_lines() {
        let data = generate_compressible_jsonl(64 * 1024);
        assert_eq!(data.len(), 64 * 1024);
        let text = std::str::from_utf8(&data).expect("valid utf8 jsonl");
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() > 200);
        // All complete lines before the final truncated line must parse as valid JSON.
        for line in &lines[..lines.len() - 1] {
            let v: serde_json::Value = serde_json::from_str(line).expect("valid json log line");
            assert_eq!(v["service"], "unbezel-runtime");
        }
    }

    #[tokio::test]
    async fn udp_chaos_proxy_deterministically_drops_and_reorders_packets() {
        let server = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind server");
        let srv_addr = server.local_addr().expect("srv addr");
        let proxy = UdpChaosProxy::start(srv_addr, 0xCA05_1234_5678_9ABC).await;

        let client = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind client");

        let recv_task = tokio::spawn(async move {
            let mut seqs = Vec::new();
            let mut buf = [0u8; 64];
            let deadline = time::Instant::now() + Duration::from_millis(600);
            while let Ok(Ok((n, _))) = timeout(
                deadline.saturating_duration_since(time::Instant::now()),
                server.recv_from(&mut buf),
            )
            .await
            {
                if n >= 4 {
                    seqs.push(u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]));
                }
            }
            seqs
        });

        for i in 0..300u32 {
            let _ = client.send_to(&i.to_be_bytes(), proxy.addr()).await;
            if i % 10 == 9 {
                time::sleep(Duration::from_millis(1)).await;
            }
        }

        let received = recv_task.await.expect("recv task");
        let (fwd, dropped, reordered) = proxy.stats_snapshot();
        proxy.shutdown();

        assert!(fwd >= 250, "expected most packets forwarded, got {fwd}");
        assert!(
            dropped > 0,
            "expected deterministic ~3% packet drops, got 0"
        );
        assert!(
            reordered > 0,
            "expected deterministic ~5% packet reorders, got 0"
        );
        let inversions = received.windows(2).filter(|w| w[0] > w[1]).count();
        assert!(
            inversions > 0,
            "expected actual out-of-order UDP delivery, got 0 inversions"
        );
    }

    #[test]
    fn bulk_transfer_outcome_selects_median_steady_state_throughput() {
        let durations = vec![
            Duration::from_millis(40),
            Duration::from_millis(20),
            Duration::from_millis(30),
        ];
        let (mib_s, detail) = format_bulk_transfer_outcome(32.0, Ok(durations));
        assert_eq!(mib_s, 1_066);
        assert!(
            detail.contains("median=30.0ms"),
            "unexpected detail: {detail}"
        );
        assert!(
            detail.contains("runs=[40.0,20.0,30.0]ms"),
            "unexpected detail: {detail}"
        );
        assert!(
            detail.contains("blake3_verified=3/3 disk_verified=3/3"),
            "unexpected detail: {detail}"
        );

        let (err_mib_s, err_detail) =
            format_bulk_transfer_outcome(64.0, Err("run 1: timeout".to_owned()));
        assert_eq!(err_mib_s, 0);
        assert!(err_detail.contains("run 1: timeout"));
    }
}
