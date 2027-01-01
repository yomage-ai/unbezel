//! Integration tests for Control Protocol v4 (`unbezel/2` ALPN + unified handshake envelope),
//! v4 <-> v3 (`unbezel/1`) fallback interop, TLS 1.3 0-RTT resumption, and adversarial wire
//! framing rejection over real loopback mTLS 1.3 QUIC connections.

#![allow(clippy::too_many_lines)]

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use quinn::{ClientConfig, Endpoint, crypto::rustls::QuicClientConfig};
use tokio::time::timeout;
use unbezel_proto::{
    APP_VERSION, CircleInviteOffer, CirclePreset, ControlCapabilities, ControlHandshakeV4,
    ControlMessage, DeviceCapabilities, DeviceId, DeviceInfo, DeviceMode, DeviceRole, DisplaySpec,
    HandshakeMode, HandshakeRole, MAX_V4_HANDSHAKE_BYTES, PROTOCOL_VERSION, PROTOCOL_VERSION_V4,
    Platform, TLV_TAG_APP_VERSION, decode_v4_handshake, encode_v4_handshake,
};
use unbezel_transport::{
    NodeIdentity, PersonalLink, QuicConfig, QuicNode, STREAM_TAG_CONTROL_V4, SpaceIdentity,
    TrustStore, UNBEZEL_V2_ALPN, verify_space_attestation,
};

fn make_dev(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        format!("Device {id}"),
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 2.0),
        DeviceCapabilities::desktop_full(),
    )
}

fn bind_node(dev: &DeviceInfo, id: NodeIdentity, trust: TrustStore, cfg: QuicConfig) -> QuicNode {
    QuicNode::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        dev.clone(),
        id,
        trust,
        cfg,
    )
    .expect("bind quic node")
}

