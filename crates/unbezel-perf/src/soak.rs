//! Automated soak & resource-leak gate (`unbezel-perf soak`).
//!
//! Supports three modes:
//! - `micro` (default): in-memory steady-state churn across `DeskEngine`, Relay `DynamicRouter`,
//!   USP `HybridEncoder` + `Compositor`, and `MobileUiStore`.
//! - `runtime`: real async Tokio + loopback mTLS QUIC `DeskHubRuntime` peer connect/input/disconnect
//!   churn plus real OS UDP socket `DynamicWorker` spawn/forward/shutdown cycles to catch genuine
//!   FD, socket, OS-thread, Tokio-task, and RSS leaks.
//! - `all`: executes both `micro` and `runtime` phases and enforces all resource ceilings.

use std::{
    hint::black_box,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use unbezel_core::{
    Alignment, CrossingMode, DeskEngine, EngineConfig, EngineInput, PlacedDevice, SpaceLayout,
    WorkspaceMode,
};
use unbezel_mobile::{MobileUiConfig, MobileUiStore};
use unbezel_platform::MockPlatform;
use unbezel_proto::{
    DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge,
    KeyCode, KeyState, Platform,
};
use unbezel_relay::{DynamicConfig, DynamicGrant, DynamicPeer, DynamicRouter, DynamicWorker};
use unbezel_relay_proto::{Circuit, MAX_PACKET, Ticket};
use unbezel_runtime::{DeskHubRuntime, HubCommand, HubConfig, split_platform_bundle};
use unbezel_stream_hybrid::{
    HybridConfig, HybridEncoder, apply_frame_plan,
    compositor::Compositor,
    tile::{FrameView, PixelFormat},
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

/// Workload mode for [`run_soak_gate`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoakMode {
    #[default]
    Micro,
    Runtime,
    All,
}

impl SoakMode {
    /// Parses CLI mode string (`micro`, `runtime`, `all`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "micro" => Some(Self::Micro),
            "runtime" => Some(Self::Runtime),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// Stable human-readable label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Micro => "micro",
            Self::Runtime => "runtime",
            Self::All => "all",
        }
    }
}

/// Configuration for [`run_soak_gate`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct SoakConfig {
    pub mode: SoakMode,
    pub duration_secs: u64,
    pub max_rss_growth_kib: u64,
    pub max_fd_growth: u64,
    pub max_thread_growth: u64,
}

impl Default for SoakConfig {
    fn default() -> Self {
        Self {
            mode: SoakMode::Micro,
            duration_secs: 30,
            max_rss_growth_kib: 32 * 1024, // <= 32 MiB steady-state RSS growth
            max_fd_growth: 8,
            max_thread_growth: 8,
        }
    }
}

/// Resource-stability verdict returned by [`run_soak_gate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SoakReport {
    pub mode: SoakMode,
    pub passed: bool,
    pub duration_ms: u64,
    pub iterations: u64,
    pub baseline_rss_kib: Option<u64>,
    pub final_rss_kib: Option<u64>,
    pub rss_growth_kib: Option<i64>,
    pub baseline_fds: Option<u64>,
    pub final_fds: Option<u64>,
    pub fd_growth: Option<i64>,
    pub baseline_threads: Option<u64>,
    pub final_threads: Option<u64>,
    pub thread_growth: Option<i64>,
    pub detail: String,
}

impl Default for SoakReport {
    fn default() -> Self {
        Self {
            mode: SoakMode::Micro,
            passed: false,
            duration_ms: 0,
            iterations: 0,
            baseline_rss_kib: None,
            final_rss_kib: None,
            rss_growth_kib: None,
            baseline_fds: None,
            final_fds: None,
            fd_growth: None,
            baseline_threads: None,
            final_threads: None,
            thread_growth: None,
            detail: String::new(),
        }
    }
}

/// Reads current process resident set size (KiB) without `unsafe` FFI.
pub fn sample_rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return Some(kib);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        std::str::from_utf8(&out.stdout).ok()?.trim().parse::<u64>().ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Reads current process open file descriptor count on Linux/macOS without `unsafe` FFI.
pub fn sample_open_fds() -> Option<u64> {
    #[cfg(target_os = "linux")]
    let dir = "/proc/self/fd";
    #[cfg(target_os = "macos")]
    let dir = "/dev/fd";
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return None;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let entries = std::fs::read_dir(dir).ok()?;
        Some(entries.count() as u64)
    }
}

