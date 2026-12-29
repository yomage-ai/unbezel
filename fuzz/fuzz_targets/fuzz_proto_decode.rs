#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_proto::{AgentAction, ControlMessage, DatagramFrame, decode_frame};

fuzz_target!(|data: &[u8]| {
    let _ = decode_frame::<ControlMessage>(data);
    let _ = decode_frame::<DatagramFrame>(data);
    let _ = decode_frame::<AgentAction>(data);
});
