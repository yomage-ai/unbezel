#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_transport::{bulk::sanitize_relative_path, quic::decode_p2p_punch_packet};

fuzz_target!(|data: &[u8]| {
    let _ = decode_p2p_punch_packet(data, [0x5Au8; 16]);
    if let Ok(s) = std::str::from_utf8(data)
        && let Ok(clean) = sanitize_relative_path(s)
    {
        assert!(!clean.is_absolute());
        for comp in clean.components() {
            assert!(matches!(comp, std::path::Component::Normal(_)));
        }
    }
});
