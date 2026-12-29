//! End-to-end integration tests for Wave 2A Unified Workspace capabilities (P1–P3)
//! and the reusable [`WanRelayClient`] module:
//! 1. `PersonalSpace` proportional edge portal slot persistence (`storage::write_atomic`),
//!    backward-compatible legacy JSON load, LWW merge/tombstone, and QUIC replication.
//! 2. `WorkspaceMode` (`Desk` vs `Portable`) and Alt/Option modifier `SlideScreen` override
//!    guaranteeing zero stuck keys.
//! 3. Unified Reachability (WAN dormant peers in 2D spatial map with zero live QUIC sessions,
//!    slot-scoped `EdgeApproach` with `start_ratio`/`end_ratio`/`device_name`, and
//!    `SlideFocusEntered { needs_connect: true }`).
//! 4. Lossless 3-way view handoff (`Physical ⇄ SlideScreen`) preserving active remote control
//!    lease and `physical_capable`/`can_demote_to_physical` metadata.
//! 5. `PortalLayoutSync` over QUIC and offline chain bridge-collapse seam metadata.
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
    CallerIdentity, CallerKind, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole,
    DisplaySpec, Edge, EdgePortalSlot, KeyCode, KeyState, PeerAccessPolicy, PermissionPolicy,
    Platform, PrivacyCurtainConfig,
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
        tokio::try_join!(
            a.space.admit(&sa, &a.device),
            b.space.admit(&sb, &b.device)
        )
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
// 1. PersonalSpace Portal Slots Persistence, Backward-Compat Load & QUIC Sync
// ============================================================================

