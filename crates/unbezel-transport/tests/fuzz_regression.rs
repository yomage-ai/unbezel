//! Malformed-input & path-traversal fuzz-regression suite for `unbezel-transport`.

use std::net::Ipv4Addr;
use std::path::Component;

use unbezel_transport::{
    bulk::sanitize_relative_path,
    quic::{
        PUNCH_OP_ACK, PUNCH_OP_PROBE, decode_p2p_punch_packet, encode_p2p_punch_packet,
        parse_dns_a_response,
    },
};

#[test]
fn sanitize_relative_path_rejects_traversal_absolute_and_windows_drive_escapes() {
    let hostile_paths = [
        "",
        ".",
        "..",
        "...",
        "   ",
        "../secret.txt",
        "..\\secret.txt",
        "a/../../etc/passwd",
        "a\\..\\..\\Windows\\System32\\cmd.exe",
        "/etc/passwd",
        "\\Windows\\win.ini",
        "//server/share/file.txt",
        "\\\\server\\share\\file.txt",
        "\\\\?\\C:\\Windows\\win.ini",
        "\\\\.\\COM1",
        "C:\\Users\\admin\\file.txt",
        "C:/Users/admin/file.txt",
        "c:relative-drive.txt",
        "sub中文/C:",
        "sub中文/C:evil.txt",
        "nested/d:/escape.txt",
        "foo:bar",
        "file.txt:zone.identifier",
        "sub/file.txt:$DATA",
        ":stream",
        "CON",
        "sub/con.txt",
        "sub/NUL",
        "sub/COM1.log",
        "sub/lpt9",
        "sub/.. ",
        "foo\0bar.txt",
        "foo\nbar.txt",
        "foo/bar/..",
    ];

    for raw in hostile_paths {
        assert!(
            sanitize_relative_path(raw).is_err(),
            "hostile path `{raw:?}` must be rejected"
        );
    }

    for valid in [
        "clips/demo.mp4",
        "相册/周末/02.jpg",
        "nested/report (2).bin",
        ".gitignore",
        "./docs/a.txt",
        "sub/console.txt",
        "sub/com10.txt",
        "$bҷ", // Nightly fuzz_transport_paths_and_p2p, 2026-12-30
        "相册/📷.jpg",
        "abé",
        "a图",
    ] {
        assert!(
            sanitize_relative_path(valid).is_ok(),
            "valid path `{valid:?}` must be accepted"
        );
    }

    // Also fuzz thousands of generated path strings: any accepted path MUST contain strictly
    // `Component::Normal` segments and never `ParentDir`/`RootDir`/`Prefix` or colon/NUL forms.
    let alphabet = [
        "a", "b", ".", "..", "/", "\\", ":", "C:", "\0", " ", "~", "中文", "sub",
    ];
    let mut x = 0x1234_5678_9ABC_DEF0u64;
    for _ in 0..2_000 {
        let mut s = String::new();
        let parts = ((x >> 56) as usize % 6) + 1;
        for _ in 0..parts {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            s.push_str(alphabet[(x >> 48) as usize % alphabet.len()]);
        }
        if let Ok(clean) = sanitize_relative_path(&s) {
            assert!(!clean.is_absolute(), "accepted absolute path from `{s:?}`");
            for comp in clean.components() {
                let Component::Normal(seg) = comp else {
                    panic!("accepted non-normal component {comp:?} from `{s:?}`");
                };
                let seg_str = seg
                    .to_str()
                    .unwrap_or_else(|| panic!("non-UTF8 segment from `{s:?}`"));
                assert!(
                    !seg_str.contains([':', '/', '\\']) && !seg_str.chars().any(char::is_control),
                    "accepted unsafe segment `{seg_str:?}` from `{s:?}`"
                );
            }
        }
    }
}

#[test]
fn p2p_punch_packet_decoder_rejects_malformed_and_forged_tokens() {
    let secret = [0x5Au8; 16];
    let wrong = [0xA5u8; 16];

    let probe = encode_p2p_punch_packet(PUNCH_OP_PROBE, secret);
    assert_eq!(
        decode_p2p_punch_packet(&probe, secret),
        Some(PUNCH_OP_PROBE)
    );
    assert_eq!(decode_p2p_punch_packet(&probe, wrong), None);

    let ack = encode_p2p_punch_packet(PUNCH_OP_ACK, secret);
    assert_eq!(decode_p2p_punch_packet(&ack, secret), Some(PUNCH_OP_ACK));

    // Bit-flip every byte of a valid packet; non-reserved bytes must fail or alter op safely.
    for idx in 0..probe.len() {
        let mut mutated = probe;
        mutated[idx] ^= 0x01;
        if (0..4).contains(&idx) || (8..24).contains(&idx) {
            assert_eq!(
                decode_p2p_punch_packet(&mutated, secret),
                None,
                "mutated byte {idx} must invalidate UBHP packet"
            );
        }
    }

    // Arbitrary truncated/oversized inputs must never panic.
    for len in 0..64 {
        let mut buf = vec![0u8; len];
        if len >= 4 {
            buf[0..4].copy_from_slice(b"UBHP");
        }
        assert_eq!(decode_p2p_punch_packet(&buf, secret), None);
    }
}

