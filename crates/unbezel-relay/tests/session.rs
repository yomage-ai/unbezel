//! Pair over loopback, retire both LAN listeners, then recover through a real
//! child relay. Nothing here discovers devices or touches a user's profile.
use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    process::Stdio,
    time::Duration,
};

use ring::rand::{SecureRandom, SystemRandom};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};
use unbezel_platform::{MockPlatform, mock::InjectedAction};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, DatagramFrame, DeviceCapabilities,
    DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, ImageFormat, MouseButton, OverwritePolicy,
    Platform, ScreenCaptureRequest, ScreenRegion,
};
use unbezel_relay::{Binding, Grant, Stats};
use unbezel_relay_proto::{MAX_PACKET, MTU, Ticket};
use unbezel_runtime::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification, UspCaptureMode,
    UspStreamMode, UspStreamRequest, personal::PersonalSpace, split_platform_bundle,
};
use unbezel_transport::{
    NodeIdentity, PeerSession, PersonalLink, QuicConfig, QuicNode, TransportError, TrustStore,
};

struct Device {
    dir: TempDir,
    node: QuicNode,
    space: PersonalSpace,
    trust: TrustStore,
}

impl Device {
    fn new(name: &str, platform: Platform) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = NodeIdentity::generate(name).unwrap();
        let info = DeviceInfo::new(
            DeviceId::new(name),
            name,
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24., 1.),
            DeviceCapabilities::desktop_full(),
        );
        let space = PersonalSpace::open(dir.path().join("space.json"), id.clone()).unwrap();
        let trust = TrustStore::allow_pairing_tofu();
        let config = QuicConfig {
            heartbeat_interval: Duration::from_millis(300),
            idle_timeout: Duration::from_secs(4),
            ..QuicConfig::app_listener()
        };
        let node = QuicNode::bind(
            (Ipv4Addr::LOCALHOST, 0).into(),
            info,
            id,
            trust.clone(),
            config,
        )
        .unwrap();
        Self {
            dir,
            node,
            space,
            trust,
        }
    }

    fn hub(&self, session: PeerSession) -> (DeskHubHandle, MockPlatform) {
        let (mock, bundle) = MockPlatform::create();
        let (services, rx) = split_platform_bundle(bundle).unwrap();
        let mut cfg = HubConfig::new(Edge::Right, self.dir.path().to_owned());
        cfg.personal_space = Some(self.space.clone());
        cfg.poll_local_clipboard = false;
        cfg.local_fingerprint = self.node.fingerprint().full_hex();
        cfg.usp_capture_mode = UspCaptureMode::Synthetic;
        cfg.permission_policy.file_write = true;
        cfg.permission_policy.allowed_file_roots = vec![self.dir.path().display().to_string()];
        let hub =
            DeskHubRuntime::spawn(self.node.local_device().clone(), services, rx, cfg).unwrap();
        hub.send(HubCommand::AddPeer {
            session,
            preferred_edge: None,
            origin_mm: None,
        })
        .unwrap();
        (hub, mock)
    }

    async fn admit(&self, session: &PeerSession) -> Result<(), String> {
        self.space.admit(session, self.node.local_device()).await
    }
}

struct Pair {
    devices: [Device; 2],
    sockets: [UdpSocket; 2],
    grant: Grant,
}

impl Pair {
    async fn new(account: u64) -> Self {
        // Deliberately identical names across accounts.
        let a = Device::new("mac", Platform::MacOs);
        let b = Device::new("win", Platform::Windows);
        let (left, right) = tokio::join!(
            a.node
                .connect_personal(b.node.local_addr().unwrap(), PersonalLink::Pair),
            b.node.accept()
        );
        let (left, right) = (left.unwrap(), right.unwrap().unwrap());
        tokio::try_join!(a.admit(&left), b.admit(&right)).unwrap();
        left.close("retire LAN");
        right.close("retire LAN");
        Self::bound(account, [a, b])
    }