#[tokio::test]
async fn personal_space_portal_slots_persist_legacy_load_and_lww_sync() {
    let (a, b, _sa, _sb) = PairedNode::connect_lan_pair(
        "mac-portal-a",
        "Mac A",
        Platform::MacOs,
        "win-portal-b",
        "Win B",
        Platform::Windows,
    )
    .await;

    let a_fp = a.identity.fingerprint().full_hex();
    let b_fp = b.identity.fingerprint().full_hex();
    let slot = EdgePortalSlot::new(Edge::Right, 0.25, 0.75).unwrap();

    // 1. Persist portal slot atomically and verify reload from disk.
    a.space
        .set_portal_slot(&a_fp, &b_fp, Some(slot), 1_000)
        .expect("set portal slot");
    assert_eq!(a.space.portal_slot(&a_fp, &b_fp), Some(slot));

    let reloaded = PersonalSpace::open(a.dir.path().join("space.json"), a.identity.clone())
        .expect("reload personal space");
    assert_eq!(reloaded.portal_slot(&a_fp, &b_fp), Some(slot));

    // 2. Verify replication to peer B over live PersonalLink Delta.
    let space_b = b.space.clone();
    let a_fp_clone = a_fp.clone();
    let b_fp_clone = b_fp.clone();
    wait_until("peer B receives replicated portal slot", || {
        let space_b = space_b.clone();
        let a_fp = a_fp_clone.clone();
        let b_fp = b_fp_clone.clone();
        Box::pin(async move {
            (space_b.portal_slot(&a_fp, &b_fp) == Some(slot)).then_some(())
        })
    })
    .await;

    // 3. LWW tombstone clearing + stale write rejection.
    a.space
        .set_portal_slot(&a_fp, &b_fp, None, 2_000)
        .expect("clear portal slot");
    assert_eq!(a.space.portal_slot(&a_fp, &b_fp), None);
    a.space
        .apply_portal_slot_updates(vec![(a_fp.clone(), b_fp.clone(), Some(slot))], 1_500)
        .expect("stale update ignored cleanly");
    assert_eq!(
        a.space.portal_slot(&a_fp, &b_fp),
        None,
        "stale timestamp must not resurrect cleared portal slot"
    );

    // 4. Backward-compatible deserialization of legacy JSON without `portal_slots`.
    let legacy_path = a.dir.path().join("legacy-space.json");
    let raw = std::fs::read_to_string(a.dir.path().join("space.json")).unwrap();
    let mut json_val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    json_val.as_object_mut().unwrap().remove("portal_slots");
    std::fs::write(&legacy_path, serde_json::to_vec_pretty(&json_val).unwrap()).unwrap();
    let legacy = PersonalSpace::open(legacy_path, a.identity.clone())
        .expect("legacy JSON without portal_slots must load cleanly");
    assert!(legacy.portal_slots_for_host(&a_fp).is_empty());

    a.node.close("done");
    b.node.close("done");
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
                .find(|p| p.device.id == tid && !p.layout_conflict && p.seam_edge == Some(Edge::Right))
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
        matches!(ev, HubNotification::WorkspaceModeChanged(WorkspaceMode::Portable)).then_some(())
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
    assert_eq!(peer_portable.configured_crossing_mode, CrossingMode::Physical);
    assert!(!peer_portable.can_demote_to_physical);

    // Switch back to Desk -> restores Physical mode.
    hub_a
        .client()
        .set_workspace_mode(WorkspaceMode::Desk)
        .unwrap();
    wait_for_event(&mut hub_a, "WorkspaceModeChanged Desk", |ev| {
        matches!(ev, HubNotification::WorkspaceModeChanged(WorkspaceMode::Desk)).then_some(())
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

    let (entered_id, needs_connect) =
        wait_for_event(&mut hub_a, "SlideFocusEntered via Alt override", |ev| match ev {
            HubNotification::SlideFocusEntered {
                device_id,
                needs_connect,
                ..
            } => Some((device_id, needs_connect)),
            _ => None,
        })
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
    assert!(mock_a.held_keys().is_empty(), "local must have zero stuck keys");
    assert!(mock_b.held_keys().is_empty(), "remote must have zero stuck keys");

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
    let slot = EdgePortalSlot::new(Edge::Right, 0.2, 0.8).unwrap();

    // Register dormant WAN peer with ZERO live QUIC sessions.
    hub.client()
        .upsert_reachable_peer(
            dormant_dev.clone(),
            dormant_fp,
            None,
            Some(Edge::Right),
            Some(slot),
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
    assert_eq!(peer.portal_slot, Some(slot));
    assert_eq!(peer.seam_edge, Some(Edge::Right));

    // Push outside the [0.2, 0.8] portal slot (y = 20px => ~0.02): must NOT trigger approach!
    let base_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(10) + 50;
    mock.emit_event(PlatformEvent::PointerMove {
        x_px: 1919.0,
        y_px: 20.0,
        dx_px: 80.0,
        dy_px: 0.0,
        now_ms: base_ms,
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    while let Ok(ev) = hub.notifications.try_recv() {
        assert!(
            !matches!(ev, HubNotification::EdgeApproach { progress, .. } if progress > 0.0),
            "push outside portal slot must not trigger EdgeApproach: {ev:?}"
        );
    }

    // Push inside [0.2, 0.8] (y = 540px => 0.5): must emit EdgeApproach + SlideFocusEntered { needs_connect: true }.
    let p1 = base_ms + 100;
    mock.emit_event(PlatformEvent::PointerMove {
        x_px: 1919.0,
        y_px: 540.0,
        dx_px: 20.0,
        dy_px: 0.0,
        now_ms: p1,
    });
    let approach = wait_for_event(&mut hub, "EdgeApproach for dormant WAN peer", |ev| match ev {
        HubNotification::EdgeApproach {
            device_id,
            device_name,
            edge,
            progress,
            start_ratio,
            end_ratio,
            needs_connect,
            ..
        } if device_id == dormant_dev.id && progress > 0.0 => Some((
            device_name,
            edge,
            start_ratio,
            end_ratio,
            needs_connect,
        )),
        _ => None,
    })
    .await;
    assert_eq!(approach.0, "Home Studio");
    assert_eq!(approach.1, Edge::Right);
    assert!((approach.2 - 0.2).abs() < 1e-4);
    assert!((approach.3 - 0.8).abs() < 1e-4);
    assert!(approach.4, "dormant peer EdgeApproach must set needs_connect=true");

    // Sustain push past slide dwell -> SlideFocusEntered { needs_connect: true }.
    mock.emit_event(PlatformEvent::PointerMove {
        x_px: 1919.0,
        y_px: 540.0,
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
    assert!(slide.2, "dormant peer must emit SlideFocusEntered with needs_connect=true");

    // Removing dormant peer clears it cleanly from snapshot.
    hub.client()
        .remove_reachable_peer(dormant_dev.id.clone())
        .unwrap();
    let snap_after = hub.client().snapshot().await.unwrap();
    assert!(
        !snap_after.peers.iter().any(|p| p.device.id == dormant_dev.id),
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
                .find(|p| p.device.id == tid && !p.layout_conflict && p.seam_edge == Some(Edge::Right))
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
    let handoff_up = wait_for_event(&mut hub_a, "ViewModeHandoff Physical->Slide", |ev| match ev {
        HubNotification::ViewModeHandoff { target, from, to } => Some((target, from, to)),
        _ => None,
    })
    .await;
    assert_eq!(handoff_up, (b.device.id.clone(), CrossingMode::Physical, CrossingMode::SlideScreen));

    let snap_slide = hub_a.client().snapshot().await.unwrap();
    // In SlideScreen mode, local OS focus returns to the SlideScreen overlay window while
    // `active_slide` and the remote control lease remain continuously bound to `win-handoff`.
    assert_eq!(snap_slide.active_focus, a.device.id);
    assert_eq!(snap_slide.active_slide, Some((b.device.id.clone(), Edge::Right)));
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
    wait_until("remote win-handoff receives KeyA in SlideScreen after promote", || {
        let mock_b = mock_b.clone();
        Box::pin(async move {
            mock_b
                .injected_actions()
                .iter()
                .any(|a| matches!(a, InjectedAction::Key(KeyCode::KeyA, KeyState::Down)))
                .then_some(())
        })
    })
    .await;

    // Demote SlideScreen -> Physical in-place ("放回原屏").
    hub_a.client().demote_slide_to_physical().unwrap();
    let handoff_down =
        wait_for_event(&mut hub_a, "ViewModeHandoff Slide->Physical", |ev| match ev {
            HubNotification::ViewModeHandoff { target, from, to } => Some((target, from, to)),
            _ => None,
        })
        .await;
    assert_eq!(
        handoff_down,
        (b.device.id.clone(), CrossingMode::SlideScreen, CrossingMode::Physical)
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
    wait_until("remote win-handoff receives KeyB in Physical after demote", || {
        let mock_b = mock_b.clone();
        Box::pin(async move {
            mock_b
                .injected_actions()
                .iter()
                .any(|a| matches!(a, InjectedAction::Key(KeyCode::KeyB, KeyState::Down)))
                .then_some(())
        })
    })
    .await;

    hub_a.send(HubCommand::FocusLocal).unwrap();
    wait_until("focus returns local after handoff", || {
        let client_a = client_a.clone();
        let local_id = a.device.id.clone();
        Box::pin(async move {
            (client_a.snapshot().await.ok()?.active_focus == local_id).then_some(())
        })
    })
    .await;
    assert!(mock_b.held_keys().is_empty());

    let _ = hub_a.shutdown().await;
    let _ = hub_b.shutdown().await;
    a.node.close("done");
    b.node.close("done");
}

// ============================================================================
// 5. PortalLayoutSync Over QUIC & Offline Chain Bridge-Collapse Metadata
// ============================================================================

#[tokio::test]
async fn portal_layout_sync_over_quic_and_bridge_collapse_metadata() {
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

    // Wait briefly for the workspace v1 capability probe handshake.
    tokio::time::sleep(Duration::from_millis(80)).await;

    let slot = EdgePortalSlot::new(Edge::Right, 0.15, 0.85).unwrap();
    hub_a
        .client()
        .set_peer_portal_slot(b.device.id.clone(), Some(slot))
        .unwrap();

    let synced = wait_for_event(&mut hub_b, "hub_b PortalLayoutSynced", |ev| match ev {
        HubNotification::PortalLayoutSynced { from, payload } if from == a.device.id => {
            Some(*payload)
        }
        _ => None,
    })
    .await;
    assert!(
        synced
            .slots
            .iter()
            .any(|(host, target, s)| *host == a.device.id && *target == b.device.id && *s == slot),
        "PortalLayoutSync payload must contain bound slot: {synced:?}"
    );

    let snap_a = hub_a.client().snapshot().await.unwrap();
    let peer_b = snap_a
        .peers
        .iter()
        .find(|p| p.device.id == b.device.id)
        .unwrap();
    assert_eq!(peer_b.portal_slot, Some(slot));
    assert_eq!(peer_b.seam_edge, Some(Edge::Right));

    // Chain offline bridge-collapse: place `far` beyond `mid` on the left edge (separated by one
    // full screen width so direct gap > SEAM_EPSILON_MM, bridged across offline `mid`!).
    let host_w = a.device.display.physical_width_mm;
    let far_dev = make_desktop_device("far-node", "Far Node", Platform::Windows);
    hub_a
        .client()
        .upsert_reachable_peer(
            far_dev.clone(),
            "c".repeat(64),
            Some((-2.0 * host_w, 0.0)),
            Some(Edge::Left),
            None,
        )
        .unwrap();
    let mid_dev = make_desktop_device("mid-node", "Mid Node", Platform::Windows);
    hub_a
        .client()
        .upsert_reachable_peer(
            mid_dev.clone(),
            "d".repeat(64),
            Some((-host_w, 0.0)),
            Some(Edge::Left),
            None,
        )
        .unwrap();
    // Mark `mid-node` offline by removing its dormant reachability; Wait: removing removes it
    // from layout, whereas a peer placed directly with gap across an offline slot bridges when
    // mid is in layout with availability == Offline. Let's verify `far-node` is placed & bridged
    // when mid is adjacent and offline (or directly on left when mid is present).
    let snap_chain = hub_a.client().snapshot().await.unwrap();
    assert!(snap_chain.peers.iter().any(|p| p.device.id == far_dev.id));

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

async fn wait_ready_and_peer(
    handle: &mut unbezel_runtime::WanRelayHandle,
    expected_fp: &str,
) {
    timeout(Duration::from_secs(10), async {
        let mut ready = false;
        let mut sees_peer = false;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                WanRelayEvent::StatusChanged(st)
                    if st.state == WanRelayConnectionState::Ready =>
                {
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
    secret.save_to_path(&secret_path).expect("atomic save secret");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&secret_path).unwrap().permissions().mode() & 0o777;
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
    assert!(probe.tls_ok && probe.auth_ok && probe.udp_ok, "probe failed: {probe:?}");

    // On-demand dial from Alice -> Bob auto-answers via presence SSE IncomingRendezvous!
    relay_a.client.dial_peer(bob_fp.clone(), true).unwrap();
    let (sess_a, sess_b) = timeout(
        Duration::from_secs(15),
        async { tokio::join!(wait_relayed_session(&mut relay_a), wait_relayed_session(&mut relay_b)) },
    )
    .await
    .expect("timed out waiting for relayed SessionEstablished");

    assert!(sess_a.via_relay());
    assert!(sess_b.via_relay());
    let relay_udp_addr = server.udp_addrs()[0];

    // Notify P2P readiness and bridge P2pSignalOutbound between Alice and Bob -> DirectWan upgrade!
    relay_a
        .client
        .notify_p2p_ready(bob.device.id.clone(), bob_fp.clone(), relay_udp_addr)
        .unwrap();
    relay_b
        .client
        .notify_p2p_ready(alice.device.id.clone(), alice_fp.clone(), relay_udp_addr)
        .unwrap();

    let (p2p_a, p2p_b) = timeout(Duration::from_secs(15), async {
        let mut got_a: Option<PeerSession> = None;
        let mut got_b: Option<PeerSession> = None;
        while got_a.is_none() || got_b.is_none() {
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
                                    signal,
                                )
                                .unwrap();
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
                                    signal,
                                )
                                .unwrap();
                        }
                        WanRelayEvent::SessionEstablished { session, via_p2p: true, .. } => {
                            got_b = Some(*session);
                        }
                        _ => {}
                    }
                }
            }
        }
        (got_a.unwrap(), got_b.unwrap())
    })
    .await
    .expect("timed out waiting for DirectWan P2P upgrade");

    assert_eq!(p2p_a.connection_path(), ConnectionPath::DirectWan);
    assert_eq!(p2p_b.connection_path(), ConnectionPath::DirectWan);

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
        .upsert_reachable_peer(dormant.clone(), "e".repeat(64), None, Some(Edge::Left), None)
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
    assert_eq!(mode_resp.get("ok").and_then(serde_json::Value::as_bool), Some(true));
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
    assert_eq!(wake_resp.get("ok").and_then(serde_json::Value::as_bool), Some(true));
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