#[test]
fn dns_a_response_parser_survives_malformed_packets_and_filters_private_ips() {
    // 1. Valid response with one private IP (10.0.0.1), one Fake-IP (198.18.0.5), and one public IP (1.1.1.1).
    let tx_id: u16 = 0x4242;
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&[0x81, 0x80]); // standard response, NOERROR
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    pkt.extend_from_slice(&3u16.to_be_bytes()); // ANCOUNT=3
    pkt.extend_from_slice(&[0, 0, 0, 0]); // NSCOUNT, ARCOUNT
    // Question: "a.b\0", QTYPE=A, QCLASS=IN
    pkt.extend_from_slice(&[1, b'a', 1, b'b', 0, 0, 1, 0, 1]);
    for ip in [[10, 0, 0, 1], [198, 18, 0, 5], [1, 1, 1, 1]] {
        pkt.extend_from_slice(&[0xC0, 0x0C]); // compressed pointer
        pkt.extend_from_slice(&[0, 1, 0, 1]); // A / IN
        pkt.extend_from_slice(&[0, 0, 0, 60]); // TTL
        pkt.extend_from_slice(&[0, 4]); // RDLENGTH=4
        pkt.extend_from_slice(&ip);
    }
    assert_eq!(
        parse_dns_a_response(&pkt, tx_id),
        vec![Ipv4Addr::new(1, 1, 1, 1)]
    );
    assert!(parse_dns_a_response(&pkt, tx_id.wrapping_add(1)).is_empty());

    // 2. Hostile compression pointers, oversized counts, and truncated records must never panic.
    let crafted: &[&[u8]] = &[
        b"",
        &[0x42, 0x42, 0x81, 0x80, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0],
        &[0x42, 0x42, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0xC0], // truncated ptr
        &[0x42, 0x42, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0x40, 0x00], // reserved label bits
        &[
            0x42, 0x42, 0x81, 0x80, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 1, 0xFF, 0xFF,
        ],
    ];
    for raw in crafted {
        assert!(parse_dns_a_response(raw, tx_id).is_empty());
    }

    let mut x = 0xDEAD_BEEF_CAFE_BABEu64;
    for iter in 0..2_000u64 {
        let len = (iter as usize * 13) % 160;
        let mut raw = Vec::with_capacity(len);
        for _ in 0..len {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            raw.push((x >> 56) as u8);
        }
        if raw.len() >= 4 {
            raw[0] = 0x42;
            raw[1] = 0x42;
            raw[2] |= 0x80;
            raw[3] &= 0xF0;
        }
        for ip in parse_dns_a_response(&raw, tx_id) {
            assert!(!ip.is_private() && !ip.is_loopback() && !ip.is_unspecified());
        }
    }
}

