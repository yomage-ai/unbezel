#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_core::extract_sms_otp;
use unbezel_mobile::{MobileAction, MobileUiConfig, MobileUiStore};
use unbezel_runtime::{parse_relay_uri, parse_ssh_config};

fuzz_target!(|data: &[u8]| {
    let _ = serde_json::from_slice::<MobileAction>(data);
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(data) {
        let mut store = MobileUiStore::new(MobileUiConfig::ios(), "FUZZ-FP".to_owned());
        store.apply_runtime_event(&val);
        let _ = store.next_snapshot();
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = parse_relay_uri(text);
        let _ = parse_ssh_config(text);
        let _ = extract_sms_otp(text);
    }
});
