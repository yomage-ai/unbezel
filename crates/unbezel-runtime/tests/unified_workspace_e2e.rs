//! End-to-end integration tests for Wave 2A Unified Workspace capabilities (P1–P3)
//! and the reusable [`WanRelayClient`] module:
//! 1. `PersonalSpace` signed display geometry persistence (`storage::write_atomic`),
//!    backward-compatible legacy JSON load, and 3-hop gossip sync (Home <-> Laptop <-> Office LAN).
//! 2. `WorkspaceMode` (`Desk` vs `Portable`) and Alt/Option modifier `SlideScreen` override
//!    guaranteeing zero stuck keys.
//! 3. Unified Reachability (WAN dormant peers in global 2D spatial map with zero live QUIC
//!    sessions, 2D shared-edge `EdgeApproach` segments, and `SlideFocusEntered { needs_connect: true }`).
//! 4. Lossless 3-way view handoff (`Physical ⇄ SlideScreen`) preserving active remote control
//!    lease and `physical_capable`/`can_demote_to_physical` metadata.
//! 5. Offline Personal Space placeholder retention, editing offline positions in `PersonalSpace`,
//!    and offline chain bridge-collapse seam metadata.
//! 6. Remote Display Wake (`WakeDisplay` / `WakeDisplayResult`) with permission checks and
//!    mobile `platform_unsupported` safety.
//! 7. Adaptive Display Profile permissions, validation, and safe restore acknowledgements.
//! 8. Privacy Curtain policy enforcement and safe toggle without locking the host screen.
//! 9. Shared `WanRelayClient` URI/secret redaction + `0600` persistence + live `RelayServer`
//!    presence, probe, on-demand UBR3/QUIC dial + inbound auto-answer, and P2P `DirectWan` upgrade.
//! 10. IPC `SetWorkspaceMode`, `WakeDisplay`, and dormant-peer filtering on `IpcCommand::Peers`.

#![allow(clippy::too_many_lines)]

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use tempfile::TempDir;
use tokio::time::timeout;
use unbezel_platform::{MockPlatform, PlatformEvent, mock::InjectedAction};
use unbezel_proto::{
    CallerIdentity, CallerKind, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec,
    Edge, KeyCode, KeyState, MonitorRect, PeerAccessPolicy, PermissionPolicy, Platform,
    PrivacyCurtainConfig,
};
use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
use unbezel_runtime::{
    CrossingMode, DaemonControlState, DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig,
    HubEvent, HubNotification, HubPeerSnapshot, IpcCommand, PeerAvailability, UspCaptureMode,
    WanPeerStatus, WanRelayClient, WanRelayConfig, WanRelayConnectionState, WanRelayEvent,
    WanRelaySecret, WorkspaceMode, apply_relay_uri, call_daemon_as, format_relay_error,
    format_relay_uri, personal::PersonalSpace, redact_relay_secret, split_platform_bundle,
    start_ipc_server,
};
use unbezel_transport::{
    ConnectionPath, NodeIdentity, PeerSession, PersonalLink, QuicConfig, QuicNode, TrustStore,
};

fn make_desktop_device(id: &str, name: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        name,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    )
}

struct PairedNode {
    dir: TempDir,
    identity: NodeIdentity,
    device: DeviceInfo,
    space: PersonalSpace,
    trust: TrustStore,
    node: QuicNode,
}

impl PairedNode {
    fn new(id: &str, name: &str, platform: Platform) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let identity = NodeIdentity::generate(id).unwrap();
        let device = make_desktop_device(id, name, platform);
        let space = PersonalSpace::open(dir.path().join("space.json"), identity.clone()).unwrap();
        let trust = TrustStore::allow_pairing_tofu();
        let cfg = QuicConfig {
            heartbeat_interval: Duration::from_millis(200),
            idle_timeout: Duration::from_secs(6),
            ..QuicConfig::app_listener()
        };
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            device.clone(),
            identity.clone(),
            trust.clone(),
            cfg,
        )
        .unwrap();
        Self {
            dir,
            identity,
            device,
            space,
            trust,
            node,
        }
    }

    async fn connect_lan_pair(
        left_id: &str,
        left_name: &str,
        left_platform: Platform,
        right_id: &str,
        right_name: &str,
        right_platform: Platform,
    ) -> (Self, Self, PeerSession, PeerSession) {
        let a = Self::new(left_id, left_name, left_platform);
        let b = Self::new(right_id, right_name, right_platform);
        let (sa, sb) = tokio::join!(
            a.node
                .connect_personal(b.node.local_addr().unwrap(), PersonalLink::Pair),
            b.node.accept()
        );
        let sa = sa.expect("left connect");
        let sb = sb.expect("right accept").expect("right session");
        tokio::try_join!(a.space.admit(&sa, &a.device), b.space.admit(&sb, &b.device))
            .expect("admit personal pair");
        a.trust
            .sync_approved_codes(a.space.devices().into_iter().map(|p| p.fingerprint));
        b.trust
            .sync_approved_codes(b.space.devices().into_iter().map(|p| p.fingerprint));
        (a, b, sa, sb)
    }

    fn spawn_hub_with_config(
        &self,
        edge: Edge,
        configure: impl FnOnce(&mut HubConfig),
    ) -> (DeskHubHandle, MockPlatform) {
        let (mock, bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(edge, self.dir.path().to_owned());
        cfg.personal_space = Some(self.space.clone());
        cfg.poll_local_clipboard = false;
        cfg.local_fingerprint = self.identity.fingerprint().full_hex();
        cfg.usp_capture_mode = UspCaptureMode::Synthetic;
        configure(&mut cfg);
        let hub = DeskHubRuntime::spawn(self.device.clone(), services, rx, cfg).unwrap();
        (hub, mock)
    }
}