#[test]
fn relay_uri_rejects_non_ascii_scheme_boundaries_without_echoing_secrets() {
    use unbezel_transport::quic::RelayProfileUri;

    for ch in ['é', '中', '🦀'] {
        for offset in 1..ch.len_utf8() {
            let prefix = "x".repeat("unbezel-relay://".len() - offset);
            let input = format!("{prefix}{ch}host?token=private-value");
            let error = RelayProfileUri::parse(&input).unwrap_err();
            assert!(error.contains("scheme"));
            assert!(!error.contains("private-value"));
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn relay_discovery_query_and_sse_parsing_enforce_utf8_bounds_and_strip_controls() {
    use unbezel_transport::{
        MAX_RELAY_DISCOVERY_FIELD_BYTES, PeerFingerprint, RelayDiscoveryCard,
        decode_relay_discovery_query, encode_relay_discovery_query, parse_relay_presence_payload,
    };

    let fp_local = PeerFingerprint([0x3A; 32]);
    let fp_peer = PeerFingerprint([0x7B; 32]);

    // 1. Multi-byte UTF-8 (2B, 3B, 4B scalars) crossing the 128-byte limit at every possible offset
    //    plus embedded C0/DEL/C1 control characters must never panic, must strip all control chars,
    //    and must stay `<= 128` UTF-8 bytes on both query roundtrip and SSE JSON parsing.
    for ch in ['é', '中', '🦀'] {
        for prefix_ascii in 120..=132 {
            let raw_val = format!(
                "{}\0\r\n\u{0085}{}{}{}",
                "a".repeat(prefix_ascii),
                ch,
                ch,
                "tail"
            );
            let card = RelayDiscoveryCard {
                device_id: raw_val.clone(),
                name: raw_val.clone(),
                platform: raw_val.clone(),
                protocol_version: 4,
                app_version: raw_val.clone(),
                supports_tables: true,
                discoverable: true,
            };

            let query = encode_relay_discovery_query(fp_local, Some(&card));
            let decoded = decode_relay_discovery_query(&query)
                .expect("encoded discovery query must decode")
                .expect("discoverable card must roundtrip");
            for field in [
                &decoded.device_id,
                &decoded.name,
                &decoded.platform,
                &decoded.app_version,
            ] {
                assert!(field.len() <= MAX_RELAY_DISCOVERY_FIELD_BYTES);
                assert!(!field.chars().any(char::is_control));
            }

            let sse_json = serde_json::json!({
                "online": [fp_peer.full_hex()],
                "peers": [{
                    "fp": fp_peer.full_hex(),
                    "discoverable": true,
                    "id": raw_val,
                    "name": raw_val,
                    "platform": raw_val,
                    "proto": 4,
                    "app_ver": raw_val,
                    "supports_tables": true,
                }]
            })
            .to_string();
            let (online, peers) =
                parse_relay_presence_payload(&sse_json).expect("valid SSE presence JSON");
            assert_eq!(online, vec![fp_peer.full_hex()]);
            assert_eq!(peers.len(), 1);
            let parsed_card = peers[0].card.as_ref().expect("discoverable card");
            for field in [
                &parsed_card.device_id,
                &parsed_card.name,
                &parsed_card.platform,
                &parsed_card.app_version,
            ] {
                assert!(field.len() <= MAX_RELAY_DISCOVERY_FIELD_BYTES);
                assert!(!field.chars().any(char::is_control));
            }
        }
    }

    // 2. Non-discoverable cards must omit identifying metadata in outbound queries AND hide card
    //    metadata in SSE parsing even if a remote server sends `id`/`name` with `discoverable: false`.
    let hidden = RelayDiscoveryCard {
        device_id: "secret-office-id".to_owned(),
        name: "Secret Office Mac".to_owned(),
        platform: "macOS".to_owned(),
        protocol_version: 4,
        app_version: "0.4.0".to_owned(),
        supports_tables: true,
        discoverable: false,
    };
    let hidden_q = encode_relay_discovery_query(fp_local, Some(&hidden));
    assert!(!hidden_q.contains("secret-office-id"));
    assert!(!hidden_q.contains("Secret"));
    assert_eq!(decode_relay_discovery_query(&hidden_q).unwrap(), None);

    let legacy_sse = serde_json::json!({
        "online": [fp_peer.full_hex()],
    })
    .to_string();
    let (_, legacy_peers) = parse_relay_presence_payload(&legacy_sse).unwrap();
    assert_eq!(legacy_peers.len(), 1);
    assert!(legacy_peers[0].card.is_none());

    let leaky_non_disc_sse = serde_json::json!({
        "online": [fp_peer.full_hex()],
        "peers": [{
            "fp": fp_peer.full_hex(),
            "discoverable": false,
            "id": "should-be-hidden",
            "name": "Should Be Hidden",
        }]
    })
    .to_string();
    let (_, non_disc_peers) = parse_relay_presence_payload(&leaky_non_disc_sse).unwrap();
    assert_eq!(non_disc_peers.len(), 1);
    assert!(non_disc_peers[0].card.is_none());

    // 3. Malformed percent-escapes, invalid UTF-8 sequences, oversized parameters, and fuzz inputs
    //    must never panic or echo secret substrings.
    let fp_hex = fp_local.full_hex();
    let secret = "super-secret-bearer-value-998877";
    let malformed_queries = [
        String::new(),
        format!("fp={fp_hex}&disc=2&name={secret}"),
        format!("fp={fp_hex}&disc=1&tea=maybe&name={secret}"),
        format!("fp={fp_hex}&disc=1&proto=70000&name={secret}"),
        format!("fp={fp_hex}&disc=1&name=%"),
        format!("fp={fp_hex}&disc=1&name=%2"),
        format!("fp={fp_hex}&disc=1&name=%ZZ{secret}"),
        format!("fp={fp_hex}&disc=1&name=%E4%B8{secret}"),
        format!("fp={fp_hex}&disc=1&name=%C0%AF{secret}"),
        format!("fp={fp_hex}&disc=1&name=%ED%A0%80{secret}"),
        format!("fp={fp_hex}&disc=1&name=%FF{secret}"),
        format!("fp={fp_hex}&disc=1&name={}", "a".repeat(3000)),
    ];
    for bad in &malformed_queries {
        let err = decode_relay_discovery_query(bad).expect_err("malformed query must be rejected");
        assert!(
            !err.contains(secret),
            "discovery query error leaked secret: {err}"
        );
    }

    let tokens = [
        "fp=",
        &fp_hex,
        "&",
        "=",
        "disc=1",
        "disc=0",
        "name=",
        "id=",
        "%E4%B8%AD",
        "%F0%9F%A6%80",
        "%FF",
        "%00",
        "%0D%0A",
        "%2",
        "🦀中é",
    ];
    let mut state = 0xCAFE_F00D_1234_5678u64;
    for _ in 0..2_000 {
        let mut q = String::new();
        let parts = ((state >> 56) as usize % 8) + 1;
        for _ in 0..parts {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            q.push_str(tokens[(state >> 48) as usize % tokens.len()]);
        }
        if let Ok(Some(card)) = decode_relay_discovery_query(&q) {
            assert!(card.discoverable);
            assert!(card.device_id.len() <= MAX_RELAY_DISCOVERY_FIELD_BYTES);
            assert!(card.name.len() <= MAX_RELAY_DISCOVERY_FIELD_BYTES);
            assert!(card.platform.len() <= MAX_RELAY_DISCOVERY_FIELD_BYTES);
            assert!(card.app_version.len() <= MAX_RELAY_DISCOVERY_FIELD_BYTES);
            assert!(!card.name.chars().any(char::is_control));
        }
        let _ = parse_relay_presence_payload(&q);
    }
}

#[tokio::test]
async fn relay_uri_and_control_errors_never_leak_bearer_tokens() {
    use std::time::Duration;
    use unbezel_transport::{
        PeerFingerprint, RelayControlEndpoint, RelayDiscoveryCard, RelayPresenceClient,
        RelayPresenceEvent, RelayProfileUri, rendezvous_pair_via_relay,
    };

    let secret = "bearer-secret-tok-dont-leak-4242";
    let pin = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    let valid_uri = RelayProfileUri {
        control_addr: "127.0.0.1:44781".to_owned(),
        tls_sha256_pin: pin.to_owned(),
        bearer_token: secret.to_owned(),
        name: Some("测试节点".to_owned()),
    };
    assert!(!format!("{valid_uri:?}").contains(secret));
    assert!(!format!("{:?}", valid_uri.to_endpoint()).contains(secret));

    for bad_uri in [
        format!("http://127.0.0.1:44781?pin={pin}&token={secret}"),
        format!("unbezel-relay://127.0.0.1?pin={pin}&token={secret}"),
        format!("unbezel-relay://127.0.0.1:44781?pin=bad&token={secret}"),
        format!("unbezel-relay://127.0.0.1:44781?pin={pin}&token={secret}%0D%0A"),
        format!("unbezel-relay://127.0.0.1:44781?pin={pin}&token={secret}%FF"),
        format!("unbezel-relay://127.0.0.1:44781?pin={pin}&token={secret}#frag"),
    ] {
        let err = RelayProfileUri::parse(&bad_uri).unwrap_err();
        assert!(
            !err.contains(secret),
            "URI error leaked bearer token: {err}"
        );
    }

    let bad_ep = RelayControlEndpoint {
        control_addr: "127.0.0.1:9".to_owned(),
        bearer_token: format!("{secret}\r\nX-Inject: 1"),
        tls_sha256_pin: pin.to_owned(),
    };
    let fp_a = PeerFingerprint([0x11; 32]);
    let fp_b = PeerFingerprint([0x22; 32]);
    let pair_err = rendezvous_pair_via_relay(&bad_ep, fp_a, fp_b, Some(60), false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !pair_err.contains(secret),
        "rendezvous_pair_via_relay error leaked token: {pair_err}"
    );

    let card = RelayDiscoveryCard {
        device_id: "mac".to_owned(),
        name: "Mac".to_owned(),
        platform: "macOS".to_owned(),
        protocol_version: 4,
        app_version: "0.4.0".to_owned(),
        supports_tables: true,
        discoverable: true,
    };
    let (handle, mut rx) = RelayPresenceClient::spawn_with_card(bad_ep, fp_a, Some(card));
    if let Ok(Some(RelayPresenceEvent::Disconnected(reason))) =
        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
    {
        assert!(
            !reason.contains(secret),
            "SSE Disconnected event leaked bearer token: {reason}"
        );
    }
    handle.stop();
}
