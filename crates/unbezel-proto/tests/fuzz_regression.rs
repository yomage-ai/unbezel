//! Malformed-input & fuzz-regression suite for `unbezel-proto` postcard wire decoders.
//!
//! Ensures arbitrary hostile byte slices (including forged huge varint length prefixes, truncated
//! frames, and NaN/Inf floats) never panic or trigger unbounded allocation during decoding.

use proptest::prelude::*;
use unbezel_proto::{AgentAction, ControlMessage, DatagramFrame, decode_frame};

/// Curated adversarial seeds targeting `postcard` varint length prefixes, deeply nested tags,
/// truncated frames, and extreme discriminants.
const ADVERSARIAL_SEEDS: &[&[u8]] = &[
    &[],
    &[0x00],
    &[0xFF],
    &[0xFF; 16],
    &[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F], // Huge string/vec length prefix
    &[0x09, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F], // ClipboardOffer with huge vec prefix
    &[0x17, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F], // RemoteCommandExec with huge args prefix
    &[0x35, 0x01, 0x02, 0xFF, 0xFF, 0xFF, 0x0F], // StreamOffer with forged offer_bytes len
    &[0x3D, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0x0F], // WanP2pSignal::Offer with huge candidates len
    &[0x44, 0x01, 0xFF, 0xFF, 0xFF, 0x0F], // PortalLayoutSync with huge slots len
    &[0x46, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F], // FileDrag::Begin with forged entry count
    &[0x47, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F], // DeviceNotification with huge notification_id len
    &[0x48, 0x01, 0xFF, 0xFF, 0xFF, 0x0F], // DeviceNotificationDismiss with huge notification_id len
    &[0x00, 0x01, 0x00, 0x00, 0xC0, 0x7F, 0x00, 0x00, 0x80, 0x7F], // NaN + Inf floats in Datagram
];

#[test]
fn adversarial_wire_seeds_never_panic_or_oom() {
    for &seed in ADVERSARIAL_SEEDS {
        let _ = decode_frame::<ControlMessage>(seed);
        let _ = decode_frame::<DatagramFrame>(seed);
        let _ = decode_frame::<AgentAction>(seed);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1_024, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_bytes_never_panic_proto_decoders(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let _ = decode_frame::<ControlMessage>(&bytes);
        let _ = decode_frame::<DatagramFrame>(&bytes);
        let _ = decode_frame::<AgentAction>(&bytes);
    }
}
