#![no_main]

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Instant,
};

use libfuzzer_sys::fuzz_target;
use unbezel_relay::{Binding, Config, Grant, Router};
use unbezel_relay_proto::{
    ControlPacket, Packet, decode_stun_binding_response, parse_stun_binding_request,
};

fuzz_target!(|data: &[u8]| {
    let _ = Packet::parse(data);
    let _ = ControlPacket::parse(data);
    let _ = parse_stun_binding_request(data);
    let _ = decode_stun_binding_response(data, [0u8; 12]);

    let now = Instant::now();
    let peer_a = SocketAddr::from((Ipv4Addr::LOCALHOST, 41_001));
    let peer_b = SocketAddr::from((Ipv4Addr::LOCALHOST, 41_002));
    let grant = Grant {
        id: 1,
        generation: 1,
        peers: [
            Binding {
                account: 1,
                fingerprint: [0xA1; 32],
                addr: peer_a,
                secret: [0x11; 32],
            },
            Binding {
                account: 1,
                fingerprint: [0xB2; 32],
                addr: peer_b,
                secret: [0x22; 32],
            },
        ],
    };
    if let Ok(mut router) = Router::new(
        Config {
            grants: vec![grant],
            ttl_secs: 60,
            packets_per_second: 10_000,
            bytes_per_second: 10_000_000,
            allowance_bytes: 100_000_000,
        },
        now,
    ) {
        let now_ns = router.now_ns(now);
        let _ = router.prepare_forward_ns(now_ns, peer_a, data);
    }
});