#[tokio::test]
async fn v4_unified_handshake_negotiates_all_modes_and_capabilities_over_unbezel_2_alpn() {
    let srv_dev = make_dev("mac-srv", Platform::MacOs);
    let cli_dev = make_dev("win-cli", Platform::Windows);
    let mob_dev = make_dev("ios-cli", Platform::Ios);

    let srv_id = NodeIdentity::generate("mac-srv").unwrap();
    let cli_id = NodeIdentity::generate("win-cli").unwrap();
    let mob_id = NodeIdentity::generate("ios-cli").unwrap();

    let srv_space = SpaceIdentity::generate("OwnerA", DeviceMode::Personal).unwrap();
    let cli_space = SpaceIdentity::generate("OwnerB", DeviceMode::Personal).unwrap();
    let srv_att = srv_space
        .sign_device_attestation(&srv_id.fingerprint().full_hex())
        .unwrap();
    let cli_att = cli_space
        .sign_device_attestation(&cli_id.fingerprint().full_hex())
        .unwrap();

    let mut srv_cfg = QuicConfig::v4();
    srv_cfg.accept_personal_links = true;
    srv_cfg.accept_table_links = true;

    let server = bind_node(&srv_dev, srv_id, TrustStore::allow_pairing_tofu(), srv_cfg);
    server.set_local_space_attestation(Some(srv_att.clone()));
    let addr = server.local_addr().unwrap();

    let client = bind_node(
        &cli_dev,
        cli_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::v4(),
    );
    let mobile = bind_node(
        &mob_dev,
        mob_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::v4(),
    );

    // 1. Standard mode (with companion bulk lane)
    let (s_std, c_std) = timeout(Duration::from_secs(6), async {
        tokio::join!(server.accept(), client.connect(addr))
    })
    .await
    .unwrap();
    let s_std = s_std.unwrap().unwrap();
    let c_std = c_std.unwrap();
    assert_eq!(s_std.protocol_version(), PROTOCOL_VERSION_V4);
    assert_eq!(c_std.protocol_version(), PROTOCOL_VERSION_V4);
    assert!(s_std.is_protocol_v4() && c_std.is_protocol_v4());
    assert!(s_std.has_dedicated_bulk_connection() && c_std.has_dedicated_bulk_connection());
    assert!(s_std.personal_link().is_none() && !s_std.table_only());
    assert_eq!(
        s_std.remote_capabilities(),
        ControlCapabilities::for_platform_and_mode(Platform::Windows, HandshakeMode::Standard)
    );
    assert_eq!(
        c_std.remote_capabilities(),
        ControlCapabilities::for_platform_and_mode(Platform::MacOs, HandshakeMode::Standard)
    );
    assert_eq!(
        s_std.remote_capability_tlv(TLV_TAG_APP_VERSION),
        Some(APP_VERSION.as_bytes())
    );
    c_std
        .send_control(&ControlMessage::ReleaseAllInputs)
        .await
        .unwrap();
    assert_eq!(
        s_std.recv_control().await.unwrap(),
        Some(ControlMessage::ReleaseAllInputs)
    );
    s_std.close("done");
    c_std.close("done");

    // 2. PersonalPair & PersonalResume (including mobile platform capability asymmetry)
    for mode in [PersonalLink::Pair, PersonalLink::Resume] {
        let (s_p, m_p) = timeout(Duration::from_secs(6), async {
            tokio::join!(server.accept(), mobile.connect_personal(addr, mode))
        })
        .await
        .unwrap();
        let s_p = s_p.unwrap().unwrap();
        let m_p = m_p.unwrap();
        assert_eq!(s_p.protocol_version(), PROTOCOL_VERSION_V4);
        assert_eq!(m_p.protocol_version(), PROTOCOL_VERSION_V4);
        assert_eq!(s_p.personal_link(), Some(mode));
        assert_eq!(m_p.personal_link(), Some(mode));
        // iOS does NOT advertise desktop-only TASKS / FILE_DRAG / FILE_CLIPBOARD, while macOS does.
        assert!(
            !s_p.remote_capabilities()
                .contains(ControlCapabilities::TASKS)
        );
        assert!(
            !s_p.remote_capabilities()
                .contains(ControlCapabilities::FILE_DRAG)
        );
        assert!(
            s_p.remote_capabilities()
                .contains(ControlCapabilities::USP_STREAM)
        );
        assert!(
            s_p.remote_capabilities()
                .contains(ControlCapabilities::WAN_P2P)
        );
        assert!(
            s_p.remote_capabilities()
                .contains(ControlCapabilities::MULTI_MONITOR)
        );
        assert!(
            !s_p.remote_capabilities()
                .contains(ControlCapabilities::SPACE_SYNC)
        );
        assert!(
            m_p.remote_capabilities()
                .contains(ControlCapabilities::TASKS)
        );
        s_p.close("done");
        m_p.close("done");
    }

    // 3. TableOnly mode (never claims desk/USP capabilities)
    let (s_tbl, c_tbl) = timeout(Duration::from_secs(6), async {
        tokio::join!(server.accept(), client.connect_table(addr))
    })
    .await
    .unwrap();
    let s_tbl = s_tbl.unwrap().unwrap();
    let c_tbl = c_tbl.unwrap();
    assert!(s_tbl.is_protocol_v4() && c_tbl.is_protocol_v4());
    assert!(s_tbl.table_only() && c_tbl.table_only());
    assert_eq!(
        s_tbl.remote_capabilities(),
        ControlCapabilities::TABLE_METADATA
    );
    assert_eq!(
        c_tbl.remote_capabilities(),
        ControlCapabilities::TABLE_METADATA
    );
    s_tbl.close("done");
    c_tbl.close("done");

    // 4. CircleInvite mode
    let offer = CircleInviteOffer {
        invite_id: 99,
        circle_id: "CR-V4-9999".to_owned(),
        name: "V4 Circle".to_owned(),
        preset: CirclePreset::Home,
        inviter_owner: "OwnerB".to_owned(),
        expires_at_ms: None,
    };
    let (s_inv, c_inv) = timeout(Duration::from_secs(6), async {
        tokio::join!(
            server.accept(),
            client.connect_with_circle_invite(addr, offer.clone())
        )
    })
    .await
    .unwrap();
    let s_inv = s_inv.unwrap().unwrap();
    let c_inv = c_inv.unwrap();
    assert!(s_inv.is_protocol_v4() && c_inv.is_protocol_v4());
    assert_eq!(s_inv.take_initial_circle_invite(), Some(offer));
    assert!(s_inv.take_initial_circle_invite().is_none());
    s_inv.close("done");
    c_inv.close("done");

    // 5. SpaceAttest mode (mutual attestation inside unified v4 envelope)
    let (s_att, c_att) = timeout(Duration::from_secs(6), async {
        tokio::join!(
            server.accept(),
            client.connect_with_space_attestation(addr, cli_att.clone())
        )
    })
    .await
    .unwrap();
    let s_att = s_att.unwrap().unwrap();
    let c_att = c_att.unwrap();
    assert!(s_att.is_protocol_v4() && c_att.is_protocol_v4());
    let got_cli_att = s_att.take_initial_space_attestation().unwrap();
    let got_srv_att = c_att.take_initial_space_attestation().unwrap();
    assert_eq!(got_cli_att, cli_att);
    assert_eq!(got_srv_att, srv_att);
    verify_space_attestation(&got_cli_att, &s_att.remote_fingerprint().full_hex()).unwrap();
    verify_space_attestation(&got_srv_att, &c_att.remote_fingerprint().full_hex()).unwrap();
    s_att.close("done");
    c_att.close("done");

    server.close("done");
    client.close("done");
    mobile.close("done");
}

