#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_relay::{
    RendezvousRequest, extract_query_param, parse_http_request_head, parse_token_file_str,
};

fuzz_target!(|data: &[u8]| {
    if let Ok(head) = parse_http_request_head(data) {
        let _ = extract_query_param(head.query.as_deref(), "fp");
        let _ = extract_query_param(head.query.as_deref(), "token");
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = parse_token_file_str(text);
        let _ = extract_query_param(Some(text), "fp");
    }
    let _ = serde_json::from_slice::<RendezvousRequest>(data);
});
