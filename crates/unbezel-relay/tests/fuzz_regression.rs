//! Malformed-input & fuzz-regression suite for `unbezel-relay` public-facing UDP data/control plane
//! and hand-written HTTP/1.1 + SSE control plane.

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use unbezel_relay::{
    Binding, Config, DynamicConfig, DynamicGrant, DynamicPeer, DynamicRouter, Grant, RelayServer,
    Router, ServerConfig, TlsMode,
};
use unbezel_relay_proto::{
    CONTROL_PACKET, ControlPacket, MAX_PACKET, Packet, decode_stun_binding_response,
    parse_stun_binding_request,
};

fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        out.push((x >> 56) as u8);
    }
    out
}

#[test]
#[allow(clippy::too_many_lines)]
fn hostile_udp_packets_never_panic_or_forward_in_static_and_dynamic_routers() {
    let now = Instant::now();
    let peer_a = SocketAddr::from((Ipv4Addr::LOCALHOST, 41_001));
    let peer_b = SocketAddr::from((Ipv4Addr::LOCALHOST, 41_002));
    let attacker = SocketAddr::from((Ipv4Addr::new(198, 51, 100, 9), 55_555));

    let grant = Grant {
        id: 1,
        generation: 1,
        peers: [
            Binding {
                account: 7,
                fingerprint: [0xA1; 32],
                addr: peer_a,
                secret: [0x11; 32],
            },
            Binding {
                account: 7,
                fingerprint: [0xB2; 32],
                addr: peer_b,
                secret: [0x22; 32],
            },
        ],
    };
    let mut router = Router::new(
        Config {
            grants: vec![grant],
            ttl_secs: 60,
            packets_per_second: 10_000,
            bytes_per_second: 10_000_000,
            allowance_bytes: 100_000_000,
        },
        now,
    )
    .expect("build static router");

    let mut dyn_router = DynamicRouter::new(DynamicConfig::default(), now).expect("dynamic router");
    let now_ns = dyn_router.now_ns(now);
    dyn_router
        .install_grant(
            &DynamicGrant {
                id: 1,
                generation: 1,
                account: 7,
                ttl_secs: 60,
                peers: [
                    DynamicPeer {
                        fingerprint: [0xA1; 32],
                        secret: [0x11; 32],
                        prebound: Some(peer_a),
                    },
                    DynamicPeer {
                        fingerprint: [0xB2; 32],
                        secret: [0x22; 32],
                        prebound: Some(peer_b),
                    },
                ],
                quota: None,
            },
            now_ns,
        )
        .expect("install dynamic grant");

    let mut structured_attacks: Vec<Vec<u8>> = vec![
        vec![],
        vec![0; 1],
        vec![0xFF; MAX_PACKET + 64],
        b"UBR3".to_vec(),
        b"UBRC".to_vec(),
        [b"UBR3".as_slice(), &[0u8; 40]].concat(),
        [b"UBRC".as_slice(), &[0u8; CONTROL_PACKET - 4]].concat(),
        [
            &[0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xA4, 0x42][..],
            &[0u8; 12],
        ]
        .concat(), // valid STUN request
        [
            &[0x01, 0x01, 0xFF, 0xFF, 0x21, 0x12, 0xA4, 0x42][..],
            &[0u8; 36],
        ]
        .concat(), // malformed STUN response with oversized msg_len
    ];

    for seed in 0..512u64 {
        let len = (seed as usize * 37) % (MAX_PACKET + 32);
        let mut pkt = lcg_bytes(seed, len);
        if seed % 4 == 0 && pkt.len() >= 4 {
            pkt[0..4].copy_from_slice(b"UBR3");
        } else if seed % 4 == 1 && pkt.len() >= 4 {
            pkt[0..4].copy_from_slice(b"UBRC");
        }
        structured_attacks.push(pkt);
    }

    let router_now_ns = router.now_ns(now);
    for pkt in &structured_attacks {
        let _ = Packet::parse(pkt);
        let _ = ControlPacket::parse(pkt);
        let _ = parse_stun_binding_request(pkt);
        let _ = decode_stun_binding_response(pkt, [0u8; 12]);
        assert!(
            router.prepare_forward_ns(router_now_ns, attacker, pkt).is_none(),
            "static router must never forward unauthenticated/hostile packet"
        );
        assert!(
            router.prepare_forward_ns(router_now_ns, peer_a, pkt).is_none(),
            "static router must reject forged packet even from bound peer IP"
        );
        assert!(
            dyn_router.prepare_forward_ns(now_ns, attacker, pkt).is_none(),
            "dynamic router must reject hostile packet"
        );
    }

    assert_eq!(router.stats().forwarded, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_http_parser_survives_malformed_requests_and_stays_healthy() {
    let server = RelayServer::start(ServerConfig {
        udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        public_host: Some("127.0.0.1".to_owned()),
        control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        metrics_listen: Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        workers: 1,
        dynamic: DynamicConfig::default(),
        default_ttl_secs: 60,
        admin_token: Some("admin-fuzz-token".to_owned()),
        account_tokens: vec![(1, "acct-fuzz-token".to_owned())],
        tls: TlsMode::SelfSignedEphemeral {
            sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
        },
    })
    .await
    .expect("start relay server");

    let metrics_addr = server.metrics_addr().expect("metrics listener");

    // Exercise the hand-written HTTP/1.1 parser over plain TCP (`metrics_listen` uses the exact
    // same `read_http_request` / `serve_http_connection` parser path as TLS control).
    let oversized_hdr = format!("GET /healthz HTTP/1.1\r\nX-Junk: {}\r\n\r\n", "A".repeat(10_000));
    let raw_payloads: Vec<&[u8]> = vec![
        b"",
        b"\r\n\r\n",
        b"GARBAGE_NO_SPACES\r\n\r\n",
        b"\xFF\xFE\xFD\r\n\r\n",
        b"POST /metrics HTTP/1.1\r\nContent-Length: notanumber\r\n\r\n",
        b"POST /metrics HTTP/1.1\r\nContent-Length: 999999999\r\n\r\n",
        b"POST /metrics HTTP/1.1\r\nContent-Length: 100\r\n\r\nshort",
        b"GET /../../etc/passwd?a=1&b= HTTP/1.1\r\nAuthorization: Bearer \r\n\r\n",
        oversized_hdr.as_bytes(),
    ];

    for payload in raw_payloads {
        let mut tcp = timeout(Duration::from_secs(2), TcpStream::connect(metrics_addr))
            .await
            .expect("connect timeout")
            .expect("connect");
        let _ = tcp.write_all(payload).await;
        let _ = tcp.shutdown().await;
        let mut sink = Vec::new();
        let _ = timeout(Duration::from_secs(2), tcp.read_to_end(&mut sink)).await;
    }

    // Immediately verify a legitimate `/healthz` request still gets `200 OK`.
    let mut tcp = TcpStream::connect(metrics_addr).await.expect("connect healthz");
    tcp.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write healthz");
    let mut resp = String::new();
    tcp.read_to_string(&mut resp).await.expect("read healthz");
    assert!(
        resp.starts_with("HTTP/1.1 200 OK"),
        "relay HTTP server degraded after malformed inputs: {resp}"
    );

    server.shutdown().await;
}

#[test]
fn relay_http_head_and_token_file_parsers_reject_hostile_inputs() {
    use unbezel_relay::{extract_query_param, parse_http_request_head, parse_token_file_str};

    let head = parse_http_request_head(
        b"POST /v1/rendezvous?fp=abcd&mode=media HTTP/1.1\r\nContent-Length: 42\r\nAuthorization: Bearer secret-tok\r\n",
    )
    .expect("valid head");
    assert_eq!(head.method, "POST");
    assert_eq!(head.path, "/v1/rendezvous");
    assert_eq!(
        extract_query_param(head.query.as_deref(), "fp"),
        Some("abcd")
    );
    assert_eq!(head.content_length, 42);
    assert_eq!(head.bearer_token.as_deref(), Some("secret-tok"));
    // Debug must never leak bearer_token secret
    assert!(!format!("{head:?}").contains("secret-tok"));

    for bad in [
        b"".as_slice(),
        b"ONLYMETHOD",
        b"\xFF\xFE / HTTP/1.1",
        b"GET / HTTP/1.1\r\nContent-Length: -1",
        b"GET / HTTP/1.1\r\nContent-Length: 999999999",
    ] {
        assert!(parse_http_request_head(bad).is_err());
    }
    assert!(parse_http_request_head(&vec![b'A'; 16_384]).is_err());

    let tf = parse_token_file_str("# comment\nadmin:0123456789abcdef\n1:fedcba9876543210\n")
        .expect("valid token file");
    assert!(tf.admin_token.is_some());
    assert_eq!(tf.account_tokens.len(), 1);
    for bad_tf in [
        "",
        "# only comment",
        "no_colon_line",
        "admin:short",
        "0:0123456789abcdef",
        "notnum:0123456789abcdef",
        "admin:0123456789abcdef\nadmin:fedcba9876543210",
        "1:0123456789abcdef\n1:fedcba9876543210",
    ] {
        assert!(parse_token_file_str(bad_tf).is_err());
    }
}
