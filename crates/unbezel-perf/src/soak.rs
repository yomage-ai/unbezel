//! Automated soak & resource-leak gate (`unbezel-perf soak`).
//!
//! Repeatedly exercises the four highest-churn subsystems in steady state (`DeskEngine` roaming &
//! focus handoff, Relay `DynamicRouter` circuit churn, USP `HybridEncoder` + `Compositor` scrolling,
//! and `MobileUiStore` projection) while sampling process RSS and open file descriptors to detect
//! memory/FD leaks before release.

use std::{
    hint::black_box,
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use unbezel_core::{
    Alignment, CrossingMode, DeskEngine, EngineConfig, EngineInput, PlacedDevice, SpaceLayout,
    WorkspaceMode,
};
use unbezel_mobile::{MobileUiConfig, MobileUiStore};
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, KeyCode, KeyState,
    Platform,
};
use unbezel_relay::{DynamicConfig, DynamicGrant, DynamicPeer, DynamicRouter};
use unbezel_relay_proto::{Circuit, MAX_PACKET, Ticket};
use unbezel_stream_hybrid::{
    HybridConfig, HybridEncoder, apply_frame_plan,
    compositor::Compositor,
    tile::{FrameView, PixelFormat},
};

/// Configuration for [`run_soak_gate`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SoakConfig {
    pub duration_secs: u64,
    pub max_rss_growth_kib: u64,
    pub max_fd_growth: u64,
}

impl Default for SoakConfig {
    fn default() -> Self {
        Self {
            duration_secs: 30,
            max_rss_growth_kib: 32 * 1024, // <= 32 MiB steady-state RSS growth
            max_fd_growth: 8,
        }
    }
}

/// Resource-stability verdict returned by [`run_soak_gate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoakReport {
    pub passed: bool,
    pub duration_ms: u64,
    pub iterations: u64,
    pub baseline_rss_kib: Option<u64>,
    pub final_rss_kib: Option<u64>,
    pub rss_growth_kib: Option<i64>,
    pub baseline_fds: Option<u64>,
    pub final_fds: Option<u64>,
    pub fd_growth: Option<i64>,
    pub detail: String,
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

/// Executes the steady-state soak & leak gate for `config.duration_secs`.
pub fn run_soak_gate(config: SoakConfig) -> SoakReport {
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

    let rss_growth_kib = baseline_rss_kib
        .zip(final_rss_kib)
        .map(|(b, f)| f.cast_signed() - b.cast_signed());
    let fd_growth = baseline_fds
        .zip(final_fds)
        .map(|(b, f)| f.cast_signed() - b.cast_signed());

    let rss_ok = rss_growth_kib.is_none_or(|delta| delta <= config.max_rss_growth_kib.cast_signed());
    let fd_ok = fd_growth.is_none_or(|delta| delta <= config.max_fd_growth.cast_signed());
    let passed = iterations > 0 && rss_ok && fd_ok;

    let detail = format!(
        "iterations={iterations} duration={duration_ms}ms rss_delta_kib={rss_growth_kib:?} (max <= {}) fd_delta={fd_growth:?} (max <= {})",
        config.max_rss_growth_kib, config.max_fd_growth
    );

    SoakReport {
        passed,
        duration_ms,
        iterations,
        baseline_rss_kib,
        final_rss_kib,
        rss_growth_kib,
        baseline_fds,
        final_fds,
        fd_growth,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_soak_gate_runs_cleanly_without_rss_or_fd_leaks() {
        let report = run_soak_gate(SoakConfig {
            duration_secs: 1,
            max_rss_growth_kib: 64 * 1024,
            max_fd_growth: 8,
        });
        assert!(report.passed, "brief soak failed: {}", report.detail);
        assert!(report.iterations >= 10, "too few soak iterations: {}", report.iterations);
    }
}
