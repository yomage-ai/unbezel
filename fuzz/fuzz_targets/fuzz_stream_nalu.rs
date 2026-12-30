#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_stream_hw::{
    ParameterSets, VideoCodec,
    nalu::{
        avcc_to_annex_b, ensure_annex_b_keyframe_parameter_sets, parse_annex_b_to_avcc,
        split_annex_b,
    },
};

fuzz_target!(|data: &[u8]| {
    let nalus = split_annex_b(data);
    for nal in nalus {
        assert!(!nal.is_empty());
    }
    let _ = avcc_to_annex_b(data, 1, None);
    let _ = avcc_to_annex_b(data, 2, None);
    let _ = avcc_to_annex_b(data, 4, None);

    let _ = parse_annex_b_to_avcc(VideoCodec::H264, data);
    let _ = parse_annex_b_to_avcc(VideoCodec::Hevc, data);

    let mut scratch = data.to_vec();
    let mut cached: Option<ParameterSets> = None;
    let _ = ensure_annex_b_keyframe_parameter_sets(
        VideoCodec::Hevc,
        &mut scratch,
        &mut cached,
        data.first().is_some_and(|b| (b & 1) != 0),
    );
});