async fn wait_for_event<T>(
    hub: &mut DeskHubHandle,
    label: &str,
    mut pred: impl FnMut(HubEvent) -> Option<T>,
) -> T {
    timeout(Duration::from_secs(6), async {
        while let Some(ev) = hub.notifications.recv().await {
            if let Some(found) = pred(ev) {
                return found;
            }
        }
        panic!("notification channel closed while waiting for {label}");
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

async fn wait_until<T>(
    label: &str,
    mut check: impl FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<T>>>>,
) -> T {
    timeout(Duration::from_secs(6), async {
        loop {
            if let Some(val) = check().await {
                return val;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

// ============================================================================
// 1. PersonalSpace Display Geometry Persistence, Legacy JSON Compat & 3-Hop Gossip
// ============================================================================

#[tokio::test]
async fn personal_space_geometry_persists_loads_legacy_and_gossips_to_non_relay_lan_peer() {
    // Home desktop `H`, traveling laptop `M`, and office LAN-only PC `W` (never connects to `H`).
    let (h, m, sh_m, sm_h) = PairedNode::connect_lan_pair(
        "home-desktop",
        "Home Desktop",
        Platform::Windows,
        "travel-laptop",
        "Travel Laptop",
        Platform::MacOs,
    )
    .await;

    let h_fp = h.identity.fingerprint().full_hex();
    let h_display = DisplaySpec {
        pixel_width: 3840,
        pixel_height: 2160,
        physical_width_mm: 697.0,
        physical_height_mm: 392.0,
        scale_factor: 1.5,
    };
    let h_monitors = vec![
        MonitorRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 2160,
        },
        MonitorRect {
            x: 1920,
            y: 0,
            width: 1920,
            height: 2160,
        },
    ];

    // 1. Home desktop signs & persists its display geometry; verify reload from disk.
    h.space
        .update_local_geometry(h_display, &h_monitors)
        .expect("persist home geometry");
    assert_eq!(
        h.space.member_geometry(&h_fp),
        Some((h_display, h_monitors.clone()))
    );
    let reloaded_h = PersonalSpace::open(h.dir.path().join("space.json"), h.identity.clone())
        .expect("reload home space");
    assert_eq!(
        reloaded_h.member_geometry(&h_fp),
        Some((h_display, h_monitors.clone()))
    );

    // 2. Laptop `M` receives `H`'s signed geometry over PersonalLink Delta.
    let space_m = m.space.clone();
    let h_fp_clone = h_fp.clone();
    let expected = (h_display, h_monitors.clone());
    wait_until("laptop M receives home desktop geometry", || {
        let space_m = space_m.clone();
        let h_fp = h_fp_clone.clone();
        let expected = expected.clone();
        Box::pin(async move { (space_m.member_geometry(&h_fp) == Some(expected)).then_some(()) })
    })
    .await;

    // 3. Laptop disconnects from Home and travels to Office, pairing/connecting with LAN-only `W`.
    sh_m.close("leave home");
    sm_h.close("leave home");

    let w = PairedNode::new("office-pc", "Office PC", Platform::Windows);
    let addr_w = w.node.local_addr().unwrap();
    let (sm_w, sw_m) = tokio::join!(
        m.node.connect_personal(addr_w, PersonalLink::Pair),
        w.node.accept()
    );
    let sm_w = sm_w.expect("M connects W");
    let sw_m = sw_m.expect("W accept").expect("session");
    let (adm_m, adm_w) = tokio::join!(
        m.space.admit(&sm_w, &m.device),
        w.space.admit(&sw_m, &w.device)
    );
    adm_m.expect("M admits W");
    adm_w.expect("W admits M");

    // `W` never connected to `H`, yet receives `H`'s signed geometry via laptop `M` gossip!
    let space_w = w.space.clone();
    let h_fp_clone = h_fp.clone();
    wait_until(
        "office PC W receives H geometry gossiped via laptop M",
        || {
            let space_w = space_w.clone();
            let h_fp = h_fp_clone.clone();
            let expected = expected.clone();
            Box::pin(
                async move { (space_w.member_geometry(&h_fp) == Some(expected)).then_some(()) },
            )
        },
    )
    .await;

    // 4. Backward-compatible deserialization of legacy JSON containing obsolete `portal_slots`
    //    and missing `geometries`.
    let legacy_path = h.dir.path().join("legacy-space.json");
    let raw = std::fs::read_to_string(h.dir.path().join("space.json")).unwrap();
    let mut json_val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    json_val.as_object_mut().unwrap().remove("geometries");
    json_val.as_object_mut().unwrap().insert(
        "portal_slots".to_owned(),
        serde_json::json!([
            {
                "host": h_fp,
                "target": m.identity.fingerprint().full_hex(),
                "updated_at_ms": 1234,
                "slot": { "edge": "Right", "start_ten_thousandths": 0, "end_ten_thousandths": 5000 }
            }
        ]),
    );
    std::fs::write(&legacy_path, serde_json::to_vec_pretty(&json_val).unwrap()).unwrap();
    let legacy = PersonalSpace::open(legacy_path, h.identity.clone())
        .expect("legacy JSON with portal_slots and without geometries must load cleanly");
    assert!(legacy.member_geometry(&h_fp).is_none());

    h.node.close("done");
    m.node.close("done");
    w.node.close("done");
}

// ============================================================================
// 2. WorkspaceMode & Modifier-key SlideScreen Override (Zero Stuck Keys)
// ============================================================================

#[tokio::test]
async fn workspace_mode_modifier_override_and_zero_stuck_keys() {
    let (a, b, sa, sb) = PairedNode::connect_lan_pair(
        "mac-mode",
        "MacBook Pro",
        Platform::MacOs,
        "win-mode",
        "Studio PC",
        Platform::Windows,
    )
    .await;

    let (mut hub_a, mock_a) = a.spawn_hub_with_config(Edge::Right, |_| {});
    let (hub_b, mock_b) = b.spawn_hub_with_config(Edge::Left, |_| {});
    let t0 = Instant::now();

    hub_a
        .send(HubCommand::AddPeer {
            session: sa,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();

    wait_for_event(&mut hub_a, "PeerConnected win-mode", |ev| match ev {
        HubNotification::PeerConnected(snap) if snap.device.id == b.device.id => Some(snap),
        _ => None,
    })
    .await;

    let client_a = hub_a.client();
    // Wait for PersonalSpace initial screen projection to clear `layout_conflict`.
    wait_until("win-mode layout projection ready", || {
        let client_a = client_a.clone();
        let tid = b.device.id.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            s.peers
                .iter()
                .find(|p| p.device.id == tid && !p.layout_conflict)
                .map(|_| ())
        })
    })
    .await;

    // Place peer cleanly on the right edge so Physical crossing is active in Desk mode.
    hub_a
        .send(HubCommand::PlacePeerRelative {
            device_id: b.device.id.clone(),
            edge: Edge::Right,
            alignment: unbezel_runtime::Alignment::Center,
        })
        .unwrap();
    wait_until("win-mode positioned on right edge", || {
        let client_a = client_a.clone();
        let tid = b.device.id.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            s.peers
                .iter()
                .find(|p| {
                    p.device.id == tid && !p.layout_conflict && p.seam_edge == Some(Edge::Right)
                })
                .map(|_| ())
        })
    })
    .await;

    let snap0 = hub_a.client().snapshot().await.unwrap();
    assert_eq!(snap0.workspace_mode, WorkspaceMode::Desk);
    let peer0 = snap0
        .peers
        .iter()
        .find(|p| p.device.id == b.device.id)
        .unwrap();
    assert_eq!(peer0.crossing_mode, CrossingMode::Physical);
    assert_eq!(peer0.configured_crossing_mode, CrossingMode::Physical);
    assert!(peer0.physical_capable);
    assert!(peer0.can_demote_to_physical);

    // Switch to WorkspaceMode::Portable -> effective crossing mode flips to SlideScreen
    // without mutating configured_crossing_mode, and physical demotion is disabled in Portable mode.
    hub_a
        .client()
        .set_workspace_mode(WorkspaceMode::Portable)
        .unwrap();
    wait_for_event(&mut hub_a, "WorkspaceModeChanged Portable", |ev| {
        matches!(
            ev,
            HubNotification::WorkspaceModeChanged(WorkspaceMode::Portable)
        )
        .then_some(())
    })
    .await;
    let snap_portable = hub_a.client().snapshot().await.unwrap();
    assert_eq!(snap_portable.workspace_mode, WorkspaceMode::Portable);
    let peer_portable = snap_portable
        .peers
        .iter()
        .find(|p| p.device.id == b.device.id)
        .unwrap();
    assert_eq!(peer_portable.crossing_mode, CrossingMode::SlideScreen);
    assert_eq!(
        peer_portable.configured_crossing_mode,
        CrossingMode::Physical
    );
    assert!(!peer_portable.can_demote_to_physical);

    // Switch back to Desk -> restores Physical mode.
    hub_a
        .client()
        .set_workspace_mode(WorkspaceMode::Desk)
        .unwrap();
    wait_for_event(&mut hub_a, "WorkspaceModeChanged Desk", |ev| {
        matches!(
            ev,
            HubNotification::WorkspaceModeChanged(WorkspaceMode::Desk)
        )
        .then_some(())
    })
    .await;

    // Configure Alt/Option modifier override and verify auto-tracking + slide entry + zero stuck keys.
    hub_a
        .client()
        .set_slide_override_modifier(Some(KeyCode::AltLeft))
        .unwrap();
    let now = u64::try_from(t0.elapsed().as_millis()).unwrap_or(1);
    mock_a.emit_event(PlatformEvent::Key {
        code: KeyCode::AltLeft,
        state: KeyState::Down,
        now_ms: now + 10,
    });

    wait_until("slide_override_active becomes true on AltLeft down", || {
        let client_a = client_a.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            s.slide_override_active.then_some(())
        })
    })
    .await;

    // Push right edge while holding AltLeft -> must enter SlideScreen on LAN peer!
    let push_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(20) + 50;
    mock_a.emit_event(PlatformEvent::PointerMove {
        x_px: 1919.0,
        y_px: 540.0,
        dx_px: 80.0,
        dy_px: 0.0,
        now_ms: push_ms,
    });
    mock_a.emit_event(PlatformEvent::PointerMove {
        x_px: 1919.0,
        y_px: 540.0,
        dx_px: 120.0,
        dy_px: 0.0,
        now_ms: push_ms + 250,
    });

    let (entered_id, needs_connect) = wait_for_event(
        &mut hub_a,
        "SlideFocusEntered via Alt override",
        |ev| match ev {
            HubNotification::SlideFocusEntered {
                device_id,
                needs_connect,
                ..
            } => Some((device_id, needs_connect)),
            _ => None,
        },
    )
    .await;
    assert_eq!(entered_id, b.device.id);
    assert!(!needs_connect);

    // Release AltLeft and focus local -> zero stuck keys on either local or remote!
    mock_a.emit_event(PlatformEvent::Key {
        code: KeyCode::AltLeft,
        state: KeyState::Up,
        now_ms: push_ms + 300,
    });
    hub_a.send(HubCommand::FocusLocal).unwrap();
    let snap_after = wait_until("focus returns local", || {
        let client_a = client_a.clone();
        let local_id = a.device.id.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            (s.active_focus == local_id && !s.slide_override_active).then_some(s)
        })
    })
    .await;
    assert!(snap_after.active_slide.is_none());
    assert!(
        mock_a.held_keys().is_empty(),
        "local must have zero stuck keys"
    );
    assert!(
        mock_b.held_keys().is_empty(),
        "remote must have zero stuck keys"
    );

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

// ============================================================================
// 3. Unified Reachability (WAN Dormant Peers in 2D Map, Zero Live QUIC)
// ============================================================================

#[tokio::test]
async fn unified_reachability_dormant_wan_peer_edge_approach_and_slide_connect() {
    let host = PairedNode::new("mac-travel", "Mac Travel", Platform::MacOs);
    let (mut hub, mock) = host.spawn_hub_with_config(Edge::Right, |_| {});
    let t0 = Instant::now();

    let dormant_dev = make_desktop_device("home-studio", "Home Studio", Platform::Windows);
    let dormant_fp = "a".repeat(64);
    let lw = host.device.display.physical_width_mm;
    let lh = host.device.display.physical_height_mm;
    let dh = dormant_dev.display.physical_height_mm;

    // Register two dormant WAN peers sharing host's Right edge in non-overlapping global 2D coords
    // (top half [0, lh/2] and bottom half [lh/2, lh]) with ZERO live QUIC sessions.
    let second_dev = make_desktop_device("office-mini", "Office Mini", Platform::MacOs);
    let second_fp = "b".repeat(64);
    hub.client()
        .upsert_reachable_peer(
            dormant_dev.clone(),
            dormant_fp,
            Some((lw, lh * 0.5 - dh)),
            Some(Edge::Right),
        )
        .unwrap();
    hub.client()
        .upsert_reachable_peer(
            second_dev.clone(),
            second_fp,
            Some((lw, lh * 0.5)),
            Some(Edge::Right),
        )
        .unwrap();

    let snap = hub.client().snapshot().await.unwrap();
    let peer = snap
        .peers
        .iter()
        .find(|p| p.device.id == dormant_dev.id)
        .expect("dormant peer must appear in HubSnapshot");
    assert!(!peer.connected);
    assert!(peer.reachable);
    assert_eq!(peer.availability, PeerAvailability::Dormant);
    assert_eq!(peer.crossing_mode, CrossingMode::SlideScreen);
    assert!(!peer.physical_capable);
    assert_eq!(peer.seam_edge, Some(Edge::Right));

    // Push upper half of Right edge (y = 270px => 0.25): must emit EdgeApproach [0.0, 0.5]
    // for `home-studio` + SlideFocusEntered { needs_connect: true }.
    let base_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(10) + 50;
    let p1 = base_ms + 100;
    mock.emit_event(PlatformEvent::PointerMove {
        x_px: 1919.0,
        y_px: 270.0,
        dx_px: 20.0,
        dy_px: 0.0,
        now_ms: p1,
    });
    let approach = wait_for_event(
        &mut hub,
        "EdgeApproach for dormant WAN peer",
        |ev| match ev {
            HubNotification::EdgeApproach {
                device_id,
                device_name,
                edge,
                progress,
                start_ratio,
                end_ratio,
                needs_connect,
                ..
            } if device_id == dormant_dev.id && progress > 0.0 => {
                Some((device_name, edge, start_ratio, end_ratio, needs_connect))
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(approach.0, "Home Studio");
    assert_eq!(approach.1, Edge::Right);
    assert!((approach.2 - 0.0).abs() < 0.02);
    assert!((approach.3 - 0.5).abs() < 0.02);
    assert!(
        approach.4,
        "dormant peer EdgeApproach must set needs_connect=true"
    );

    // Sustain push past slide dwell -> SlideFocusEntered { needs_connect: true }.
    mock.emit_event(PlatformEvent::PointerMove {
        x_px: 1919.0,
        y_px: 270.0,
        dx_px: 200.0,
        dy_px: 0.0,
        now_ms: p1 + 260,
    });
    let slide = wait_for_event(&mut hub, "SlideFocusEntered needs_connect", |ev| match ev {
        HubNotification::SlideFocusEntered {
            device_id,
            device_name,
            edge,
            needs_connect,
            ..
        } if device_id == dormant_dev.id => Some((device_name, edge, needs_connect)),
        _ => None,
    })
    .await;
    assert_eq!(slide.0, "Home Studio");
    assert_eq!(slide.1, Edge::Right);
    assert!(
        slide.2,
        "dormant peer must emit SlideFocusEntered with needs_connect=true"
    );

    // Removing dormant peers clears them cleanly from snapshot (not PersonalSpace members).
    hub.client()
        .remove_reachable_peer(dormant_dev.id.clone())
        .unwrap();
    hub.client()
        .remove_reachable_peer(second_dev.id.clone())
        .unwrap();
    let snap_after = hub.client().snapshot().await.unwrap();
    assert!(
        !snap_after
            .peers
            .iter()
            .any(|p| p.device.id == dormant_dev.id),
        "removed dormant peer must disappear from snapshot"
    );

    let _ = hub.shutdown().await;
    host.node.close("done");
}

// ============================================================================
// 4. Lossless 3-Way View Handoff (`Physical ⇄ SlideScreen`)
// ============================================================================

#[tokio::test]
async fn lossless_three_way_view_handoff_physical_and_slide_screen() {
    let (a, b, sa, sb) = PairedNode::connect_lan_pair(
        "mac-handoff",
        "Mac Handoff",
        Platform::MacOs,
        "win-handoff",
        "Win Handoff",
        Platform::Windows,
    )
    .await;

    let (mut hub_a, mock_a) = a.spawn_hub_with_config(Edge::Right, |_| {});
    let (hub_b, mock_b) = b.spawn_hub_with_config(Edge::Left, |_| {});
    let t0 = Instant::now();

    hub_a
        .send(HubCommand::AddPeer {
            session: sa,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    wait_for_event(&mut hub_a, "PeerConnected win-handoff", |ev| match ev {
        HubNotification::PeerConnected(s) if s.device.id == b.device.id => Some(()),
        _ => None,
    })
    .await;

    let client_a = hub_a.client();
    // Wait for PersonalSpace layout projection to clear `layout_conflict` before focusing.
    wait_until("win-handoff layout projection ready", || {
        let client_a = client_a.clone();
        let tid = b.device.id.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            s.peers
                .iter()
                .find(|p| p.device.id == tid && !p.layout_conflict)
                .map(|_| ())
        })
    })
    .await;

    hub_a
        .send(HubCommand::PlacePeerRelative {
            device_id: b.device.id.clone(),
            edge: Edge::Right,
            alignment: unbezel_runtime::Alignment::Center,
        })
        .unwrap();
    wait_until("win-handoff placed on right edge", || {
        let client_a = client_a.clone();
        let tid = b.device.id.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            s.peers
                .iter()
                .find(|p| {
                    p.device.id == tid && !p.layout_conflict && p.seam_edge == Some(Edge::Right)
                })
                .map(|_| ())
        })
    })
    .await;

    // Also wait for `hub_b` to finish PersonalSpace layout projection and clear `layout_conflict`;
    // otherwise `FocusEnter` from `hub_a` can race ahead of `hub_b` unblocking the peer and be
    // retired by `authorize_entry`.
    let client_b = hub_b.client();
    wait_until("hub_b clears layout_conflict for mac-handoff", || {
        let client_b = client_b.clone();
        let aid = a.device.id.clone();
        Box::pin(async move {
            let s = client_b.snapshot().await.ok()?;
            s.peers
                .iter()
                .find(|p| p.device.id == aid && p.connected && !p.layout_conflict)
                .map(|_| ())
        })
    })
    .await;

    // Enter Physical remote focus.
    hub_a
        .send(HubCommand::FocusDevice {
            target: b.device.id.clone(),
        })
        .unwrap();
    wait_until("focus enters win-handoff", || {
        let client_a = client_a.clone();
        let target = b.device.id.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            (s.active_focus == target).then_some(())
        })
    })
    .await;

    // Promote Physical -> SlideScreen in-place ("拉入画面").
    hub_a
        .client()
        .promote_physical_to_slide(Some(Edge::Right))
        .unwrap();
    let handoff_up = wait_for_event(
        &mut hub_a,
        "ViewModeHandoff Physical->Slide",
        |ev| match ev {
            HubNotification::ViewModeHandoff { target, from, to } => Some((target, from, to)),
            _ => None,
        },
    )
    .await;
    assert_eq!(
        handoff_up,
        (
            b.device.id.clone(),
            CrossingMode::Physical,
            CrossingMode::SlideScreen
        )
    );

    let snap_slide = hub_a.client().snapshot().await.unwrap();
    // In SlideScreen mode, local OS focus returns to the SlideScreen overlay window while
    // `active_slide` and the remote control lease remain continuously bound to `win-handoff`.
    assert_eq!(snap_slide.active_focus, a.device.id);
    assert_eq!(
        snap_slide.active_slide,
        Some((b.device.id.clone(), Edge::Right))
    );
    let peer_slide = snap_slide
        .peers
        .iter()
        .find(|p| p.device.id == b.device.id)
        .unwrap();
    assert!(peer_slide.physical_capable);
    assert!(peer_slide.can_demote_to_physical);

    // Activate SlideScreen window keyboard capture and verify remote keyboard input flows seamlessly!
    hub_a
        .send(HubCommand::SetRemoteWindowControl {
            target: Some(b.device.id.clone()),
            keyboard_capture: true,
        })
        .unwrap();
    // Deterministic command-queue barrier so `SetRemoteWindowControl` is applied before `KeyA`.
    let _ = hub_a.client().snapshot().await.unwrap();
    assert!(mock_a.is_keyboard_passthrough());
    let now = u64::try_from(t0.elapsed().as_millis()).unwrap_or(10) + 50;
    mock_a.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyA,
        state: KeyState::Down,
        now_ms: now,
    });
    mock_a.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyA,
        state: KeyState::Up,
        now_ms: now + 15,
    });
    wait_until(
        "remote win-handoff receives KeyA in SlideScreen after promote",
        || {
            let mock_b = mock_b.clone();
            Box::pin(async move {
                mock_b
                    .injected_actions()
                    .iter()
                    .any(|a| matches!(a, InjectedAction::Key(KeyCode::KeyA, KeyState::Down)))
                    .then_some(())
            })
        },
    )
    .await;

    // Demote SlideScreen -> Physical in-place ("放回原屏").
    hub_a.client().demote_slide_to_physical().unwrap();
    let handoff_down = wait_for_event(
        &mut hub_a,
        "ViewModeHandoff Slide->Physical",
        |ev| match ev {
            HubNotification::ViewModeHandoff { target, from, to } => Some((target, from, to)),
            _ => None,
        },
    )
    .await;
    assert_eq!(
        handoff_down,
        (
            b.device.id.clone(),
            CrossingMode::SlideScreen,
            CrossingMode::Physical
        )
    );

    let snap_phys = hub_a.client().snapshot().await.unwrap();
    assert_eq!(snap_phys.active_focus, b.device.id);
    assert!(snap_phys.active_slide.is_none());

    // Keyboard input continues flowing directly in Physical mode after demote!
    let now2 = u64::try_from(t0.elapsed().as_millis()).unwrap_or(100) + 100;
    mock_a.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyB,
        state: KeyState::Down,
        now_ms: now2,
    });
    mock_a.emit_event(PlatformEvent::Key {
        code: KeyCode::KeyB,
        state: KeyState::Up,
        now_ms: now2 + 15,
    });
    wait_until(
        "remote win-handoff receives KeyB in Physical after demote",
        || {
            let mock_b = mock_b.clone();
            Box::pin(async move {
                mock_b
                    .injected_actions()
                    .iter()
                    .any(|a| matches!(a, InjectedAction::Key(KeyCode::KeyB, KeyState::Down)))
                    .then_some(())
            })
        },
    )
    .await;

    hub_a.send(HubCommand::FocusLocal).unwrap();
    wait_until("focus returns local after handoff", || {
        let client_a = client_a.clone();
        let local_id = a.device.id.clone();
        Box::pin(
            async move { (client_a.snapshot().await.ok()?.active_focus == local_id).then_some(()) },
        )
    })
    .await;
    assert!(mock_b.held_keys().is_empty());

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

