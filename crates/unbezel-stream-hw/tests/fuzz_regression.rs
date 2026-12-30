//! Malformed-input fuzz-regression suite for `unbezel-stream-hw` H.264/HEVC Annex-B & AVCC
//! bitstream parsers.

use unbezel_stream_hw::{
    ParameterSets, VideoCodec,
    nalu::{
        avcc_to_annex_b, ensure_annex_b_keyframe_parameter_sets, parse_annex_b_to_avcc,
        split_annex_b,
    },
};

fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((x >> 56) as u8);
    }
    out
}

#[test]
fn hostile_nalu_and_avcc_inputs_never_panic_or_allocate_unbounded() {
    let crafted: &[&[u8]] = &[
        b"",
        b"\x00",
        b"\x00\x00",
        b"\x00\x00\x01",
        b"\x00\x00\x00\x01",
        b"\x00\x00\x00\x01\x00\x00\x00\x01",
        b"\x00\x00\x01\x65\x00\x00\x00\x00",
        b"\xFF\xFF\xFF\xFF\x65",
        b"\x7F\xFF\xFF\xFF\x65\x01",
        b"\x00\x00\x00\x00\x00\x00\x00\x00",
        b"\x00\x00\x01\x40",
        b"\x00\x00\x01\x42\x01",
        b"\x00\x00\x01\x44\x01\x00\x00\x01\x26",
    ];

    for &buf in crafted {
        let nalus = split_annex_b(buf);
        for nal in &nalus {
            assert!(!nal.is_empty());
        }
        for len_size in [0u8, 1, 2, 3, 4, 8] {
            let _ = avcc_to_annex_b(buf, len_size, None);
        }
        for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
            let _ = parse_annex_b_to_avcc(codec, buf);
            let mut copy = buf.to_vec();
            let mut cached: Option<ParameterSets> = None;
            let _ = ensure_annex_b_keyframe_parameter_sets(codec, &mut copy, &mut cached, true);
        }
    }

    for seed in 1u64..=1_500 {
        let len = (seed as usize * 17) % 256;
        let mut buf = lcg_bytes(seed ^ 0xA5A5_5A5A_1234_5678, len);
        if len >= 4 && seed % 3 == 0 {
            buf[0..4].copy_from_slice(&[0, 0, 0, 1]);
        }
        let nalus = split_annex_b(&buf);
        assert!(nalus.len() <= buf.len());
        let _ = avcc_to_annex_b(&buf, 4, None);
        let _ = avcc_to_annex_b(&buf, 2, None);
        let _ = avcc_to_annex_b(&buf, 1, None);
        let _ = parse_annex_b_to_avcc(VideoCodec::H264, &buf);
        let _ = parse_annex_b_to_avcc(VideoCodec::Hevc, &buf);
    }
}