    fn bound(account: u64, devices: [Device; 2]) -> Self {
        let sockets = std::array::from_fn(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let peers = std::array::from_fn(|i| {
            let d = &devices[i];
            d.node.close("LAN disabled");
            d.trust
                .sync_approved_codes(d.space.devices().into_iter().map(|p| p.fingerprint));
            let mut secret = [0; 32];
            SystemRandom::new().fill(&mut secret).unwrap();
            Binding {
                account,
                fingerprint: d.node.fingerprint().0,
                addr: sockets[i].local_addr().unwrap(),
                secret,
            }
        });
        Self {
            devices,
            sockets,
            grant: Grant {
                id: account + 100,
                generation: 1,
                peers,
            },
        }
    }

    async fn resume(self, relay: SocketAddr) -> ([Device; 2], [PeerSession; 2]) {
        let [left, right] = self.sockets;
        let [a, b] = &self.devices;
        let tickets = self
            .grant
            .peers
            .each_ref()
            .map(|p| Ticket::new(self.grant.circuit(), &p.secret));
        let [first, second] = tickets;
        let (ab, ba) = tokio::try_join!(
            a.node
                .resume_via_relay(left, relay, first, b.node.fingerprint()),
            b.node
                .resume_via_relay(right, relay, second, a.node.fingerprint())
        )
        .unwrap();
        for s in [&ab, &ba] {
            assert_eq!(s.remote_addr(), relay);
            assert!(s.via_relay() && !s.has_dedicated_bulk_connection());
            assert_eq!(s.personal_link(), Some(PersonalLink::Resume));
        }
        (self.devices, [ab, ba])
    }

    #[allow(clippy::too_many_lines)]
    async fn exercise(
        self,
        relay: SocketAddr,
        marker: u8,
    ) -> ([Device; 2], [DeskHubHandle; 2], PeerSession) {
        let (devices, [left, right]) = self.resume(relay).await;
        tokio::try_join!(devices[0].admit(&left), devices[1].admit(&right)).unwrap();
        let ping = DatagramFrame::Ping {
            seq: marker.into(),
            sent_at_us: 0,
        };
        left.send_datagram(&ping).unwrap();
        assert_eq!(right.recv_datagram().await.unwrap(), ping);
        let (mut a, mac_mock) = devices[0].hub(left.clone());
        let (b, win_mock) = devices[1].hub(right);
        let (mac, win) = (a.client(), b.client());
        let (remote, local) = tokio::try_join!(
            mac.remote_state(DeviceId::new("win")),
            win.remote_state(DeviceId::new("mac"))
        )
        .unwrap();
        assert_eq!(remote.device.id.as_str(), "win");
        assert_eq!(local.device.id.as_str(), "mac");
        assert_eq!(
            mac.list_peers().await.unwrap()[0].fingerprint,
            devices[1].node.fingerprint().full_hex()
        );
        let x = 100.0 + f32::from(marker);
        let text = format!("account-{marker}");
        let (click, typing) = tokio::try_join!(
            mac.exec_remote_action(
                DeviceId::new("win"),
                AgentAction::Pointer(AgentPointerAction::Click {
                    x_px: x,
                    y_px: 240.0,
                    button: MouseButton::Left,
                    count: 1,
                }),
            ),
            win.exec_remote_action(
                DeviceId::new("mac"),
                AgentAction::Keyboard(AgentKeyboardAction::TypeText { text: text.clone() }),
            ),
        )
        .unwrap();
        assert!(click.ok && typing.ok);
        assert!(
            win_mock
                .injected_actions()
                .contains(&InjectedAction::WarpAbsolute(x, 240.0))
        );
        assert!(
            mac_mock
                .injected_actions()
                .contains(&InjectedAction::TypeText(text))
        );
        let shot = mac
            .capture_remote_screen(
                DeviceId::new("win"),
                ScreenCaptureRequest {
                    request_id: 0,
                    region: Some(ScreenRegion {
                        x: 0,
                        y: 0,
                        width: 320,
                        height: 180,
                    }),
                    max_width: Some(160),
                    format: ImageFormat::Png,
                },
            )
            .await
            .unwrap();
        assert_eq!((shot.width, shot.height), (160, 90));
        assert!(shot.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        // Without a separate UBR3 media control endpoint, live USP video falls back cleanly to
        // QUIC datagrams inside the authorized relayed session (zero raw UDP to the relay IP).
        let stream_id = mac
            .start_usp_stream(
                Some(DeviceId::new("win")),
                UspStreamRequest {
                    request_id: u64::from(marker),
                    mode: UspStreamMode::SharpDesktop,
                    max_width: 320,
                    target_fps: 30,
                    display_index: 0,
                    enable_audio: false,
                },
            )
            .await
            .expect("relayed USP stream should use QuicDatagramFallback");
        let frame = timeout(Duration::from_secs(6), async {
            while let Some(note) = a.notifications.recv().await {
                if let HubNotification::UspStreamFrame(frame) = note
                    && frame.session_id == stream_id
                {
                    return frame;
                }
            }
            panic!("hub notification channel closed before USP frame arrived");
        })
        .await
        .expect("timed out waiting for relayed QUIC fallback USP frame");
        assert!(frame.telemetry.quic_fallback, "{:?}", frame.telemetry);
        assert!(!frame.telemetry.relay_active, "{:?}", frame.telemetry);
        mac.stop_usp_stream(Some(stream_id), Some("done".to_owned()))
            .unwrap();
        let src = devices[0].dir.path().join("input");
        let dst = devices[1].dir.path().join("output");
        let mut bytes = vec![0; 256 * 1024];
        SystemRandom::new().fill(&mut bytes).unwrap();
        std::fs::write(&src, &bytes).unwrap();
        let resp = mac
            .push_file(
                DeviceId::new("win"),
                src,
                dst.display().to_string(),
                OverwritePolicy::FailIfExists,
            )
            .await
            .unwrap();
        assert!(resp.ok, "{:?}", resp.error);
        assert!(std::fs::read(dst).unwrap() == bytes);
        (devices, [a, b], left)
    }
}

struct Relay {
    child: Child,
    control: ChildStdin,
    output: BufReader<ChildStdout>,
    addr: SocketAddr,
}

impl Relay {
    async fn start(grants: &[&Grant], ttl_secs: u32) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_unbezel-relay"))
            .arg("serve")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut control = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let config = serde_json::json!({
            "ttl_secs": ttl_secs, "packets_per_second": 100_000, "bytes_per_second": 128_000_000,
            "allowance_bytes": 16_000_000, "grants": grants,
        });
        let mut bytes = serde_json::to_vec(&config).unwrap();
        bytes.push(b'\n');
        control.write_all(&bytes).await.unwrap();
        let mut line = String::new();
        output.read_line(&mut line).await.unwrap();
        Self {
            child,
            control,
            output,
            addr: line.trim().parse().unwrap(),
        }
    }

    async fn stop(mut self) -> Stats {
        drop(self.control);
        assert!(self.child.wait().await.unwrap().success());
        let mut line = String::new();
        self.output.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

#[tokio::test]
async fn expires_with_the_control_pipe_open_and_rejects_oversized_udp() {
    let pair = Pair::bound(
        1,
        [
            Device::new("a", Platform::MacOs),
            Device::new("b", Platform::Windows),
        ],
    );
    let mut relay = Relay::start(&[&pair.grant], 1).await;
    let sender = &pair.sockets[0];
    sender.send_to(b"bad", relay.addr).unwrap();
    // A truncated prefix would authenticate and be forwarded if the receive
    // buffer were exactly MAX_PACKET bytes on a platform that truncates UDP.
    let mut wire = [0; MAX_PACKET];
    let ticket = Ticket::new(pair.grant.circuit(), &pair.grant.peers[0].secret);
    let mut oversized = ticket.encode(0, &[42; MTU], &mut wire).unwrap().to_vec();
    oversized.push(0);
    sender.send_to(&oversized, relay.addr).unwrap();
    // Keep the parent alive until the worker exits on its own deadline.
    let status = timeout(Duration::from_secs(5), relay.child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
    let stats = relay.stop().await;
    assert!(stats.malformed >= 1);
    assert_eq!(stats.forwarded, 0);
}

#[tokio::test]
async fn parent_can_leave_without_reading_statistics() {
    let pair = Pair::bound(
        1,
        [
            Device::new("a", Platform::MacOs),
            Device::new("b", Platform::Windows),
        ],
    );
    let Relay {
        mut child,
        control,
        output,
        ..
    } = Relay::start(&[&pair.grant], 30).await;
    drop(output);
    drop(control);
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn relay_grants_do_not_admit_unpaired_or_paused_peers() {
    timeout(Duration::from_secs(15), Box::pin(check_admission()))
        .await
        .expect("admission test timeout");
}

async fn check_admission() {
    let strangers = Pair::bound(
        1,
        [
            Device::new("mac", Platform::MacOs),
            Device::new("win", Platform::Windows),
        ],
    );
    let paused = Pair::new(2).await;
    let relay = Relay::start(&[&strangers.grant, &paused.grant], 30).await;
    let [a, b] = &strangers.devices;
    let fp = b.node.fingerprint();
    for short_only in [false, true] {
        if short_only {
            a.trust.trust_code(&fp.short_code());
        }
        let err = a
            .node
            .resume_via_relay(
                strangers.sockets[0].try_clone().unwrap(),
                relay.addr,
                Ticket::new(strangers.grant.circuit(), &strangers.grant.peers[0].secret),
                fp,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, TransportError::Handshake(ref why) if why == "relay requires a trusted peer")
        );
    }

    // Even a transport pin plus a valid same-account grant cannot create membership.
    a.trust.trust(fp);
    b.trust.trust(a.node.fingerprint());
    let ([a, b], [ab, ba]) = strangers.resume(relay.addr).await;
    let (left, right) = tokio::join!(a.admit(&ab), b.admit(&ba));
    assert!(left.is_err() && right.is_err());
    assert!(a.space.devices().is_empty() && b.space.devices().is_empty());

    // Simulate a stale grant issued just before the local pause.
    let [a, b] = &paused.devices;
    a.space
        .set_paused(&b.node.fingerprint().full_hex(), true)
        .unwrap();
    let ([a, b], [ab, ba]) = paused.resume(relay.addr).await;
    let (left, right) = tokio::join!(a.admit(&ab), b.admit(&ba));
    assert!(left.unwrap_err().contains("暂停"));
    assert!(right.is_err());
    assert!(relay.stop().await.forwarded > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_accounts_resume_only_through_the_relay() {
    timeout(
        Duration::from_secs(30),
        Box::pin(async {
            let (one, two) = tokio::join!(Pair::new(1), Pair::new(2));
            let relay = Relay::start(&[&one.grant, &two.grant], 30).await;
            let (first, second) =
                tokio::join!(one.exercise(relay.addr, 1), two.exercise(relay.addr, 2));
            let stats = relay.stop().await;
            assert!(stats.bytes >= 512 * 1024, "{stats:?}");
            assert_eq!(stats.denied + stats.limited + stats.malformed, 0);
            for (_devices, [a, b], session) in [first, second] {
                assert!(a.client().remote_state(DeviceId::new("win")).await.is_err());
                timeout(Duration::from_secs(6), session.closed())
                    .await
                    .unwrap();
                a.shutdown().await.unwrap();
                b.shutdown().await.unwrap();
            }
        }),
    )
    .await
    .expect("relay session timeout");
}
