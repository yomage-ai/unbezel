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
