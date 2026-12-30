#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_transport::quic::parse_dns_a_response;

fuzz_target!(|data: &[u8]| {
    let tx_id = if data.len() >= 2 {
        u16::from_be_bytes([data[0], data[1]])
    } else {
        0x1234
    };
    let ips = parse_dns_a_response(data, tx_id);
    for ip in ips {
        assert!(!ip.is_loopback());
        assert!(!ip.is_private());
        assert!(!ip.is_unspecified());
    }
    let _ = parse_dns_a_response(data, 0xABCD);
});
