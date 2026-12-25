//! End-to-end verification tests for P0 (persistent identity, trust revocation, granular
//! capabilities, strict multi-peer addressing, caller isolation) and P1 (native QUIC remote shell,
//! authorized-directory bidirectional file push/pull with BLAKE3 & overwrite guard, audit records).

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};

use unbezel_platform::MockPlatform;
use unbezel_proto::{
    CallerIdentity, CallerKind, CapabilityKind, CommandOutcome, DenialReason, DeviceCapabilities,
    DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, ImageFormat, OverwritePolicy,
    PermissionPolicy, Platform, RemoteCommandRequest, ScreenCaptureRequest,
};
use unbezel_runtime::{
    DaemonControlState, DeskHubRuntime, HubCommand, HubConfig, IpcCommand, call_daemon_as,
    split_platform_bundle, start_ipc_server,
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

fn make_dev(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        format!("Test {id}"),
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    )
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn p0_p1_capabilities_command_exec_and_bidirectional_files_over_quic() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-p0p1-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let mac_inbox = base.join("mac-inbox");
    let win_inbox = base.join("win-inbox");
    let win_allowed = base.join("win-authorized");
    let win_forbidden = base.join("win-forbidden");
    std::fs::create_dir_all(&mac_inbox).unwrap();
    std::fs::create_dir_all(&win_inbox).unwrap();
    std::fs::create_dir_all(&win_allowed).unwrap();
    std::fs::create_dir_all(&win_forbidden).unwrap();

    // Persistent identity reload check
    let mac_id_path = base.join("mac-identity.json");
    let mac_id_1 = NodeIdentity::load_or_create(&mac_id_path, "mac-ctrl").unwrap();
    let mac_id_2 = NodeIdentity::load_or_create(&mac_id_path, "mac-ctrl-renamed").unwrap();
    assert_eq!(mac_id_1.fingerprint(), mac_id_2.fingerprint());

    let win_id = NodeIdentity::load_or_create(&base.join("win-identity.json"), "win-worker").unwrap();

    let mac_dev = make_dev("mac-ctrl", Platform::MacOs);
    let win_dev = make_dev("win-worker", Platform::Windows);

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        win_dev.clone(),
        win_id.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let win_addr = win_node.local_addr().unwrap();

    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        mac_dev.clone(),
        mac_id_2.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (mac_sess, win_sess) = tokio::join!(mac_node.connect(win_addr), win_node.accept());
    let mac_sess = mac_sess.expect("mac connect");
    let win_sess = win_sess.expect("win accept").expect("some win session");

    let (_mac_mock, mac_bundle) = MockPlatform::create();
    let (_win_mock, win_bundle) = MockPlatform::create();
    let (mac_svcs, mac_rx) = split_platform_bundle(mac_bundle).unwrap();
    let (win_svcs, win_rx) = split_platform_bundle(win_bundle).unwrap();

    let mut mac_cfg = HubConfig::new(Edge::Right, mac_inbox.clone());
    mac_cfg.local_fingerprint = mac_id_2.fingerprint().short_code();
    let mac_hub = DeskHubRuntime::spawn(mac_dev.clone(), mac_svcs, mac_rx, mac_cfg).unwrap();

    // Windows starts with default P0 policy: command_exec=false, file_write=false!
    let mut win_cfg = HubConfig::new(Edge::Left, win_inbox.clone());
    win_cfg.allow_agent = false;
    win_cfg.permission_policy = PermissionPolicy::default();
    let win_audit = Arc::clone(&win_cfg.audit);
    win_cfg.local_fingerprint = win_id.fingerprint().short_code();
    let win_hub = DeskHubRuntime::spawn(win_dev.clone(), win_svcs, win_rx, win_cfg).unwrap();

    mac_hub
        .client()
        .send(HubCommand::AddPeer {
            session: mac_sess,
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    win_hub
        .client()
        .send(HubCommand::AddPeer {
            session: win_sess,
            preferred_edge: Some(Edge::Left),
            origin_mm: None,
        })
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let codex = mac_hub.client().on_behalf_of(CallerIdentity {
        caller_id: "mcp:codex".to_owned(),
        kind: CallerKind::McpClient,
        label: None,
    });

    // 1. Capabilities check: win-worker denies command_exec by default
    let caps = codex
        .remote_capabilities(DeviceId::new("win-worker"))
        .await
        .expect("query remote capabilities");
    let cmd_cap = caps
        .capabilities
        .iter()
        .find(|c| c.capability == CapabilityKind::CommandExec)
        .expect("command_exec capability");
    assert!(!cmd_cap.available);
    assert_eq!(cmd_cap.reason, Some(DenialReason::UserDenied));

    // 2. Command exec denied when command_exec=false (never falls back to keyboard!)
    let denied_cmd = codex
        .exec_remote_command(
            DeviceId::new("win-worker"),
            RemoteCommandRequest {
                request_id: 0,
                command: "echo should-not-run".to_owned(),
                args: Vec::new(),
                cwd: None,
                timeout_ms: 5_000,
                use_shell: true,
            },
        )
        .await
        .expect("command reply");
    assert_eq!(denied_cmd.outcome, CommandOutcome::Denied);
    assert_eq!(denied_cmd.denial_reason, Some(DenialReason::UserDenied));

    // 3. Explicitly enable command_exec + file_read + file_write scoped to `win_allowed`
    win_hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                screenshot: true,
                input: false,
                clipboard: true,
                file_read: true,
                file_write: true,
                command_exec: true,
                allowed_file_roots: vec![win_allowed.display().to_string()],
            },
        })
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

    let shell_cmd = if cfg!(windows) {
        "Write-Output build-ok; [Console]::Error.WriteLine('warn-line')"
    } else {
        "echo build-ok && echo warn-line >&2"
    };
    let ok_cmd = codex
        .exec_remote_command(
            DeviceId::new("win-worker"),
            RemoteCommandRequest {
                request_id: 0,
                command: shell_cmd.to_owned(),
                args: Vec::new(),
                cwd: Some(win_allowed.display().to_string()),
                timeout_ms: 5_000,
                use_shell: true,
            },
        )
        .await
        .expect("command ok");
    assert_eq!(ok_cmd.outcome, CommandOutcome::Completed);
    assert_eq!(ok_cmd.exit_code, Some(0));
    assert!(ok_cmd.stdout.contains("build-ok"));
    assert!(ok_cmd.stderr.contains("warn-line"));
    assert!(!ok_cmd.execution_account.is_empty());

    // 4. File push: path traversal & out-of-bounds blocked cleanly
    let local_artifact = base.join("artifact.bin");
    let payload = b"unbezel-p1-release-binary-payload-0123456789".repeat(256);
    std::fs::write(&local_artifact, &payload).unwrap();

    let oob = codex
        .push_file(
            DeviceId::new("win-worker"),
            local_artifact.clone(),
            win_forbidden.join("evil.bin").display().to_string(),
            OverwritePolicy::FailIfExists,
        )
        .await
        .expect("oob response");
    assert!(!oob.ok);
    assert_eq!(oob.denial_reason, Some(DenialReason::PathOutOfBounds));
    assert!(!win_forbidden.join("evil.bin").exists());

    // 5. Authorized push succeeds with BLAKE3 match
    let remote_target = win_allowed.join("builds/artifact.bin");
    let pushed = codex
        .push_file(
            DeviceId::new("win-worker"),
            local_artifact.clone(),
            remote_target.display().to_string(),
            OverwritePolicy::FailIfExists,
        )
        .await
        .expect("push response");
    assert!(pushed.ok, "push error: {:?}", pushed.error);
    assert_eq!(pushed.bytes_len, payload.len() as u64);
    assert_eq!(
        pushed.blake3_hex.as_deref(),
        Some(blake3::hash(&payload).to_hex().as_str())
    );
    assert_eq!(std::fs::read(&remote_target).unwrap(), payload);

    // 6. FailIfExists rejects second push without --overwrite
    let conflict = codex
        .push_file(
            DeviceId::new("win-worker"),
            local_artifact.clone(),
            remote_target.display().to_string(),
            OverwritePolicy::FailIfExists,
        )
        .await
        .expect("conflict response");
    assert!(!conflict.ok);

    // 7. Pull remote file back over Lane-3 Bulk and verify identical bytes
    let pulled_dest = base.join("pulled/artifact-copy.bin");
    let pulled = codex
        .pull_file(
            DeviceId::new("win-worker"),
            remote_target.display().to_string(),
            pulled_dest.clone(),
            OverwritePolicy::FailIfExists,
        )
        .await
        .expect("pull response");
    assert!(pulled.ok, "pull error: {:?}", pulled.error);
    assert_eq!(std::fs::read(&pulled_dest).unwrap(), payload);

    // 8. The controlled device knows who did what, and from where
    let user = mac_hub.client();
    let shot = user.capture_remote_screen(
        DeviceId::new("win-worker"),
        ScreenCaptureRequest {
            request_id: 0,
            region: None,
            max_width: None,
            format: ImageFormat::Png,
        },
    );
    shot.await.expect("screenshot");
    let served = win_audit.recent_activity(50);
    let mut seen: Vec<_> = served
        .iter()
        .rev()
        .map(|r| (r.caller_id.as_str(), r.operation.as_str(), r.ok))
        .collect();
    assert_eq!(seen.pop(), Some(("ui", "screenshot", true)));
    assert_eq!(
        seen,
        [
            ("mcp:codex", "exec_command", false),
            ("mcp:codex", "exec_command", true),
            ("mcp:codex", "file_push", false),
            ("mcp:codex", "file_push", true),
            ("mcp:codex", "file_push", false),
            ("mcp:codex", "file_pull", true),
        ]
    );
    assert!(
        served
            .iter()
            .all(|r| r.source_device.as_deref() == Some("mac-ctrl")
                && r.target_device == "win-worker")
    );
    // Commands and paths stay out of the log.
    let saved = serde_json::to_string(&served).unwrap();
    assert!(!saved.contains("build-ok") && !saved.contains("artifact"));

    let _ = mac_hub.shutdown().await;
    let _ = win_hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn p0_ipc_strict_multi_peer_addressing_and_caller_revocation_isolation() {
    let base = std::env::temp_dir().join(format!(
        "unbezel-p0-ipc-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&base).unwrap();

    let mac_dev = make_dev("mac-hub", Platform::MacOs);
    let win_dev = make_dev("win-box", Platform::Windows);
    let android_dev = make_dev("android-phone", Platform::Android);

    let mac_id = NodeIdentity::generate("mac-hub").unwrap();
    let win_id = NodeIdentity::generate("win-box").unwrap();
    let and_id = NodeIdentity::generate("android-phone").unwrap();

    let win_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        win_dev.clone(),
        win_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let and_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        android_dev.clone(),
        and_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();
    let mac_node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        mac_dev.clone(),
        mac_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::default(),
    )
    .unwrap();

    let (m_win, _w_acc) = tokio::join!(mac_node.connect(win_node.local_addr().unwrap()), win_node.accept());
    let (m_and, _a_acc) = tokio::join!(mac_node.connect(and_node.local_addr().unwrap()), and_node.accept());

    let (_m_mock, m_bundle) = MockPlatform::create();
    let (m_svcs, m_rx) = split_platform_bundle(m_bundle).unwrap();
    let hub = DeskHubRuntime::spawn(
        mac_dev.clone(),
        m_svcs.clone(),
        m_rx,
        HubConfig::new(Edge::Right, base.join("inbox")),
    )
    .unwrap();
    hub.client()
        .send(HubCommand::AddPeer {
            session: m_win.unwrap(),
            preferred_edge: Some(Edge::Right),
            origin_mm: None,
        })
        .unwrap();
    hub.client()
        .send(HubCommand::AddPeer {
            session: m_and.unwrap(),
            preferred_edge: Some(Edge::Bottom),
            origin_mm: None,
        })
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;

    let daemon_state = Arc::new(DaemonControlState::new(mac_dev, true, Some(m_svcs)));
    *daemon_state.active_hub.write().await = Some(hub.client());
    daemon_state.audit.approve_caller("mcp:client-a");
    let ctl_path = base.join("control.json");
    let guard = start_ipc_server(Arc::clone(&daemon_state), 0, ctl_path.clone())
        .await
        .unwrap();

    let client_a = CallerIdentity {
        caller_id: "mcp:client-a".to_owned(),
        kind: CallerKind::McpClient,
        label: Some("Client A".to_owned()),
    };
    let client_b = CallerIdentity {
        caller_id: "mcp:client-b".to_owned(),
        kind: CallerKind::McpClient,
        label: Some("Client B".to_owned()),
    };

    // Ambiguous target `peer` MUST fail when 2 peers are online!
    let amb = call_daemon_as(
        IpcCommand::Focus {
            target: "peer".to_owned(),
        },
        client_a.clone(),
        Some(&ctl_path),
    )
    .await
    .unwrap_err();
    assert!(
        amb.contains("target_ambiguous"),
        "expected target_ambiguous, got: {amb}"
    );

    // Explicit target works
    let ok_focus = call_daemon_as(
        IpcCommand::Focus {
            target: "win-box".to_owned(),
        },
        client_a.clone(),
        Some(&ctl_path),
    )
    .await;
    assert!(ok_focus.is_ok());

    // Revoking client-a blocks client-a while client-b keeps working
    call_daemon_as(
        IpcCommand::RevokeCaller {
            caller_id: "mcp:client-a".to_owned(),
        },
        CallerIdentity::default(),
        Some(&ctl_path),
    )
    .await
    .unwrap();

    let revoked_err = call_daemon_as(IpcCommand::Peers, client_a, Some(&ctl_path))
        .await
        .unwrap_err();
    assert!(
        revoked_err.contains("caller_revoked"),
        "expected caller_revoked, got: {revoked_err}"
    );

    let still_ok = call_daemon_as(IpcCommand::Peers, client_b, Some(&ctl_path)).await;
    assert!(still_ok.is_ok());

    // Activity log recorded both the explicit focus and the revoked attempt
    let activity = call_daemon_as(
        IpcCommand::ActivityLog { limit: Some(20) },
        CallerIdentity::default(),
        Some(&ctl_path),
    )
    .await
    .unwrap();
    let records = activity["records"].as_array().expect("records array");
    assert!(records.len() >= 2);

    guard.shutdown();
    let _ = hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}