#[tokio::test]
async fn v4_and_v3_peers_fall_back_seamlessly_in_both_directions() {
    let v4_dev = make_dev("v4-peer", Platform::MacOs);
    let v3_dev = make_dev("v3-peer", Platform::Windows);

    let mut v4_cfg = QuicConfig::v4();
    v4_cfg.accept_personal_links = true;
    v4_cfg.accept_table_links = true;

    let mut v3_cfg = QuicConfig::legacy_v3();
    v3_cfg.accept_personal_links = true;
    v3_cfg.accept_table_links = true;

    let v4_node = bind_node(
        &v4_dev,
        NodeIdentity::generate("v4-peer").unwrap(),
        TrustStore::allow_pairing_tofu(),
        v4_cfg,
    );
    let v3_node = bind_node(
        &v3_dev,
        NodeIdentity::generate("v3-peer").unwrap(),
        TrustStore::allow_pairing_tofu(),
        v3_cfg,
    );

    // Direction A: v4 client dials v3 server -> negotiates `unbezel/1` (v3).
    let (srv_a, cli_a) = timeout(Duration::from_secs(6), async {
        tokio::join!(
            v3_node.accept(),
            v4_node.connect_personal(v3_node.local_addr().unwrap(), PersonalLink::Pair)
        )
    })
    .await
    .unwrap();
    let srv_a = srv_a.unwrap().unwrap();
    let cli_a = cli_a.unwrap();
    assert_eq!(srv_a.protocol_version(), PROTOCOL_VERSION);
    assert_eq!(cli_a.protocol_version(), PROTOCOL_VERSION);
    assert!(!srv_a.is_protocol_v4() && !cli_a.is_protocol_v4());
    assert_eq!(cli_a.remote_capabilities(), ControlCapabilities::NONE);
    assert_eq!(srv_a.personal_link(), Some(PersonalLink::Pair));
    cli_a
        .send_control(&ControlMessage::Heartbeat { sent_at_ms: 123 })
        .await
        .unwrap();
    assert_eq!(
        srv_a.recv_control().await.unwrap(),
        Some(ControlMessage::Heartbeat { sent_at_ms: 123 })
    );
    srv_a.close("done");
    cli_a.close("done");

    // Direction B: v3 client dials v4 server -> negotiates `unbezel/1` (v3).
    let (srv_b, cli_b) = timeout(Duration::from_secs(6), async {
        tokio::join!(
            v4_node.accept(),
            v3_node.connect_personal(v4_node.local_addr().unwrap(), PersonalLink::Resume)
        )
    })
    .await
    .unwrap();
    let srv_b = srv_b.unwrap().unwrap();
    let cli_b = cli_b.unwrap();
    assert_eq!(srv_b.protocol_version(), PROTOCOL_VERSION);
    assert_eq!(cli_b.protocol_version(), PROTOCOL_VERSION);
    assert!(!srv_b.is_protocol_v4() && !cli_b.is_protocol_v4());
    assert_eq!(srv_b.remote_capabilities(), ControlCapabilities::NONE);
    assert_eq!(srv_b.personal_link(), Some(PersonalLink::Resume));
    srv_b
        .send_control(&ControlMessage::HeartbeatAck { sent_at_ms: 456 })
        .await
        .unwrap();
    assert_eq!(
        cli_b.recv_control().await.unwrap(),
        Some(ControlMessage::HeartbeatAck { sent_at_ms: 456 })
    );
    srv_b.close("done");
    cli_b.close("done");

    v4_node.close("done");
    v3_node.close("done");
}