/// Reads current live OS thread count for this process on Linux/macOS without `unsafe` FFI.
pub fn sample_thread_count() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Threads:") {
                return rest.split_whitespace().next()?.parse::<u64>().ok();
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("ps")
            .args(["-M", "-p", &pid])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = std::str::from_utf8(&out.stdout).ok()?;
        let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
        lines.checked_sub(1).map(|n| n as u64)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

fn make_device(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        id,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_one_soak_cycle(
    iter: u64,
    engine: &mut DeskEngine,
    dyn_router: &mut DynamicRouter,
    encoder: &mut HybridEncoder,
    compositor: &mut Compositor,
    frame_a: &[u8],
    frame_b: &[u8],
    mobile_store: &mut MobileUiStore,
    start_instant: Instant,
) {
    let now_ms = iter.saturating_mul(20);

    // 1. DeskEngine roaming, modifier translation, mode switch & disconnect recovery.
    let mac = DeviceId::new("soak-mac");
    let _ = engine.handle(EngineInput::PeerConnected {
        device: mac.clone(),
        now_ms,
    });
    let _ = engine.handle(EngineInput::SetWorkspaceMode(if iter.is_multiple_of(2) {
        WorkspaceMode::Desk
    } else {
        WorkspaceMode::Portable
    }));
    let _ = engine.handle(EngineInput::SetPeerCrossingMode {
        device: mac.clone(),
        mode: if iter.is_multiple_of(3) {
            CrossingMode::SlideScreen
        } else {
            CrossingMode::Physical
        },
    });
    let _ = engine.handle(EngineInput::FocusDevice {
        target: mac.clone(),
        now_ms: now_ms + 1,
    });
    let _ = engine.handle(EngineInput::LocalKey {
        code: KeyCode::ControlLeft,
        state: KeyState::Down,
        now_ms: now_ms + 2,
    });
    let _ = engine.handle(EngineInput::LocalKey {
        code: KeyCode::KeyC,
        state: KeyState::Down,
        now_ms: now_ms + 3,
    });
    let _ = engine.handle(EngineInput::PeerDisconnected {
        device: mac,
        now_ms: now_ms + 4,
    });

    // 2. Relay DynamicRouter circuit install -> forward -> revoke churn.
    let now_ns = dyn_router.now_ns(start_instant) + iter.saturating_mul(1_000_000);
    let circuit_id = (iter % 64) + 1;
    let peer_a = SocketAddr::from((Ipv4Addr::LOCALHOST, 40_000 + (circuit_id as u16) * 2));
    let peer_b = SocketAddr::from((Ipv4Addr::LOCALHOST, 40_001 + (circuit_id as u16) * 2));
    let secret_a = [((circuit_id as u8).wrapping_add(1)); 32];
    let secret_b = [((circuit_id as u8).wrapping_add(2)); 32];
    let _ = dyn_router.install_grant(
        &DynamicGrant {
            id: circuit_id,
            generation: 1,
            account: 1,
            ttl_secs: 30,
            peers: [
                DynamicPeer {
                    fingerprint: [1; 32],
                    secret: secret_a,
                    prebound: Some(peer_a),
                },
                DynamicPeer {
                    fingerprint: [2; 32],
                    secret: secret_b,
                    prebound: Some(peer_b),
                },
            ],
            quota: None,
        },
        now_ns,
    );
    let ticket = Ticket::new(
        Circuit {
            id: circuit_id,
            generation: 1,
        },
        &secret_a,
    );
    let mut pkt_buf = [0u8; MAX_PACKET];
    if let Some(pkt) = ticket.encode(iter + 1, b"soak-relay-payload", &mut pkt_buf)
        && let Some(fwd) = dyn_router.prepare_forward_ns(now_ns, peer_a, pkt)
    {
        black_box(fwd.payload.len());
    }
    let _ = dyn_router.revoke_circuit(circuit_id);

    // 3. USP HybridEncoder + Compositor alternating frames.
    let pixels = if iter.is_multiple_of(2) {
        frame_a
    } else {
        frame_b
    };
    let view = FrameView::new(pixels, 320, 180, PixelFormat::Rgba8).expect("frame view");
    if let Ok(plan) = encoder.encode_frame(view, &[]) {
        compositor.begin_frame();
        let _ = apply_frame_plan(compositor, plan);
        compositor.commit_frame();
    }

    // 4. MobileUiStore incremental projection & JSON serialization.
    mobile_store.apply_runtime_event(&json!({
        "type": "usp_stream_stats",
        "active": true,
        "session_id": 1,
        "width": 1920,
        "height": 1080,
        "fps": 60.0,
        "rtt_ms": 8.5,
        "bitrate_kbps": 6000 + (iter % 200),
        "transport": "udp",
        "codec": "HEVC"
    }));
    let snap = mobile_store.next_snapshot();
    black_box(serde_json::to_vec(&snap).expect("encode soak snapshot").len());
}

/// Executes the steady-state soak & leak gate for `config.mode` and `config.duration_secs`.
pub fn run_soak_gate(config: SoakConfig) -> SoakReport {
    match config.mode {
        SoakMode::Micro => run_micro_soak(config),
        SoakMode::Runtime => run_runtime_io_soak(config),
        SoakMode::All => {
            let half = (config.duration_secs / 2).max(1);
            let micro = run_micro_soak(SoakConfig {
                mode: SoakMode::Micro,
                duration_secs: half,
                ..config
            });
            let runtime = run_runtime_io_soak(SoakConfig {
                mode: SoakMode::Runtime,
                duration_secs: config.duration_secs.saturating_sub(half).max(1),
                ..config
            });
            let passed = micro.passed && runtime.passed;
            let rss_growth_kib = match (micro.rss_growth_kib, runtime.rss_growth_kib) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let fd_growth = match (micro.fd_growth, runtime.fd_growth) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let thread_growth = match (micro.thread_growth, runtime.thread_growth) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            SoakReport {
                mode: SoakMode::All,
                passed,
                duration_ms: micro.duration_ms.saturating_add(runtime.duration_ms),
                iterations: micro.iterations.saturating_add(runtime.iterations),
                baseline_rss_kib: micro.baseline_rss_kib.or(runtime.baseline_rss_kib),
                final_rss_kib: runtime.final_rss_kib.or(micro.final_rss_kib),
                rss_growth_kib,
                baseline_fds: micro.baseline_fds.or(runtime.baseline_fds),
                final_fds: runtime.final_fds.or(micro.final_fds),
                fd_growth,
                baseline_threads: micro.baseline_threads.or(runtime.baseline_threads),
                final_threads: runtime.final_threads.or(micro.final_threads),
                thread_growth,
                detail: format!("micro=[{}] | runtime=[{}]", micro.detail, runtime.detail),
            }
        }
    }
}

fn run_micro_soak(config: SoakConfig) -> SoakReport {
    let mut layout = SpaceLayout::new();
    layout
        .add_device(PlacedDevice::new(
            make_device("soak-win", Platform::Windows),
            0.0,
            0.0,
        ))
        .expect("add local");
    let mut engine =
        DeskEngine::new(DeviceId::new("soak-win"), layout, EngineConfig::default()).expect("engine");
    engine
        .place_or_move_peer_relative(
            make_device("soak-mac", Platform::MacOs),
            Edge::Right,
            Alignment::Center,
            0,
        )
        .expect("place peer");

    let start_instant = Instant::now();
    let mut dyn_router =
        DynamicRouter::new(DynamicConfig::default(), start_instant).expect("dyn router");
    let mut encoder = HybridEncoder::new(320, 180, PixelFormat::Rgba8, HybridConfig::default())
        .expect("hybrid encoder");
    let mut compositor = Compositor::new(320, 180, PixelFormat::Rgba8).expect("compositor");
    let mut frame_a = vec![0x20u8; 320 * 180 * 4];
    let mut frame_b = vec![0x20u8; 320 * 180 * 4];
    for (idx, px) in frame_a.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = (idx % 251) as u8;
        px[1] = ((idx / 320) % 251) as u8;
        px[2] = 0x80;
        px[3] = 0xFF;
    }
    for y in 0..180usize {
        let src_y = (y + 16) % 180;
        let dst_off = y * 320 * 4;
        let src_off = src_y * 320 * 4;
        frame_b[dst_off..dst_off + 320 * 4]
            .copy_from_slice(&frame_a[src_off..src_off + 320 * 4]);
    }
    let mut mobile_store = MobileUiStore::new(MobileUiConfig::ios(), "SOAK-FP".to_owned());

    // Warm up allocator arenas & reusable scratch buffers before capturing resource baseline.
    for iter in 0..64u64 {
        run_one_soak_cycle(
            iter,
            &mut engine,
            &mut dyn_router,
            &mut encoder,
            &mut compositor,
            &frame_a,
            &frame_b,
            &mut mobile_store,
            start_instant,
        );
    }

    let baseline_rss_kib = sample_rss_kib();
    let baseline_fds = sample_open_fds();
    let baseline_threads = sample_thread_count();
    let t0 = Instant::now();
    let target_dur = Duration::from_secs(config.duration_secs.max(1));
    let mut iterations = 0u64;

    while t0.elapsed() < target_dur {
        run_one_soak_cycle(
            iterations + 64,
            &mut engine,
            &mut dyn_router,
            &mut encoder,
            &mut compositor,
            &frame_a,
            &frame_b,
            &mut mobile_store,
            start_instant,
        );
        iterations += 1;
    }

    let duration_ms = t0.elapsed().as_millis() as u64;
    let final_rss_kib = sample_rss_kib();
    let final_fds = sample_open_fds();
    let final_threads = sample_thread_count();

    build_soak_verdict(
        SoakMode::Micro,
        config,
        duration_ms,
        iterations,
        baseline_rss_kib,
        final_rss_kib,
        baseline_fds,
        final_fds,
        baseline_threads,
        final_threads,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_soak_verdict(
    mode: SoakMode,
    config: SoakConfig,
    duration_ms: u64,
    iterations: u64,
    baseline_rss_kib: Option<u64>,
    final_rss_kib: Option<u64>,
    baseline_fds: Option<u64>,
    final_fds: Option<u64>,
    baseline_threads: Option<u64>,
    final_threads: Option<u64>,
) -> SoakReport {
    let rss_growth_kib = baseline_rss_kib
        .zip(final_rss_kib)
        .map(|(b, f)| f.cast_signed() - b.cast_signed());
    let fd_growth = baseline_fds
        .zip(final_fds)
        .map(|(b, f)| f.cast_signed() - b.cast_signed());
    let thread_growth = baseline_threads
        .zip(final_threads)
        .map(|(b, f)| f.cast_signed() - b.cast_signed());

    let rss_ok = rss_growth_kib.is_none_or(|delta| delta <= config.max_rss_growth_kib.cast_signed());
    let fd_ok = fd_growth.is_none_or(|delta| delta <= config.max_fd_growth.cast_signed());
    let thread_ok =
        thread_growth.is_none_or(|delta| delta <= config.max_thread_growth.cast_signed());
    let passed = iterations > 0 && rss_ok && fd_ok && thread_ok;

    let detail = format!(
        "mode={} iterations={iterations} duration={duration_ms}ms rss_delta_kib={rss_growth_kib:?} (max <= {}) fd_delta={fd_growth:?} (max <= {}) thread_delta={thread_growth:?} (max <= {})",
        mode.as_str(),
        config.max_rss_growth_kib,
        config.max_fd_growth,
        config.max_thread_growth
    );

    SoakReport {
        mode,
        passed,
        duration_ms,
        iterations,
        baseline_rss_kib,
        final_rss_kib,
        rss_growth_kib,
        baseline_fds,
        final_fds,
        fd_growth,
        baseline_threads,
        final_threads,
        thread_growth,
        detail,
    }
}

/// Real async IO soak exercising live loopback mTLS QUIC sessions attached to `DeskHubRuntime`
/// plus live OS UDP socket `DynamicWorker` relay lifecycles to catch FD, socket, thread, and
/// Tokio task leaks.
#[allow(clippy::too_many_lines)]
fn run_runtime_io_soak(config: SoakConfig) -> SoakReport {
    // Pace QUIC reconnect churn to ~25 full cycles/sec (plus 16 UDP datagrams & 1 full
    // DynamicWorker OS socket/thread spawn+forward+shutdown per cycle) so Quinn's RFC 9000
    // 3*PTO draining table stays bounded to a realistic steady-state footprint while any real
    // FD, thread, task, or per-session memory leak is caught immediately.
    const MIN_CYCLE_INTERVAL: Duration = Duration::from_millis(40);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime for runtime soak");

    let temp_dir =
        std::env::temp_dir().join(format!("unbezel-soak-runtime-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    let _ = std::fs::create_dir_all(&temp_dir);

    let report = rt.block_on(async {
        let hub_dev = make_device("soak-rt-hub", Platform::Windows);
        let peer_dev = make_device("soak-rt-peer", Platform::MacOs);
        let hub_id = NodeIdentity::generate("soak-rt-hub").expect("hub identity");
        let peer_id_cert = NodeIdentity::generate("soak-rt-peer").expect("peer identity");

        let bind_pair = || {
            let hn = QuicNode::bind(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                hub_dev.clone(),
                hub_id.clone(),
                TrustStore::allow_pairing_tofu(),
                QuicConfig::default(),
            )
            .expect("bind soak hub node");
            let addr = hn.local_addr().expect("hub addr");
            let pn = QuicNode::bind(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                peer_dev.clone(),
                peer_id_cert.clone(),
                TrustStore::allow_pairing_tofu(),
                QuicConfig::default(),
            )
            .expect("bind soak peer node");
            (hn, addr, pn)
        };

        let (hub_node, hub_addr, peer_node) = bind_pair();

        let (_mock, mut hub) = {
            let (mock, bundle) = MockPlatform::create();
            let (services, rx) = split_platform_bundle(bundle).expect("split platform bundle");
            let mut cfg = HubConfig::new(Edge::Right, temp_dir.clone());
            cfg.poll_local_clipboard = false;
            cfg.allow_agent = true;
            let handle =
                DeskHubRuntime::spawn(hub_dev.clone(), services, rx, cfg).expect("spawn hub");
            (mock, handle)
        };

        // Warm up Tokio workers, QUIC TLS session caches, DeskHubRuntime, and DynamicWorker
        // threads before capturing resource baselines.
        for warm in 0..4u64 {
            run_one_runtime_io_cycle(
                warm,
                &hub_node,
                hub_addr,
                &peer_node,
                &mut hub,
                &peer_dev.id,
            )
            .await;
        }
        // Exercise one full QuicNode bind -> close -> wait_idle cycle during warmup so OS socket
        // & allocator pools are primed.
        {
            let (tmp_h, _, tmp_p) = bind_pair();
            tmp_h.close("warmup");
            tmp_p.close("warmup");
            let _ = tokio::time::timeout(Duration::from_secs(1), tmp_h.wait_idle()).await;
            let _ = tokio::time::timeout(Duration::from_secs(1), tmp_p.wait_idle()).await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;

        let baseline_rss_kib = sample_rss_kib();
        let baseline_fds = sample_open_fds();
        let baseline_threads = sample_thread_count();
        let t0 = Instant::now();
        let target_dur = Duration::from_secs(config.duration_secs.max(1));
        let mut iterations = 0u64;

        while iterations == 0 || t0.elapsed() < target_dur {
            let cycle_start = Instant::now();
            run_one_runtime_io_cycle(
                iterations + 4,
                &hub_node,
                hub_addr,
                &peer_node,
                &mut hub,
                &peer_dev.id,
            )
            .await;
            iterations += 1;
            let elapsed = cycle_start.elapsed();
            if let Some(remaining) = MIN_CYCLE_INTERVAL.checked_sub(elapsed)
                && !remaining.is_zero()
                && t0.elapsed() < target_dur
            {
                tokio::time::sleep(remaining).await;
            }
        }

        // Also verify full QuicNode teardown releases every OS UDP socket cleanly.
        {
            let (tmp_h, _, tmp_p) = bind_pair();
            tmp_h.close("soak teardown check");
            tmp_p.close("soak teardown check");
            let _ = tokio::time::timeout(Duration::from_secs(1), tmp_h.wait_idle()).await;
            let _ = tokio::time::timeout(Duration::from_secs(1), tmp_p.wait_idle()).await;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;

        let duration_ms = t0.elapsed().as_millis() as u64;
        let final_rss_kib = sample_rss_kib();
        let final_fds = sample_open_fds();
        let final_threads = sample_thread_count();

        drop(hub);
        hub_node.close("runtime soak complete");
        peer_node.close("runtime soak complete");
        let _ = tokio::time::timeout(Duration::from_secs(1), hub_node.wait_idle()).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), peer_node.wait_idle()).await;

        build_soak_verdict(
            SoakMode::Runtime,
            config,
            duration_ms,
            iterations,
            baseline_rss_kib,
            final_rss_kib,
            baseline_fds,
            final_fds,
            baseline_threads,
            final_threads,
        )
    });

    let _ = std::fs::remove_dir_all(&temp_dir);
    report
}

async fn run_one_runtime_io_cycle(
    iter: u64,
    hub_node: &QuicNode,
    hub_addr: SocketAddr,
    peer_node: &QuicNode,
    hub: &mut unbezel_runtime::DeskHubHandle,
    peer_id: &DeviceId,
) {
    // 1. Live loopback mTLS QUIC session attach -> datagram exchange -> detach & close.
    let (accepted, connected) = tokio::join!(hub_node.accept(), peer_node.connect(hub_addr));
    if let (Ok(Some(hub_side)), Ok(peer_side)) = (accepted, connected) {
        let _ = hub.send(HubCommand::AddPeer {
            session: hub_side,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(peers) = hub.client().list_peers().await
                && peers.iter().any(|p| &p.device.id == peer_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        let _ = peer_side.send_datagram(&DatagramFrame::PointerDelta {
            seq: iter as u32,
            dx: 2.0,
            dy: -1.0,
        });
        let _ = peer_side.send_datagram(&DatagramFrame::Ping {
            seq: iter as u32,
            sent_at_us: (iter as u32).wrapping_mul(1000),
        });

        let _ = hub.send(HubCommand::RemovePeer {
            device_id: peer_id.clone(),
        });
        peer_side.close("soak cycle complete");

        let remove_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < remove_deadline {
            if let Ok(peers) = hub.client().list_peers().await
                && !peers.iter().any(|p| &p.device.id == peer_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    // Drain any buffered notifications so the unbounded channel never grows across cycles.
    while hub.notifications.try_recv().is_ok() {}

    // 2. Live OS UDP socket + DynamicWorker relay thread spawn -> forward -> revoke -> shutdown.
    if let Ok(worker) = DynamicWorker::spawn(
        0,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        DynamicConfig::default(),
    ) {
        let relay_addr = worker.local_addr();
        if let (Ok(sock_a), Ok(sock_b)) = (
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
            UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        ) {
            let _ = sock_b.set_read_timeout(Some(Duration::from_millis(200)));
            let addr_a = sock_a.local_addr().expect("sock_a addr");
            let addr_b = sock_b.local_addr().expect("sock_b addr");
            let secret_a = [0x31u8; 32];
            let secret_b = [0x42u8; 32];
            let circuit_id = iter.saturating_add(1);
            let _ = worker.install_grant(DynamicGrant {
                id: circuit_id,
                generation: 1,
                account: 1,
                ttl_secs: 30,
                peers: [
                    DynamicPeer {
                        fingerprint: [1; 32],
                        secret: secret_a,
                        prebound: Some(addr_a),
                    },
                    DynamicPeer {
                        fingerprint: [2; 32],
                        secret: secret_b,
                        prebound: Some(addr_b),
                    },
                ],
                quota: None,
            });
            let ticket = Ticket::new(
                Circuit {
                    id: circuit_id,
                    generation: 1,
                },
                &secret_a,
            );
            let mut pkt_buf = [0u8; MAX_PACKET];
            if let Some(pkt) = ticket.encode(1, b"soak-udp-rt", &mut pkt_buf) {
                let _ = sock_a.send_to(pkt, relay_addr);
                let mut rx_buf = [0u8; 64];
                let _ = sock_b.recv_from(&mut rx_buf);
            }
            let _ = worker.revoke_circuit(circuit_id);
        }
        let _ = worker.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_soak_gate_runs_cleanly_without_rss_or_fd_leaks() {
        let report = run_soak_gate(SoakConfig {
            mode: SoakMode::Micro,
            duration_secs: 1,
            max_rss_growth_kib: 64 * 1024,
            max_fd_growth: 8,
            max_thread_growth: 8,
        });
        assert!(report.passed, "brief micro soak failed: {}", report.detail);
        assert!(
            report.iterations >= 10,
            "too few soak iterations: {}",
            report.iterations
        );
    }

    #[test]
    fn brief_runtime_io_soak_runs_cleanly_without_fd_or_thread_leaks() {
        let report = run_soak_gate(SoakConfig {
            mode: SoakMode::Runtime,
            duration_secs: 1,
            max_rss_growth_kib: 64 * 1024,
            max_fd_growth: 16,
            max_thread_growth: 8,
        });
        assert!(
            report.passed,
            "brief runtime IO soak failed: {}",
            report.detail
        );
        assert!(
            report.iterations >= 1,
            "expected at least 1 runtime soak cycle"
        );
    }
}
