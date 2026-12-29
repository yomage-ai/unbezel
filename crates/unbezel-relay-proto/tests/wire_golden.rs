//! Golden wire-format test vectors for `unbezel-relay-proto` (`UBR3`, `UBRC`, RFC 5389 STUN).
//!
//! Pins exact byte layouts and HMAC-SHA256-128 tags so relay nodes and clients across versions
//! remain strictly wire-compatible.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use unbezel_relay_proto::{
    CONTROL_FLAG_PEER_BOUND, CONTROL_PACKET, Circuit, ControlFrame, ControlOp, ControlPacket,
    HEADER, Key, MAX_PACKET, Packet, STUN_HEADER_LEN, STUN_MAX_RESPONSE_LEN, TAG, Ticket,
    decode_stun_binding_response, encode_stun_binding_request, encode_stun_binding_response_into,
    parse_stun_binding_request,
};

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[test]
fn ubr3_data_frame_golden_wire_vector() {
    let secret = [0x42u8; 32];
    let circuit = Circuit {
        id: 0x0102_0304_0506_0708,
        generation: 0x0000_0007,
    };
    let ticket = Ticket::new(circuit, &secret);
    let key = Key::new(&secret);
    let payload = b"unbezel-ubr3-v0.3.0";
    let mut buf = [0u8; MAX_PACKET];
    let wire = ticket.encode(0x1122_3344_5566_7788, payload, &mut buf).expect("encode ubr3");

    assert_eq!(wire.len(), HEADER + payload.len() + TAG);
    assert_eq!(&wire[0..4], b"UBR3");
    assert_eq!(&wire[4..8], &7u32.to_be_bytes());
    assert_eq!(&wire[8..16], &0x0102_0304_0506_0708u64.to_be_bytes());
    assert_eq!(&wire[16..24], &0x1122_3344_5566_7788u64.to_be_bytes());
    assert_eq!(&wire[24..24 + payload.len()], payload);

    // Pin exact HMAC-SHA256-128 tag computed by `ring` for this canonical vector.
    let expected_tag = key.sign_tag(&wire[..HEADER + payload.len()]);
    assert_eq!(&wire[HEADER + payload.len()..], &expected_tag);
    assert_eq!(
        to_hex(&expected_tag),
        "90434afd9ae72b62ad4b5a64430127a0",
        "UBR3 HMAC-SHA256-128 tag vector changed!"
    );

    let parsed = Packet::parse(wire).expect("parse ubr3");
    assert_eq!(parsed.circuit(), circuit);
    let (seq, dec_payload) = parsed.verify_with_key(circuit, &key).expect("verify ubr3");
    assert_eq!(seq, 0x1122_3344_5566_7788);
    assert_eq!(dec_payload, payload);
}

#[test]
fn ubrc_control_frame_golden_wire_vector() {
    let secret = [0x17u8; 32];
    let key = Key::new(&secret);
    let frame = ControlFrame {
        op: ControlOp::BindAck,
        side: 1,
        flags: CONTROL_FLAG_PEER_BOUND,
        circuit: Circuit {
            id: 0xDEAD_BEEF_CAFE_BABE,
            generation: 3,
        },
        seq: 99,
        token: [0xAB; TAG],
    };

    let mut buf = [0u8; CONTROL_PACKET];
    let wire = frame.encode_with_key(&key, &mut buf).expect("encode ubrc");
    assert_eq!(wire.len(), 60);
    assert_eq!(&wire[0..4], b"UBRC");
    assert_eq!(wire[4], ControlOp::BindAck as u8);
    assert_eq!(wire[5], 1);
    assert_eq!(&wire[6..8], &CONTROL_FLAG_PEER_BOUND.to_be_bytes());
    assert_eq!(
        to_hex(&wire[44..60]),
        "cd64dc6531c0df0df672911f382d1786",
        "UBRC HMAC-SHA256-128 tag vector changed!"
    );

    let parsed = ControlPacket::parse(wire).expect("parse ubrc");
    let verified = parsed
        .verify_with_key(frame.circuit, frame.side, &key)
        .expect("verify ubrc");
    assert_eq!(verified, frame);
}

#[test]
fn rfc5389_stun_golden_vectors() {
    let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let req = encode_stun_binding_request(tx_id);
    assert_eq!(req.len(), STUN_HEADER_LEN);
    assert_eq!(
        to_hex(&req),
        "000100002112a4420102030405060708090a0b0c",
        "RFC 5389 STUN Binding Request bytes drifted!"
    );
    assert_eq!(parse_stun_binding_request(&req), Some(tx_id));

    let v4_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)), 54_321);
    let mut resp_buf = [0u8; STUN_MAX_RESPONSE_LEN];
    let v4_len = encode_stun_binding_response_into(tx_id, v4_addr, &mut resp_buf);
    let resp_v4 = &resp_buf[..v4_len];
    assert_eq!(decode_stun_binding_response(resp_v4, tx_id), Some(v4_addr));
    assert_eq!(
        to_hex(resp_v4),
        "0101000c2112a4420102030405060708090a0b0c002000080001f523ea12d568",
        "RFC 5389 STUN IPv4 XOR-MAPPED-ADDRESS vector drifted!"
    );

    let v6_addr = SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
        44_781,
    );
    let v6_len = encode_stun_binding_response_into(tx_id, v6_addr, &mut resp_buf);
    let resp_v6 = &resp_buf[..v6_len];
    assert_eq!(decode_stun_binding_response(resp_v6, tx_id), Some(v6_addr));
}