#[tokio::test]
async fn v4_zero_rtt_warm_reconnect_preserves_v4_protocol_and_capabilities() {
    let srv_dev = make_dev("v4-0rtt-srv", Platform::MacOs);
    let cli_dev = make_dev("v4-0rtt-cli", Platform::Windows);

    let server = bind_node(
        &srv_dev,
        NodeIdentity::generate("v4-0rtt-srv").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::v4(),
    );
    let client = bind_node(
        &cli_dev,
        NodeIdentity::generate("v4-0rtt-cli").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::v4(),
    );
    let addr = server.local_addr().unwrap();

    // First 1-RTT connection warms the TLS 1.3 session ticket cache for `unbezel/2`.
    let (s1, c1) = tokio::join!(server.accept(), client.connect(addr));
    let s1 = s1.unwrap().unwrap();
    let c1 = c1.unwrap();
    assert!(s1.is_protocol_v4() && c1.is_protocol_v4());
    // Allow NewSessionTicket frame to arrive before closing.
    tokio::time::sleep(Duration::from_millis(80)).await;
    s1.close("warm ticket");
    c1.close("warm ticket");

    // Second connection uses cached ticket (0-RTT) and still completes v4 capability negotiation.
    let (s2, c2) = timeout(Duration::from_secs(6), async {
        tokio::join!(server.accept(), client.connect(addr))
    })
    .await
    .unwrap();
    let s2 = s2.unwrap().unwrap();
    let c2 = c2.unwrap();
    assert!(
        c2.used_zero_rtt(),
        "warm v4 reconnect should use TLS 1.3 0-RTT"
    );
    assert_eq!(s2.protocol_version(), PROTOCOL_VERSION_V4);
    assert_eq!(c2.protocol_version(), PROTOCOL_VERSION_V4);
    assert!(
        s2.remote_capabilities()
            .contains(ControlCapabilities::USP_STREAM)
    );
    assert!(
        c2.remote_capabilities()
            .contains(ControlCapabilities::USP_STREAM)
    );

    s2.close("done");
    c2.close("done");
    server.close("done");
    client.close("done");
}

#[tokio::test]
async fn v4_app_listener_enforces_signed_and_table_admission_gates() {
    let srv_dev = make_dev("v4-app-host", Platform::MacOs);
    let cli_dev = make_dev("v4-app-peer", Platform::Windows);
    let guest_dev = make_dev("v4-guest", Platform::Android);

    let srv_id = NodeIdentity::generate("v4-app-host").unwrap();
    let cli_id = NodeIdentity::generate("v4-app-peer").unwrap();
    let guest_id = NodeIdentity::generate("v4-guest").unwrap();
    let srv_fp = srv_id.fingerprint();
    let guest_fp = guest_id.fingerprint();

    let srv_trust = TrustStore::pinned_only();
    srv_trust.trust(cli_id.fingerprint());
    srv_trust.sync_table_peers([guest_fp]);

    let server = bind_node(&srv_dev, srv_id, srv_trust, QuicConfig::app_listener());
    let addr = server.local_addr().unwrap();

    let client = bind_node(
        &cli_dev,
        cli_id,
        TrustStore::allow_pairing_tofu(),
        QuicConfig::v4(),
    );

    let guest_trust = TrustStore::pinned_only();
    guest_trust.sync_table_peers([srv_fp]);
    let guest = bind_node(&guest_dev, guest_id, guest_trust, QuicConfig::v4());

    timeout(Duration::from_secs(8), async {
        // App listener rejects unsigned Standard v4 handshake even from trusted peer.
        assert!(client.connect(addr).await.is_err());

        // Signed personal v4 handshake succeeds on app_listener.
        let (s_ok, c_ok) = tokio::join!(
            server.accept(),
            client.connect_personal(addr, PersonalLink::Pair)
        );
        let s_ok = s_ok.unwrap().unwrap();
        let c_ok = c_ok.unwrap();
        assert!(s_ok.is_protocol_v4() && c_ok.is_protocol_v4());
        assert_eq!(s_ok.personal_link(), Some(PersonalLink::Pair));
        s_ok.close("done");
        c_ok.close("done");

        // Table-pinned guest succeeds with TableOnly over v4, and is rejected on PersonalResume.
        let (s_tbl, g_tbl) = tokio::join!(server.accept(), guest.connect_table(addr));
        let s_tbl = s_tbl.unwrap().unwrap();
        let g_tbl = g_tbl.unwrap();
        assert!(s_tbl.is_protocol_v4() && g_tbl.is_protocol_v4());
        assert!(s_tbl.table_only() && g_tbl.table_only());
        s_tbl.close("done");
        g_tbl.close("done");

        assert!(
            guest
                .connect_personal(addr, PersonalLink::Resume)
                .await
                .is_err()
        );
    })
    .await
    .unwrap();

    server.close("done");
    client.close("done");
    guest.close("done");
}