// ============================================================================
// 5. Offline Personal Space Retention, Offline Editing & Chain Bridge-Collapse
// ============================================================================

#[tokio::test]
async fn offline_personal_peer_retains_position_accepts_edits_and_bridges_chain() {
    let (a, b, sa, sb) = PairedNode::connect_lan_pair(
        "mac-sync-a",
        "Mac Sync A",
        Platform::MacOs,
        "win-sync-b",
        "Win Sync B",
        Platform::Windows,
    )
    .await;

    let (mut hub_a, _mock_a) = a.spawn_hub_with_config(Edge::Right, |_| {});
    let (mut hub_b, _mock_b) = b.spawn_hub_with_config(Edge::Left, |_| {});

    hub_a
        .send(HubCommand::AddPeer {
            session: sa,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();

    wait_for_event(&mut hub_a, "hub_a PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == b.device.id).then_some(())
    })
    .await;
    wait_for_event(&mut hub_b, "hub_b PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == a.device.id).then_some(())
    })
    .await;

    // Place B to the Right of A while connected.
    let host_w = a.device.display.physical_width_mm;
    hub_a
        .send(HubCommand::PlacePeerRelative {
            device_id: b.device.id.clone(),
            edge: Edge::Right,
            alignment: unbezel_core::Alignment::Center,
        })
        .unwrap();
    wait_until("hub_a places B on Right", || {
        let client = hub_a.client();
        let bid = b.device.id.clone();
        Box::pin(async move {
            let snap = client.snapshot().await.ok()?;
            let peer = snap.peers.iter().find(|p| p.device.id == bid)?;
            ((peer.origin_x_mm - host_w).abs() < 0.5 && !peer.layout_conflict).then_some(())
        })
    })
    .await;

    // Disconnect B -> B must remain on A's canvas as an Offline placeholder at the exact same coords!
    hub_a
        .send(HubCommand::RemovePeer {
            device_id: b.device.id.clone(),
        })
        .unwrap();
    wait_until("B remains placed offline on hub_a", || {
        let client = hub_a.client();
        let bid = b.device.id.clone();
        Box::pin(async move {
            let snap = client.snapshot().await.ok()?;
            let peer = snap.peers.iter().find(|p| p.device.id == bid)?;
            (!peer.connected
                && !peer.reachable
                && peer.availability == PeerAvailability::Offline
                && (peer.origin_x_mm - host_w).abs() < 0.5)
                .then_some(())
        })
    })
    .await;

    // Edit offline B's position via PlacePeerRelative(Left) -> persists into PersonalSpace!
    let bw = b.device.display.physical_width_mm;
    hub_a
        .send(HubCommand::PlacePeerRelative {
            device_id: b.device.id.clone(),
            edge: Edge::Left,
            alignment: unbezel_core::Alignment::Center,
        })
        .unwrap();
    wait_until("offline B moves to Left in hub_a and PersonalSpace", || {
        let client = hub_a.client();
        let bid = b.device.id.clone();
        Box::pin(async move {
            let snap = client.snapshot().await.ok()?;
            let peer = snap.peers.iter().find(|p| p.device.id == bid)?;
            ((peer.origin_x_mm + bw).abs() < 0.5 && !peer.layout_conflict).then_some(())
        })
    })
    .await;

    // Reconnect A <-> B: B receives A's offline edit automatically and sees A on its Right!
    let addr_b = b.node.local_addr().unwrap();
    let (sa2, sb2) = tokio::join!(
        a.node.connect_personal(addr_b, PersonalLink::Resume),
        b.node.accept()
    );
    let sa2 = sa2.expect("resume connect");
    let sb2 = sb2.expect("resume accept").expect("session");
    let (ra, rb) = tokio::join!(
        a.space.admit(&sa2, &a.device),
        b.space.admit(&sb2, &b.device)
    );
    ra.expect("admit A");
    rb.expect("admit B");
    hub_a
        .send(HubCommand::AddPeer {
            session: sa2,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb2,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();
    wait_until("hub_b converges to symmetric Right position for A", || {
        let client = hub_b.client();
        let aid = a.device.id.clone();
        Box::pin(async move {
            let snap = client.snapshot().await.ok()?;
            let peer = snap
                .peers
                .iter()
                .find(|p| p.device.id == aid && p.connected)?;
            ((peer.origin_x_mm - bw).abs() < 0.5 && !peer.layout_conflict).then_some(())
        })
    })
    .await;

    // Chain offline bridge-collapse: place `far` beyond `mid` on the right edge.
    let far_dev = make_desktop_device("far-node", "Far Node", Platform::Windows);
    hub_a
        .client()
        .upsert_reachable_peer(
            far_dev.clone(),
            "c".repeat(64),
            Some((2.0 * host_w, 0.0)),
            Some(Edge::Right),
        )
        .unwrap();
    let snap_chain = hub_a.client().snapshot().await.unwrap();
    let far_snap = snap_chain
        .peers
        .iter()
        .find(|p| p.device.id == far_dev.id)
        .expect("far-node present");
    assert_eq!(far_snap.seam_edge, Some(Edge::Right));
    assert!(
        far_snap.is_bridged,
        "far-node beyond empty slot must be bridged"
    );

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

// ============================================================================
// 6. Remote Display Wake (P1) & Permission / Mobile Platform Guards
// ============================================================================

#[tokio::test]
async fn remote_display_wake_over_quic_and_permission_enforcement() {
    let (a, b, sa, sb) = PairedNode::connect_lan_pair(
        "mac-wake-ctrl",
        "Mac Ctrl",
        Platform::MacOs,
        "mac-wake-target",
        "Mac Target",
        Platform::MacOs,
    )
    .await;

    let (mut hub_a, _mock_a) = a.spawn_hub_with_config(Edge::Right, |_| {});
    let (mut hub_b, _mock_b) = b.spawn_hub_with_config(Edge::Left, |cfg| {
        cfg.allow_agent = false;
        cfg.permission_policy = PermissionPolicy::default();
    });

    hub_a
        .send(HubCommand::AddPeer {
            session: sa,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();

    wait_for_event(&mut hub_a, "hub_a PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == b.device.id).then_some(())
    })
    .await;
    wait_for_event(&mut hub_b, "hub_b PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == a.device.id).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Deny input_control on target -> WakeRemoteDisplay must return user_denied.
    hub_b
        .send(HubCommand::SetPeerPolicy {
            device_id: a.device.id.clone(),
            policy: PeerAccessPolicy {
                input_control: false,
                ..PeerAccessPolicy::default()
            },
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    hub_a
        .client()
        .wake_remote_display(b.device.id.clone(), false)
        .unwrap();
    let denied = wait_for_event(&mut hub_a, "WakeDisplayResult denied", |ev| match ev {
        HubNotification::WakeDisplayResult { device_id, result } if device_id == b.device.id => {
            Some(result)
        }
        _ => None,
    })
    .await;
    assert!(!denied.awake);
    assert!(
        denied
            .error
            .as_deref()
            .is_some_and(|e| e.contains("user_denied")),
        "expected user_denied, got: {denied:?}"
    );

    // 2. Re-enable input_control, put target screen asleep, and wake it remotely!
    hub_b
        .send(HubCommand::SetPeerPolicy {
            device_id: a.device.id.clone(),
            policy: PeerAccessPolicy {
                input_control: true,
                ..PeerAccessPolicy::default()
            },
        })
        .unwrap();
    hub_b.client().set_screen_active(false).unwrap();
    let client_a = hub_a.client();
    wait_until("hub_a observes target asleep", || {
        let client_a = client_a.clone();
        let tid = b.device.id.clone();
        Box::pin(async move {
            let s = client_a.snapshot().await.ok()?;
            s.peers
                .iter()
                .find(|p| p.device.id == tid && p.availability == PeerAvailability::AsleepWakeable)
                .map(|_| ())
        })
    })
    .await;

    hub_a
        .client()
        .wake_remote_display(b.device.id.clone(), true)
        .unwrap();
    let woke = wait_for_event(&mut hub_a, "WakeDisplayResult awake", |ev| match ev {
        HubNotification::WakeDisplayResult { device_id, result } if device_id == b.device.id => {
            Some(result)
        }
        _ => None,
    })
    .await;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        assert!(woke.awake, "desktop wake_display should succeed: {woke:?}");
        assert!(woke.error.is_none());

        wait_until("hub_a observes target back online after wake", || {
            let client_a = client_a.clone();
            let tid = b.device.id.clone();
            Box::pin(async move {
                let s = client_a.snapshot().await.ok()?;
                s.peers
                    .iter()
                    .find(|p| p.device.id == tid && p.availability == PeerAvailability::Online)
                    .map(|_| ())
            })
        })
        .await;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        assert!(
            !woke.awake,
            "wake_display should report unsupported outside macOS/Windows: {woke:?}"
        );
        assert!(
            woke.error
                .as_deref()
                .is_some_and(|e| e.contains("only supported on macOS and Windows")),
            "expected platform-unsupported wake error, got: {woke:?}"
        );
    }

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

// ============================================================================
// 7. Adaptive Display Profile Permissions, Validation & Safe Restore Ack (P3)
// ============================================================================

#[tokio::test]
async fn adaptive_display_profile_permissions_and_safe_restore_ack() {
    let (a, b, sa, sb) = PairedNode::connect_lan_pair(
        "mac-disp-ctrl",
        "Mac Disp Ctrl",
        Platform::MacOs,
        "mac-disp-host",
        "Mac Disp Host",
        Platform::MacOs,
    )
    .await;

    let (mut hub_a, _mock_a) = a.spawn_hub_with_config(Edge::Right, |_| {});
    let (mut hub_b, _mock_b) = b.spawn_hub_with_config(Edge::Left, |cfg| {
        cfg.allow_agent = false;
        cfg.permission_policy = PermissionPolicy::default();
    });

    hub_a
        .send(HubCommand::AddPeer {
            session: sa,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    wait_for_event(&mut hub_a, "hub_a PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == b.device.id).then_some(())
    })
    .await;
    wait_for_event(&mut hub_b, "hub_b PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == a.device.id).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Invalid dimensions rejected locally before sending.
    hub_a
        .client()
        .set_remote_display_profile(b.device.id.clone(), 0, 0, 0, 1.0, false)
        .unwrap();
    let invalid_ack = wait_for_event(&mut hub_a, "invalid DisplayProfileChanged", |ev| match ev {
        HubNotification::DisplayProfileChanged {
            device_id,
            is_local: false,
            ack,
        } if device_id == b.device.id => Some(ack),
        _ => None,
    })
    .await;
    assert!(!invalid_ack.applied);
    assert!(
        invalid_ack
            .error
            .as_deref()
            .is_some_and(|e| e.contains("invalid_argument"))
    );

    // 2. Denied when allow_agent / screenshot is disabled on controlled side.
    hub_a
        .client()
        .set_remote_display_profile(b.device.id.clone(), 0, 1920, 1080, 1.0, false)
        .unwrap();
    let denied_ack = wait_for_event(&mut hub_a, "denied DisplayProfileChanged", |ev| match ev {
        HubNotification::DisplayProfileChanged {
            device_id,
            is_local: false,
            ack,
        } if device_id == b.device.id => Some(ack),
        _ => None,
    })
    .await;
    assert!(!denied_ack.applied);
    assert!(
        denied_ack
            .error
            .as_deref()
            .is_some_and(|e| e.contains("user_denied"))
    );

    // 3. Enable allow_agent + screenshot and test safe `restore: true` (does NOT alter host display).
    hub_b
        .send(HubCommand::SetAllowAgent { allow: true })
        .unwrap();
    hub_b
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: true,
                input: true,
                ..PermissionPolicy::default()
            },
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    hub_a
        .client()
        .set_remote_display_profile(b.device.id.clone(), 0, 0, 0, 1.0, true)
        .unwrap();
    let (ctrl_ack, local_ack) = tokio::join!(
        wait_for_event(&mut hub_a, "controller restore ack", |ev| match ev {
            HubNotification::DisplayProfileChanged {
                device_id,
                is_local: false,
                ack,
            } if device_id == b.device.id && ack.restored => Some(ack),
            _ => None,
        }),
        wait_for_event(&mut hub_b, "controlled local restore ack", |ev| match ev {
            HubNotification::DisplayProfileChanged {
                is_local: true,
                ack,
                ..
            } if ack.restored => Some(ack),
            _ => None,
        }),
    );
    assert!(ctrl_ack.applied && ctrl_ack.restored && ctrl_ack.error.is_none());
    assert!(local_ack.applied && local_ack.restored && local_ack.error.is_none());

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

// ============================================================================
// 8. Privacy Curtain Policy Enforcement & Safe Toggle (Never Locks Host)
// ============================================================================

#[tokio::test]
async fn privacy_curtain_policy_enforcement_and_safe_toggle() {
    let (a, b, sa, sb) = PairedNode::connect_lan_pair(
        "mac-priv-ctrl",
        "Mac Priv Ctrl",
        Platform::MacOs,
        "mac-priv-host",
        "Mac Priv Host",
        Platform::MacOs,
    )
    .await;

    let (mut hub_a, _mock_a) = a.spawn_hub_with_config(Edge::Right, |_| {});
    let (mut hub_b, _mock_b) = b.spawn_hub_with_config(Edge::Left, |cfg| {
        cfg.allow_privacy_curtain = false;
        cfg.lock_on_remote_disconnect = false;
    });

    hub_a
        .send(HubCommand::AddPeer {
            session: sa,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    wait_for_event(&mut hub_a, "hub_a PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == b.device.id).then_some(())
    })
    .await;
    wait_for_event(&mut hub_b, "hub_b PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == a.device.id).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Host defaults to allow_privacy_curtain == false -> remote mask request rejected cleanly.
    hub_a
        .client()
        .set_remote_privacy_curtain(
            b.device.id.clone(),
            PrivacyCurtainConfig {
                mask_display: true,
                lock_on_disconnect: false,
            },
        )
        .unwrap();
    let (ctrl_state, host_state) = tokio::join!(
        wait_for_event(&mut hub_a, "controller curtain denied", |ev| match ev {
            HubNotification::PrivacyCurtainChanged {
                device_id,
                is_local: false,
                state,
            } if device_id == b.device.id => Some(state),
            _ => None,
        }),
        wait_for_event(&mut hub_b, "host curtain denied", |ev| match ev {
            HubNotification::PrivacyCurtainChanged {
                is_local: true,
                state,
                ..
            } => Some(state),
            _ => None,
        }),
    );
    assert!(!ctrl_state.curtain_active);
    assert!(
        ctrl_state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("user_denied"))
    );
    assert!(!host_state.curtain_active);

    // 2. Sending mask_display: false, lock_on_disconnect: false returns clean inactive state.
    hub_a
        .client()
        .set_remote_privacy_curtain(
            b.device.id.clone(),
            PrivacyCurtainConfig {
                mask_display: false,
                lock_on_disconnect: false,
            },
        )
        .unwrap();
    let off_state = wait_for_event(&mut hub_a, "controller curtain off", |ev| match ev {
        HubNotification::PrivacyCurtainChanged {
            device_id,
            is_local: false,
            state,
        } if device_id == b.device.id && state.error.is_none() => Some(state),
        _ => None,
    })
    .await;
    assert!(!off_state.curtain_active);
    assert!(!off_state.lock_on_disconnect_armed);

    // 3. Updating local privacy settings reflects in HubSnapshot (keep lock_on_remote_disconnect=false!).
    hub_b.client().set_privacy_settings(true, false).unwrap();
    let snap_b = hub_b.client().snapshot().await.unwrap();
    assert!(snap_b.allow_privacy_curtain);
    assert!(!snap_b.lock_on_remote_disconnect);
    hub_b.client().set_privacy_settings(false, false).unwrap();

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

// ============================================================================
// 9. Reusable WanRelayClient: URI/Secret + Live RelayServer Presence/Dial/P2P
// ============================================================================

async fn wait_ready_and_peer(handle: &mut unbezel_runtime::WanRelayHandle, expected_fp: &str) {
    timeout(Duration::from_secs(10), async {
        let mut ready = false;
        let mut sees_peer = false;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                WanRelayEvent::StatusChanged(st) if st.state == WanRelayConnectionState::Ready => {
                    ready = true;
                }
                WanRelayEvent::ReachabilityChanged(peers)
                    if peers.iter().any(|p| {
                        p.fingerprint == expected_fp && p.status == WanPeerStatus::Reachable
                    }) =>
                {
                    sees_peer = true;
                }
                _ => {}
            }
            if ready && sees_peer {
                return;
            }
        }
        panic!("wan relay event channel closed before ready");
    })
    .await
    .expect("timed out waiting for presence Ready + peer reachability");
}

async fn wait_relayed_session(handle: &mut unbezel_runtime::WanRelayHandle) -> PeerSession {
    while let Some(ev) = handle.events.recv().await {
        if let WanRelayEvent::SessionEstablished {
            session, via_p2p, ..
        } = ev
        {
            assert!(!via_p2p);
            return *session;
        }
    }
    panic!("closed before SessionEstablished");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wan_relay_client_uri_secret_presence_dial_and_p2p_e2e() {
    // Part A: URI parsing, secret redaction, atomic save + 0600 permissions, error mapping.
    let tmp = tempfile::tempdir().unwrap();
    let pin = "0123456789abcdef".repeat(4);
    let token = "wan-relay-e2e-secret-token-xyz";
    let uri = format!("unbezel-relay://relay.example.com:44781?pin={pin}&token={token}&name=Tokyo");
    let mut cfg = WanRelayConfig::default();
    let mut secret = WanRelaySecret::default();
    let parsed = apply_relay_uri(&mut cfg, &mut secret, &uri).expect("apply URI");
    assert_eq!(parsed.control_addr, "relay.example.com:44781");
    assert_eq!(cfg.node_name, "Tokyo");
    assert_eq!(secret.token(), token);
    assert!(
        !format!("{secret:?}").contains(token),
        "WanRelaySecret Debug must redact token"
    );
    assert_eq!(
        redact_relay_secret(&format!("auth failed with {token}"), token),
        "auth failed with [REDACTED]"
    );
    assert!(format_relay_error("HTTP 401 unauthorized").contains("凭据"));
    let roundtrip = format_relay_uri(&cfg, &secret).expect("format URI");
    assert!(roundtrip.starts_with("unbezel-relay://relay.example.com:44781?"));

    let secret_path = tmp.path().join("relay-secret.json");
    secret
        .save_to_path(&secret_path)
        .expect("atomic save secret");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&secret_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "secret file must enforce mode 0600 on Unix");
    }
    let loaded_secret = WanRelaySecret::load_from_path(&secret_path).expect("load secret");
    assert_eq!(loaded_secret.token(), token);

    // Part B: Full live in-process RelayServer presence, probe, on-demand dial + auto-answer + P2P!
    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 1,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: None,
        account_tokens: vec![(1, token.to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .unwrap();

    let (alice, bob, sa, sb) = PairedNode::connect_lan_pair(
        "alice-wan",
        "Alice Mac",
        Platform::MacOs,
        "bob-wan",
        "Bob Win",
        Platform::Windows,
    )
    .await;
    sa.close("retire LAN");
    sb.close("retire LAN");
    alice.node.close("retire LAN");
    bob.node.close("retire LAN");

    let live_cfg = WanRelayConfig {
        enabled: true,
        mode: "custom".to_owned(),
        control_addr: server.control_addr().to_string(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
        node_name: "Local Test Relay".to_owned(),
        on_demand_only: true,
        sync_clipboard_over_wan: false,
        auto_upgrade_lan: true,
        enable_p2p: true,
    };
    let live_secret = WanRelaySecret::new(token).unwrap();

    let mut relay_a = WanRelayClient::spawn(
        alice.device.clone(),
        alice.identity.clone(),
        alice.space.clone(),
        live_cfg.clone(),
        live_secret.clone(),
    );
    let mut relay_b = WanRelayClient::spawn(
        bob.device.clone(),
        bob.identity.clone(),
        bob.space.clone(),
        live_cfg,
        live_secret,
    );

    let alice_fp = alice.identity.fingerprint().full_hex();
    let bob_fp = bob.identity.fingerprint().full_hex();

    // Wait for both clients to reach Ready and discover each other on presence!
    tokio::join!(
        wait_ready_and_peer(&mut relay_a, &bob_fp),
        wait_ready_and_peer(&mut relay_b, &alice_fp),
    );

    // Probe connectivity against the live relay server.
    relay_a.client.probe_endpoint(None).unwrap();
    let probe = timeout(Duration::from_secs(8), async {
        while let Some(ev) = relay_a.events.recv().await {
            if let WanRelayEvent::ProbeFinished { report, .. } = ev {
                return report;
            }
        }
        panic!("closed before probe");
    })
    .await
    .expect("probe timed out");
    assert!(
        probe.tls_ok && probe.auth_ok && probe.udp_ok,
        "probe failed: {probe:?}"
    );

    // On-demand dial from Alice -> Bob auto-answers via presence SSE IncomingRendezvous!
    relay_a.client.dial_peer(bob_fp.clone(), true).unwrap();
    let (sess_a, sess_b) = timeout(Duration::from_secs(15), async {
        tokio::join!(
            wait_relayed_session(&mut relay_a),
            wait_relayed_session(&mut relay_b)
        )
    })
    .await
    .expect("timed out waiting for relayed SessionEstablished");

    assert!(sess_a.via_relay());
    assert!(sess_b.via_relay());
    assert!(
        sess_a.relay_peer_observed_ip().is_some(),
        "initiator relay lease must include relay-attested peer observed IP"
    );
    assert!(
        sess_b.relay_peer_observed_ip().is_some(),
        "responder incoming_rendezvous SSE must include relay-attested peer observed IP"
    );
    let sym_v2_a = sess_a
        .negotiated_capabilities()
        .contains(unbezel_proto::ControlCapabilities::WAN_P2P_SYMMETRIC_V2);
    let sym_v2_b = sess_b
        .negotiated_capabilities()
        .contains(unbezel_proto::ControlCapabilities::WAN_P2P_SYMMETRIC_V2);
    assert!(
        sym_v2_a && sym_v2_b,
        "both relay peers must negotiate WAN_P2P_SYMMETRIC_V2"
    );
    let secret_a = sess_a
        .export_p2p_v2_secret()
        .expect("relay session A must export TLS 1.3 P2P v2 secret");
    let secret_b = sess_b
        .export_p2p_v2_secret()
        .expect("relay session B must export TLS 1.3 P2P v2 secret");
    assert_eq!(
        secret_a, secret_b,
        "both relay peers must derive identical TLS 1.3 P2P v2 secrets"
    );
    let relay_udp_addr = server.udp_addrs()[0];

    // Confirm relayed session installation (mirrors Hub PeerConnected -> mark_peer_connected),
    // then notify P2P readiness and bridge P2pSignalOutbound between Alice and Bob -> DirectWan upgrade!
    relay_a
        .client
        .mark_peer_connected(bob_fp.clone(), sess_a.connection_path())
        .unwrap();
    relay_b
        .client
        .mark_peer_connected(alice_fp.clone(), sess_b.connection_path())
        .unwrap();
    relay_a
        .client
        .notify_p2p_ready(bob.device.id.clone(), bob_fp.clone(), relay_udp_addr)
        .unwrap();
    relay_b
        .client
        .notify_p2p_ready(alice.device.id.clone(), alice_fp.clone(), relay_udp_addr)
        .unwrap();

    let (p2p_a, p2p_b, rec_a, rec_b) = timeout(Duration::from_secs(15), async {
        let mut got_a: Option<PeerSession> = None;
        let mut got_b: Option<PeerSession> = None;
        let mut rec_a: Option<unbezel_runtime::P2pAttemptRecord> = None;
        let mut rec_b: Option<unbezel_runtime::P2pAttemptRecord> = None;
        while got_a.is_none() || got_b.is_none() || rec_a.is_none() || rec_b.is_none() {
            tokio::select! {
                Some(ev) = relay_a.events.recv() => {
                    match ev {
                        WanRelayEvent::P2pSignalOutbound { signal, .. } => {
                            relay_b
                                .client
                                .handle_p2p_signal(
                                    alice.device.id.clone(),
                                    alice_fp.clone(),
                                    Some(relay_udp_addr),
                                    sym_v2_b,
                                    sess_b.relay_peer_observed_ip(),
                                    sym_v2_b.then(|| unbezel_transport::P2pV2Secret::new(secret_b)),
                                    signal,
                                )
                                .unwrap();
                        }
                        WanRelayEvent::P2pAttemptRecorded(rec) => {
                            rec_a = Some(*rec);
                        }
                        WanRelayEvent::SessionEstablished { session, via_p2p: true, .. } => {
                            got_a = Some(*session);
                        }
                        _ => {}
                    }
                }
                Some(ev) = relay_b.events.recv() => {
                    match ev {
                        WanRelayEvent::P2pSignalOutbound { signal, .. } => {
                            relay_a
                                .client
                                .handle_p2p_signal(
                                    bob.device.id.clone(),
                                    bob_fp.clone(),
                                    Some(relay_udp_addr),
                                    sym_v2_a,
                                    sess_a.relay_peer_observed_ip(),
                                    sym_v2_a.then(|| unbezel_transport::P2pV2Secret::new(secret_a)),
                                    signal,
                                )
                                .unwrap();
                        }
                        WanRelayEvent::P2pAttemptRecorded(rec) => {
                            rec_b = Some(*rec);
                        }
                        WanRelayEvent::SessionEstablished { session, via_p2p: true, .. } => {
                            got_b = Some(*session);
                        }
                        _ => {}
                    }
                }
            }
        }
        (
            got_a.unwrap(),
            got_b.unwrap(),
            rec_a.unwrap(),
            rec_b.unwrap(),
        )
    })
    .await
    .expect("timed out waiting for DirectWan P2P upgrade");

    assert_eq!(p2p_a.connection_path(), ConnectionPath::DirectWan);
    assert_eq!(p2p_b.connection_path(), ConnectionPath::DirectWan);
    for rec in [&rec_a, &rec_b] {
        assert_eq!(rec.outcome, unbezel_runtime::P2pAttemptOutcome::Succeeded);
        assert!(rec.strategy.is_some());
        assert!(rec.path_kind.is_some());
        assert!(rec.peer_supports_symmetric_v2);
        assert!(rec.has_verified_peer_ipv4);
        assert!(rec.has_symmetric_v2_secret);
        assert!(rec.local_v4_candidates > 0 || rec.local_v6_candidates > 0);
    }

    p2p_a.close("done");
    p2p_b.close("done");
    sess_a.close("done");
    sess_b.close("done");
    relay_a.shutdown().await;
    relay_b.shutdown().await;
    server.shutdown().await;
}

// ============================================================================
// 10. IPC SetWorkspaceMode, WakeDisplay & Dormant Peer Filtering
// ============================================================================

#[tokio::test]
async fn ipc_workspace_mode_wake_and_dormant_peer_filtering() {
    let (a, b, sa, sb) = PairedNode::connect_lan_pair(
        "mac-ipc-a",
        "Mac IPC A",
        Platform::MacOs,
        "mac-ipc-b",
        "Mac IPC B",
        Platform::MacOs,
    )
    .await;

    let (mut hub_a, _mock_a) = a.spawn_hub_with_config(Edge::Right, |_| {});
    let (mut hub_b, _mock_b) = b.spawn_hub_with_config(Edge::Left, |_| {});

    hub_a
        .send(HubCommand::AddPeer {
            session: sa,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub_b
        .send(HubCommand::AddPeer {
            session: sb,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();
    wait_for_event(&mut hub_a, "hub_a PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == b.device.id).then_some(())
    })
    .await;
    wait_for_event(&mut hub_b, "hub_b PeerConnected", |ev| {
        matches!(ev, HubNotification::PeerConnected(s) if s.device.id == a.device.id).then_some(())
    })
    .await;

    // Also register a dormant WAN peer on hub_a.
    let dormant = make_desktop_device("dormant-ipc", "Dormant IPC", Platform::Windows);
    hub_a
        .client()
        .upsert_reachable_peer(dormant.clone(), "e".repeat(64), None, Some(Edge::Left))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let state = Arc::new(DaemonControlState::new(a.device.clone(), true, None));
    *state.active_hub.write().await = Some(hub_a.client());

    let ctl_path = a.dir.path().join("control.json");
    let _ipc_guard = start_ipc_server(Arc::clone(&state), 0, ctl_path.clone())
        .await
        .expect("start ipc server");
    let caller = CallerIdentity {
        caller_id: "cli:workspace-ipc-test".to_owned(),
        kind: CallerKind::Cli,
        label: Some("workspace-ipc-test".to_owned()),
    };

    // 1. IpcCommand::Peers must only list live connected peers (dormant filtered out).
    let peers_val = call_daemon_as(IpcCommand::Peers, caller.clone(), Some(&ctl_path))
        .await
        .expect("ipc peers");
    let peers_arr = peers_val
        .get("peers")
        .and_then(|v| v.as_array())
        .expect("peers array");
    assert_eq!(peers_arr.len(), 1);
    let first: HubPeerSnapshot = serde_json::from_value(peers_arr[0].clone()).unwrap();
    assert_eq!(first.device.id, b.device.id);
    assert!(first.connected);

    // 2. IpcCommand::SetWorkspaceMode updates DeskHubRuntime workspace_mode.
    let mode_resp = call_daemon_as(
        IpcCommand::SetWorkspaceMode {
            mode: "portable".to_owned(),
        },
        caller.clone(),
        Some(&ctl_path),
    )
    .await
    .expect("ipc set workspace mode");
    assert_eq!(
        mode_resp.get("ok").and_then(serde_json::Value::as_bool),
        Some(true)
    );
    let snap = hub_a.client().snapshot().await.unwrap();
    assert_eq!(snap.workspace_mode, WorkspaceMode::Portable);

    // 3. IpcCommand::WakeDisplay dispatches cleanly to remote peer.
    let wake_resp = call_daemon_as(
        IpcCommand::WakeDisplay {
            target: b.device.id.to_string(),
            slide_in: false,
        },
        caller,
        Some(&ctl_path),
    )
    .await
    .expect("ipc wake display");
    assert_eq!(
        wake_resp.get("ok").and_then(serde_json::Value::as_bool),
        Some(true)
    );
    let wake_res = wait_for_event(&mut hub_a, "WakeDisplayResult via IPC", |ev| match ev {
        HubNotification::WakeDisplayResult { device_id, result } if device_id == b.device.id => {
            Some(result)
        }
        _ => None,
    })
    .await;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        assert!(
            wake_res.awake,
            "desktop wake_display should succeed: {wake_res:?}"
        );
        assert!(wake_res.error.is_none());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        assert!(
            !wake_res.awake,
            "wake_display should report unsupported outside macOS/Windows: {wake_res:?}"
        );
        assert!(
            wake_res
                .error
                .as_deref()
                .is_some_and(|e| e.contains("only supported on macOS and Windows")),
            "expected platform-unsupported wake error, got: {wake_res:?}"
        );
    }

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

#[tokio::test]
async fn unplaced_peer_without_authoritative_geometry_is_not_auto_signed_and_if_current_unconnected_verifies_admission()
 {
    let mac_dir = tempfile::tempdir().unwrap();
    let win_dir = tempfile::tempdir().unwrap();
    let id_mac = NodeIdentity::generate("mac-guard").unwrap();
    let id_win = NodeIdentity::generate("win-guard").unwrap();
    let fp_mac = id_mac.fingerprint().full_hex();
    let fp_win = id_win.fingerprint().full_hex();

    let mac_dev = DeviceInfo::new(
        DeviceId::new("mac-guard"),
        "MacGuard",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec {
            pixel_width: 1512,
            pixel_height: 982,
            physical_width_mm: 344.0,
            physical_height_mm: 222.0,
            scale_factor: 2.0,
        },
        DeviceCapabilities::desktop_full(),
    );
    // Deliberately much wider than platform fallback (~531mm) to verify guessed dimensions are
    // never committed as automatic signed coordinates.
    let win_dev = DeviceInfo::new(
        DeviceId::new("win-guard"),
        "WinGuard",
        Platform::Windows,
        DeviceRole::Control,
        DisplaySpec {
            pixel_width: 3840,
            pixel_height: 2160,
            physical_width_mm: 697.0,
            physical_height_mm: 392.0,
            scale_factor: 1.5,
        },
        DeviceCapabilities::desktop_full(),
    );

    let space_mac = PersonalSpace::open(mac_dir.path().join("space.json"), id_mac.clone()).unwrap();
    let space_win = PersonalSpace::open(win_dir.path().join("space.json"), id_win.clone()).unwrap();
    let trust_mac = TrustStore::allow_pairing_tofu();
    let trust_win = TrustStore::allow_pairing_tofu();
    let cfg = QuicConfig {
        heartbeat_interval: Duration::from_millis(200),
        idle_timeout: Duration::from_secs(6),
        ..QuicConfig::app_listener()
    };
    let node_mac = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        mac_dev.clone(),
        id_mac,
        trust_mac,
        cfg.clone(),
    )
    .unwrap();
    let node_win = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        win_dev.clone(),
        id_win,
        trust_win,
        cfg,
    )
    .unwrap();

    // Pair roster only (do NOT add sessions to hubs yet; close sessions immediately after admit
    // so neither side gossips geometry yet).
    let (sa, sb) = tokio::join!(
        node_mac.connect_personal(node_win.local_addr().unwrap(), PersonalLink::Pair),
        node_win.accept(),
    );
    let sa = sa.expect("mac connect");
    let sb = sb.expect("win accept").expect("win session");
    tokio::try_join!(
        space_mac.admit(&sa, &mac_dev),
        space_win.admit(&sb, &win_dev),
    )
    .expect("pair admit");
    // Wait briefly for `follow` to publish initial empty/roster state, verifying `peer_published_revision`.
    let pub_ok = timeout(Duration::from_secs(3), async {
        loop {
            if space_mac.peer_published_revision(&fp_win) == Some(space_mac.workspace_revision()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        pub_ok,
        "PersonalSpace::follow must confirm published revision for live peer"
    );
    sa.close("drop before geometry");
    sb.close("drop before geometry");
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Spawn Mac's hub while Win is offline and has NO authoritative geometry in PersonalSpace.
    let (_mock, bundle) = MockPlatform::create();
    let (services, rx) = split_platform_bundle(bundle).unwrap();
    let mut hub_cfg = HubConfig::new(Edge::Right, mac_dir.path().to_owned());
    hub_cfg.personal_space = Some(space_mac.clone());
    hub_cfg.poll_local_clipboard = false;
    hub_cfg.local_fingerprint = fp_mac.clone();
    let mut hub_mac = DeskHubRuntime::spawn(mac_dev.clone(), services, rx, hub_cfg).unwrap();
    let initial_layout_rev = space_mac.workspace_revision().1;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 1. Because Win lacks authoritative geometry, Mac MUST NOT auto-sign guessed coordinates!
    assert_eq!(
        space_mac.workspace_revision().1,
        initial_layout_rev,
        "must not auto-sign coordinates from guessed fallback display dimensions"
    );
    let snap = hub_mac.client().snapshot().await.unwrap();
    let win_offline = snap
        .peers
        .iter()
        .find(|p| p.fingerprint.eq_ignore_ascii_case(&fp_win))
        .expect("win offline placeholder present");
    assert_eq!(win_offline.generation, 0);
    assert_eq!(win_offline.availability, PeerAvailability::Offline);

    // 2. Generation-0 `IfCurrent` MUST be rejected (even for a valid offline layout edit).
    hub_mac
        .client()
        .send(HubCommand::IfCurrent {
            device: win_offline.device.id.clone(),
            generation: 0,
            command: Box::new(HubCommand::UpdateDevicePosition {
                device_id: win_offline.device.id.clone(),
                origin_x_mm: 500.0,
                origin_y_mm: 10.0,
            }),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        space_mac.workspace_revision().1,
        initial_layout_rev,
        "IfCurrent with generation=0 must be rejected"
    );

    // 3. `IfCurrentUnconnected` MUST reject mismatched inner target, mismatched fingerprint, and
    //    stale admission IDs, and MUST succeed with exact matching identity.
    let admission = space_mac
        .member_admission(&fp_win)
        .expect("win active admission");
    hub_mac
        .client()
        .send(HubCommand::IfCurrentUnconnected {
            device: win_offline.device.id.clone(),
            fingerprint: fp_win.clone(),
            admission: "stale-admission-id".to_owned(),
            command: Box::new(HubCommand::UpdateDevicePosition {
                device_id: win_offline.device.id.clone(),
                origin_x_mm: 500.0,
                origin_y_mm: 10.0,
            }),
        })
        .unwrap();
    hub_mac
        .client()
        .send(HubCommand::IfCurrentUnconnected {
            device: win_offline.device.id.clone(),
            fingerprint: fp_win.clone(),
            admission: admission.clone(),
            command: Box::new(HubCommand::UpdateDevicePosition {
                device_id: DeviceId::new("some-other-device"),
                origin_x_mm: 500.0,
                origin_y_mm: 10.0,
            }),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        space_mac.workspace_revision().1,
        initial_layout_rev,
        "IfCurrentUnconnected must reject stale admission and mismatched inner target"
    );

    hub_mac
        .client()
        .send(HubCommand::IfCurrentUnconnected {
            device: win_offline.device.id.clone(),
            fingerprint: fp_win.clone(),
            admission,
            command: Box::new(HubCommand::UpdateDevicePosition {
                device_id: win_offline.device.id.clone(),
                origin_x_mm: 400.0,
                origin_y_mm: 20.0,
            }),
        })
        .unwrap();
    let moved = wait_for_event(
        &mut hub_mac,
        "offline move via IfCurrentUnconnected",
        |ev| {
            if let HubNotification::LayoutChanged(peers) = ev {
                peers.into_iter().find(|p| {
                    p.fingerprint.eq_ignore_ascii_case(&fp_win)
                        && (p.origin_x_mm - 400.0).abs() < 1.0
                        && (p.origin_y_mm - 20.0).abs() < 1.0
                })
            } else {
                None
            }
        },
    )
    .await;
    assert!((moved.origin_x_mm - 400.0).abs() < 1.0);
    assert!(!moved.layout_conflict);

    let _ = hub_mac.shutdown().await;
    node_mac.close("done");
    node_win.close("done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wan_relay_client_cross_relay_pair_discoverable_toggle_and_workspace_relay_gossip_e2e() {
    use unbezel_runtime::personal::WorkspaceRelayInput;

    // Unified personal clipboard behavior defaults `sync_clipboard_over_wan` to `true`.
    assert!(
        WanRelayConfig::default().sync_clipboard_over_wan,
        "WanRelayConfig::default().sync_clipboard_over_wan must default to true"
    );

    let tok_team = "wan-e2e-team-token-111";
    let tok_other = "wan-e2e-other-token-222";
    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: None,
        workers: 1,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 300,
        admin_token: None,
        account_tokens: vec![(1, tok_team.to_owned()), (2, tok_other.to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .unwrap();

    let alice = PairedNode::new("alice-xpair", "Alice Studio", Platform::MacOs);
    let bob = PairedNode::new("bob-xpair", "Bob Workstation", Platform::Windows);
    let eve = PairedNode::new("eve-xpair", "Eve Foreign", Platform::Linux);
    let carol = PairedNode::new("carol-gossip", "Carol Laptop", Platform::MacOs);
    alice.node.close("no lan");
    bob.node.close("no lan");
    eve.node.close("no lan");

    let alice_fp = alice.identity.fingerprint().full_hex();
    let bob_fp = bob.identity.fingerprint().full_hex();
    let eve_fp = eve.identity.fingerprint().full_hex();
    let carol_fp = carol.identity.fingerprint().full_hex();

    let base_cfg = WanRelayConfig {
        enabled: true,
        mode: "custom".to_owned(),
        control_addr: server.control_addr().to_string(),
        tls_sha256_pin: server.tls_sha256_hex().to_owned(),
        node_name: "Overlay Relay".to_owned(),
        on_demand_only: true,
        sync_clipboard_over_wan: true,
        auto_upgrade_lan: true,
        enable_p2p: false,
    };

    let mut relay_a = WanRelayClient::spawn(
        alice.device.clone(),
        alice.identity.clone(),
        alice.space.clone(),
        base_cfg.clone(),
        WanRelaySecret::new(tok_team).unwrap(),
    );
    let mut relay_b = WanRelayClient::spawn(
        bob.device.clone(),
        bob.identity.clone(),
        bob.space.clone(),
        base_cfg.clone(),
        WanRelaySecret::new(tok_team).unwrap(),
    );
    let relay_eve = WanRelayClient::spawn(
        eve.device.clone(),
        eve.identity.clone(),
        eve.space.clone(),
        base_cfg.clone(),
        WanRelaySecret::new(tok_other).unwrap(),
    );

    // 1. Same-account unpaired discovery surfaces `bob` to `alice` while keeping `eve` isolated.
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(WanRelayEvent::DiscoveredPeersChanged(list)) = relay_a.events.recv().await {
                assert!(
                    !list.iter().any(|p| p.fingerprint == eve_fp),
                    "foreign account peer must never leak into discovered_peers"
                );
                if list
                    .iter()
                    .any(|p| p.fingerprint == bob_fp && p.name == "Bob Workstation")
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("alice must discover bob over same-account relay presence");

    // 2. Toggling `set_discoverable(false)` hides `bob` from unpaired discovery; re-enabling
    //    restores `bob`.
    relay_b.client.set_discoverable(false).unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(WanRelayEvent::DiscoveredPeersChanged(list)) = relay_a.events.recv().await
                && !list.iter().any(|p| p.fingerprint == bob_fp)
            {
                break;
            }
        }
    })
    .await
    .expect("set_discoverable(false) must withdraw peer from unpaired discovery");

    relay_b.client.set_discoverable(true).unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(WanRelayEvent::DiscoveredPeersChanged(list)) = relay_a.events.recv().await
                && list.iter().any(|p| p.fingerprint == bob_fp)
            {
                break;
            }
        }
    })
    .await
    .expect("set_discoverable(true) must re-advertise peer");

    // 3. Cross-relay `pair_peer` emits `IncomingPairRequest` on Bob WITHOUT auto-admitting, then
    //    completes bilateral admission once Bob explicitly calls `space.admit`.
    relay_a.client.pair_peer(bob_fp.clone()).unwrap();
    let incoming_sess = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(WanRelayEvent::IncomingPairRequest {
                fingerprint,
                session,
            }) = relay_b.events.recv().await
            {
                assert_eq!(fingerprint, alice_fp);
                return *session;
            }
        }
    })
    .await
    .expect("bob must receive IncomingPairRequest");
    assert!(
        !bob.space.joined(),
        "IncomingPairRequest must NEVER auto-admit into PersonalSpace"
    );
    assert_eq!(incoming_sess.personal_link(), Some(PersonalLink::Pair));

    let (admit_b, sess_a) = timeout(Duration::from_secs(15), async {
        tokio::join!(
            bob.space.admit(&incoming_sess, &bob.device),
            wait_relayed_session(&mut relay_a),
        )
    })
    .await
    .expect("cross-relay pair admission must complete");
    admit_b.expect("bob admit");
    assert!(alice.space.joined() && bob.space.joined());
    assert!(sess_a.via_relay() && incoming_sess.via_relay());

    // 4. Spawn Carol's `WanRelayClient` with untouched default (disabled, no token) BEFORE Carol
    //    joins, pair Carol with Bob over LAN, then commit workspace relay on Alice -> verify
    //    `Alice -> Bob -> Carol` mTLS gossip automatically wakes Carol's `WanRelayClient` via
    //    `PersonalSpaceWatcher` and connects Carol to the relay!
    let mut relay_c = WanRelayClient::spawn(
        carol.device.clone(),
        carol.identity.clone(),
        carol.space.clone(),
        WanRelayConfig::default(),
        WanRelaySecret::default(),
    );
    let bob_lan = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        bob.device.clone(),
        bob.identity.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::app_listener(),
    )
    .unwrap();
    let (sc, sb_lan) = tokio::join!(
        carol
            .node
            .connect_personal(bob_lan.local_addr().unwrap(), PersonalLink::Pair),
        bob_lan.accept(),
    );
    let sc = sc.expect("carol connect bob");
    let sb_lan = sb_lan.expect("bob accept carol").expect("session");
    tokio::try_join!(
        carol.space.admit(&sc, &carol.device),
        bob.space.admit(&sb_lan, &bob.device),
    )
    .expect("carol-bob lan pair");

    // Alice commits workspace relay -> gossips over `sess_a <-> incoming_sess` to Bob, and Bob
    // forwards over `sb_lan <-> sc` to Carol!
    alice
        .space
        .set_workspace_relay(WorkspaceRelayInput {
            enabled: true,
            mode: "custom".to_owned(),
            control_addr: base_cfg.control_addr.clone(),
            tls_sha256_pin: base_cfg.tls_sha256_pin.clone(),
            node_name: "Overlay Relay".to_owned(),
            enable_p2p: false,
            bearer_token: Some(tok_team.to_owned()),
            clear_token: false,
        })
        .expect("set workspace relay on alice");

    wait_ready_and_peer(&mut relay_c, &alice_fp).await;
    let snap_c = relay_c.client.snapshot().await.unwrap();
    assert!(snap_c.workspace_synced);
    assert!(snap_c.has_token);
    assert_eq!(snap_c.config.control_addr, base_cfg.control_addr);
    assert!(
        snap_c
            .peers
            .iter()
            .any(|p| p.fingerprint == alice_fp && p.status == WanPeerStatus::Reachable)
    );
    let snap_a = relay_a.client.snapshot().await.unwrap();
    assert!(
        !snap_a
            .discovered_peers
            .iter()
            .any(|p| p.fingerprint == carol_fp),
        "joined workspace member carol must appear in reachability, not unpaired discovered_peers"
    );

    sc.close("done");
    sb_lan.close("done");
    bob_lan.close("done");
    carol.node.close("done");
    sess_a.close("done");
    incoming_sess.close("done");
    relay_a.shutdown().await;
    relay_b.shutdown().await;
    relay_c.shutdown().await;
    relay_eve.shutdown().await;
    server.shutdown().await;
}
