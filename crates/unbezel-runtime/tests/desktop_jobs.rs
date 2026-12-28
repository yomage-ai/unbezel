//! Local IPC -> QUIC -> executing desktop, with a real disconnect and new connection.
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};

use serde_json::Value;
use tokio::time::{sleep, timeout};
use unbezel_platform::MockPlatform;
use unbezel_proto::{
    CallerIdentity, CallerKind, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec,
    Edge, PermissionPolicy, Platform, ops::SecretValue,
};
use unbezel_runtime::{
    DaemonControlState, DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, IpcCommand,
    call_daemon_as, ipc::TaskOperation as Op, split_platform_bundle, start_ipc_server,
};
use unbezel_transport::{NodeIdentity, QuicConfig, QuicNode, TrustStore};

struct Desktop {
    hub: DeskHubHandle,
    node: QuicNode,
    dev: DeviceInfo,
}

impl Desktop {
    fn new(name: &str, dir: &Path) -> Self {
        let dev = DeviceInfo::new(
            DeviceId::new(name),
            "Same display name",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev.clone(),
            NodeIdentity::generate(name).unwrap(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::default(),
        )
        .unwrap();
        let (_mock, bundle) = MockPlatform::create();
        let (services, events) = split_platform_bundle(bundle).unwrap();
        let hub = DeskHubRuntime::spawn(
            dev.clone(),
            services,
            events,
            HubConfig::new(Edge::Right, dir.join(name)),
        )
        .unwrap();
        Self { hub, node, dev }
    }

    async fn connect(&self, other: &Self) {
        let (a, b) = tokio::join!(
            self.node.connect(other.node.local_addr().unwrap()),
            other.node.accept()
        );
        for (who, session) in [(self, a.unwrap()), (other, b.unwrap().unwrap())] {
            who.hub
                .client()
                .send(HubCommand::AddPeer {
                    session,
                    preferred_edge: None,
                    origin_mm: None,
                })
                .unwrap();
        }
        timeout(Duration::from_secs(5), async {
            loop {
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.hub
                    .client()
                    .send(HubCommand::TaskEndpoint {
                        target: other.dev.id.clone(),
                        reply: tx,
                    })
                    .unwrap();
                if rx.await.unwrap().is_ok() {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}

fn client(id: &str) -> CallerIdentity {
    CallerIdentity {
        caller_id: id.to_owned(),
        kind: CallerKind::McpClient,
        label: None,
    }
}

fn start(command: &str) -> Op {
    Op::Start {
        command: command.into(),
        cwd: None,
        timeout_ms: Some(600_000),
        use_shell: true,
        background: true,
        secret_env: std::collections::BTreeMap::new(),
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn native_jobs_are_scoped_survive_reconnect_and_protect_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Desktop::new("controller", tmp.path());
    let b = Desktop::new("worker", tmp.path());
    a.connect(&b).await;
    let state = Arc::new(DaemonControlState::new(a.dev.clone(), false, None));
    *state.active_hub.write().await = Some(a.hub.client());
    let path = tmp.path().join("control.json");
    let _guard = start_ipc_server(state.clone(), 0, path.clone())
        .await
        .unwrap();
    let summary = call_daemon_as(IpcCommand::PeerSummary, client("mcp:test"), Some(&path))
        .await
        .unwrap();
    assert!(summary.get("updates").is_none());
    let pin = summary["peers"][0]["target"].as_str().unwrap();
    assert!(pin.starts_with("fp:"));
    let call = |op: Op, caller| {
        call_daemon_as(
            IpcCommand::Task {
                target: pin.into(),
                operation: op,
            },
            caller,
            Some(&path),
        )
    };
    let run = |op| call(op, client("mcp:test"));
    assert!(
        run(start("echo should-not-run"))
            .await
            .unwrap_err()
            .contains("user_denied")
    );
    b.hub
        .client()
        .send(HubCommand::SetPermissionPolicy {
            policy: PermissionPolicy {
                command_exec: true,
                ..Default::default()
            },
        })
        .unwrap();
    let info = run(Op::Inspect).await.unwrap();
    assert_eq!(info["id"], "worker");
    assert!(info["hostname"].is_string());
    let script = if cfg!(windows) {
        "Write-Output 'first'; Start-Sleep 2; [Console]::Error.WriteLine('second'); exit 3"
    } else {
        "echo first; sleep 2; echo second >&2; exit 3"
    };
    let launched = run(start(script)).await.unwrap();
    let task_id = launched["task_id"].as_str().unwrap().to_owned();
    let read = |cursor| Op::Output {
        task_id: task_id.clone(),
        cursor,
        limit: 16,
    };
    assert!(call(read(0), client("mcp:other")).await.is_err());
    let offset = timeout(Duration::from_secs(15), async {
        loop {
            let page = run(read(0)).await.unwrap();
            if page["chunks"].to_string().contains("first") {
                assert_eq!(page["done"], false);
                break page["next_cursor"].as_u64().unwrap();
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    for (from, to) in [(&a, &b), (&b, &a)] {
        from.hub
            .client()
            .send(HubCommand::RemovePeer {
                device_id: to.dev.id.clone(),
            })
            .unwrap();
        assert!(from.hub.client().list_peers().await.unwrap().is_empty());
    }
    assert!(run(Op::List).await.is_err());
    a.connect(&b).await;
    let listed = run(Op::List).await.unwrap();
    assert_eq!(listed["tasks"][0]["task_id"], task_id);
    let page = timeout(Duration::from_secs(12), async {
        loop {
            let page = run(read(offset)).await.unwrap();
            if page["done"] == true {
                break page;
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(page["exit_code"], 3);
    assert_eq!(page["status"], "command_failed");
    assert_eq!(page["ok"], false);
    assert!(page["chunks"].to_string().contains("second"));
    assert!(!page["chunks"].to_string().contains("first"));

    // Two connected peers now share a display name. The existing fingerprint
    // must still address the original worker and a generic "peer" is ambiguous.
    let other = Desktop::new("worker-2", tmp.path());
    a.connect(&other).await;
    let ambiguous = call_daemon_as(
        IpcCommand::Task {
            target: "peer".into(),
            operation: Op::List,
        },
        client("mcp:test"),
        Some(&path),
    )
    .await
    .unwrap_err();
    assert!(ambiguous.contains("target_ambiguous"));
    let long = run(start(if cfg!(windows) {
        "Start-Sleep 45"
    } else {
        "sleep 45"
    }))
    .await
    .unwrap();
    assert_eq!(long["target_device"], "worker");
    let id = long["task_id"].as_str().unwrap().to_owned();
    let cancel = || Op::Cancel {
        task_id: id.clone(),
    };
    assert!(call(cancel(), client("mcp:other")).await.is_err());
    run(cancel()).await.unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            let value = run(Op::Status {
                task_id: id.clone(),
            })
            .await
            .unwrap();
            if value["done"] == true {
                assert_eq!(value["status"], "cancelled");
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let canary = "sensitive-test-marker";
    let secret = call(
        Op::PutSecret {
            for_caller: "mcp:test".into(),
            value: SecretValue(canary.into()),
        },
        CallerIdentity::default(),
    )
    .await
    .unwrap();
    let command = if cfg!(windows) {
        "Write-Output $env:TEST_KEY; if ($env:TEST_KEY.Length -ne 21) {exit 9}"
    } else {
        "echo \"$TEST_KEY\"; echo \"$TEST_KEY\" >&2; test \"${#TEST_KEY}\" -eq 21"
    };
    let use_ref = || Op::Start {
        command: command.into(),
        cwd: None,
        use_shell: true,
        background: false,
        timeout_ms: None,
        secret_env: [(
            "TEST_KEY".into(),
            secret["secret_ref"].as_str().unwrap().into(),
        )]
        .into(),
    };
    assert!(call(use_ref(), client("mcp:other")).await.is_err());
    let protected = run(use_ref()).await.unwrap();
    assert_eq!(protected["status"], "succeeded", "{protected}");
    assert_eq!(protected["output_suppressed"], true);
    assert_eq!(protected["end_cursor"], 0);
    assert!(!protected.to_string().contains(canary));
    assert!(run(use_ref()).await.is_err());
    let audit: Value = call_daemon_as(
        IpcCommand::ActivityLog { limit: None },
        client("mcp:test"),
        Some(&path),
    )
    .await
    .unwrap();
    assert!(!audit.to_string().contains(canary));
    assert!(!audit.to_string().contains("secret://"));
    assert!(!audit.to_string().contains("TEST_KEY"));
    let _ = a.hub.shutdown().await;
    let _ = b.hub.shutdown().await;
    let _ = other.hub.shutdown().await;
}