#[derive(Debug)]
struct AcceptAnyServerCert;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(deprecated)]
fn raw_v2_client_endpoint(identity: &NodeIdentity) -> Endpoint {
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
    .with_client_auth_cert(identity.cert_chain(), identity.private_key())
    .unwrap();
    tls.alpn_protocols = vec![UNBEZEL_V2_ALPN.to_vec()];
    let quic_crypto = QuicClientConfig::try_from(tls).unwrap();
    let client_cfg = ClientConfig::new(Arc::new(quic_crypto));
    let mut ep = Endpoint::client(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    ep.set_default_client_config(client_cfg);
    ep
}

#[tokio::test]
async fn v4_server_rejects_oversized_malformed_and_mismatched_version_wire_frames() {
    let srv_dev = make_dev("v4-hardened-srv", Platform::MacOs);
    let server = bind_node(
        &srv_dev,
        NodeIdentity::generate("v4-hardened-srv").unwrap(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::v4(),
    );
    let addr = server.local_addr().unwrap();

    let attacker_id = NodeIdentity::generate("attacker").unwrap();
    let raw_ep = raw_v2_client_endpoint(&attacker_id);

    // 1. Oversized length prefix (> MAX_V4_HANDSHAKE_BYTES) rejected before allocation.
    {
        let conn = raw_ep
            .connect(addr, "unbezel.local")
            .unwrap()
            .await
            .unwrap();
        let (mut tx, _rx) = conn.open_bi().await.unwrap();
        let mut bad_hdr = [0u8; 5];
        bad_hdr[0] = STREAM_TAG_CONTROL_V4;
        bad_hdr[1..5].copy_from_slice(&((MAX_V4_HANDSHAKE_BYTES as u32) + 1).to_be_bytes());
        tx.write_all(&bad_hdr).await.unwrap();
        let _ = tx.finish();
        let err = timeout(Duration::from_secs(3), server.accept())
            .await
            .unwrap()
            .expect_err("oversized v4 handshake length must fail");
        assert!(err.to_string().contains("exceeds limit"), "got: {err}");
        conn.close(0u32.into(), b"done");
    }

    // 2. Wrong stream tag byte on unbezel/2 stream rejected.
    {
        let conn = raw_ep
            .connect(addr, "unbezel.local")
            .unwrap()
            .await
            .unwrap();
        let (mut tx, _rx) = conn.open_bi().await.unwrap();
        tx.write_all(&[0x01, 0, 0, 0, 1, 0]).await.unwrap();
        let _ = tx.finish();
        let err = timeout(Duration::from_secs(3), server.accept())
            .await
            .unwrap()
            .expect_err("wrong stream tag must fail");
        assert!(
            err.to_string().contains("expected v4 control stream tag"),
            "got: {err}"
        );
        conn.close(0u32.into(), b"done");
    }

    // 3. Mismatched protocol version (v5) receives server handshake reply and returns VersionMismatch.
    {
        let conn = raw_ep
            .connect(addr, "unbezel.local")
            .unwrap()
            .await
            .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let mut future_hs = ControlHandshakeV4::new(
            HandshakeRole::Client,
            HandshakeMode::Standard,
            make_dev("future-peer", Platform::Linux),
            ControlCapabilities::NONE,
        );
        future_hs.protocol_version = PROTOCOL_VERSION_V4 + 1;
        let payload = encode_v4_handshake(&future_hs).unwrap();
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(STREAM_TAG_CONTROL_V4);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);
        tx.write_all(&frame).await.unwrap();

        let (accept_res, reply_res) =
            tokio::join!(timeout(Duration::from_secs(3), server.accept()), async {
                let mut len_buf = [0u8; 4];
                timeout(Duration::from_secs(2), rx.read_exact(&mut len_buf))
                    .await
                    .unwrap()
                    .unwrap();
                let reply_len = u32::from_be_bytes(len_buf) as usize;
                let mut reply_buf = vec![0u8; reply_len];
                rx.read_exact(&mut reply_buf).await.unwrap();
                decode_v4_handshake(&reply_buf).unwrap()
            });
        let err = accept_res.unwrap().expect_err("version mismatch must fail");
        assert!(
            matches!(
                err,
                unbezel_transport::TransportError::VersionMismatch {
                    local_version: PROTOCOL_VERSION_V4,
                    remote_version,
                    ..
                } if remote_version == PROTOCOL_VERSION_V4 + 1
            ),
            "expected VersionMismatch, got: {err:?}"
        );
        assert_eq!(reply_res.protocol_version, PROTOCOL_VERSION_V4);
        assert_eq!(reply_res.role, HandshakeRole::Server);
        conn.close(0u32.into(), b"done");
    }

    raw_ep.close(0u32.into(), b"done");
    server.close("done");
}
