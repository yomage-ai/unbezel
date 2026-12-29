//! Malformed-input & path-traversal fuzz-regression suite for `unbezel-transport`.

use std::path::Component;

use unbezel_transport::{
    bulk::sanitize_relative_path,
    quic::{PUNCH_OP_ACK, PUNCH_OP_PROBE, decode_p2p_punch_packet, encode_p2p_punch_packet},
};

#[test]
fn sanitize_relative_path_rejects_traversal_absolute_and_windows_drive_escapes() {
    let hostile_paths = [
        "",
        ".",
        "..",
        "../secret.txt",
        "..\\secret.txt",
        "a/../../etc/passwd",
        "a\\..\\..\\Windows\\System32\\cmd.exe",
        "/etc/passwd",
        "\\Windows\\win.ini",
        "//server/share/file.txt",
        "\\\\server\\share\\file.txt",
        "C:\\Users\\admin\\file.txt",
        "C:/Users/admin/file.txt",
        "c:relative-drive.txt",
        "foo\0bar.txt",
        "foo/bar/..",
    ];

    for raw in hostile_paths {
        assert!(
            sanitize_relative_path(raw).is_err(),
            "hostile path `{raw:?}` must be rejected"
        );
    }

    // Also fuzz thousands of generated path strings: any accepted path MUST contain strictly
    // `Component::Normal` segments and never `ParentDir`/`RootDir`/`Prefix`.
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
                assert!(
                    matches!(comp, Component::Normal(_)),
                    "accepted non-normal component {comp:?} from `{s:?}`"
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
    assert_eq!(decode_p2p_punch_packet(&probe, secret), Some(PUNCH_OP_PROBE));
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
