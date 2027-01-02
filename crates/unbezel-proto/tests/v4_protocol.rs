//! Roundtrip, golden wire stability, and malicious-input regression tests for Control Protocol v4
//! (`ControlCapabilities`, `CapabilityTlv`, and `ControlHandshakeV4`).

#![allow(clippy::too_many_lines)]

use unbezel_proto::{
    APP_VERSION, CapabilityTlv, CircleInviteOffer, CirclePreset, ControlCapabilities,
    ControlHandshakeV4, DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec,
    HandshakeMode, HandshakeRole, MAX_CAPABILITY_TLV_TOTAL_BYTES, MAX_CAPABILITY_TLV_VALUE_BYTES,
    MAX_CAPABILITY_TLVS, MAX_V4_HANDSHAKE_BYTES, PROTOCOL_VERSION, PROTOCOL_VERSION_V4, Platform,
    SpaceAttestation, TLV_TAG_APP_VERSION, TLV_TAG_SPACE_METADATA, WireError, decode_v4_handshake,
    encode_frame, encode_v4_handshake,
};

fn sample_device(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        format!("Device {id}"),
        platform,
        DeviceRole::Control,
        DisplaySpec {
            pixel_width: 2560,
            pixel_height: 1440,
            physical_width_mm: 597.0,
            physical_height_mm: 336.0,
            scale_factor: 2.0,
        },
        DeviceCapabilities::desktop_full(),
    )
}

#[test]
fn protocol_version_v4_preserves_legacy_v3_constant() {
    assert_eq!(PROTOCOL_VERSION, 3);
    assert_eq!(PROTOCOL_VERSION_V4, 4);
}

#[test]
fn capabilities_bitmask_operations_and_platform_mode_scoping() {
    assert!(ControlCapabilities::NONE.is_empty());
    let all = ControlCapabilities::all_known();
    assert!(!all.is_empty());

    // Every individual flag must be distinct (18 non-overlapping bits).
    let flags = [
        ControlCapabilities::WORKSPACE_V1,
        ControlCapabilities::DEVICE_NOTIFY,
        ControlCapabilities::IDLE_HEARTBEAT,
        ControlCapabilities::TASKS,
        ControlCapabilities::DIAGNOSTICS,
        ControlCapabilities::ENTRY_WARP,
        ControlCapabilities::MOUSE_BUTTON_AT,
        ControlCapabilities::SPACE_SYNC,
        ControlCapabilities::LAYOUT_SYNC,
        ControlCapabilities::FILE_DRAG,
        ControlCapabilities::FILE_CLIPBOARD,
        ControlCapabilities::CLIPBOARD_INLINE,
        ControlCapabilities::SCREEN_STATE,
        ControlCapabilities::USP_STREAM,
        ControlCapabilities::MULTI_MONITOR,
        ControlCapabilities::WAN_P2P,
        ControlCapabilities::TABLE_METADATA,
        ControlCapabilities::MOBILE_TABLE,
        ControlCapabilities::WAN_P2P_SYMMETRIC_V2,
        ControlCapabilities::INPUT_TEXT,
        ControlCapabilities::WAKE_ON_LAN,
        ControlCapabilities::PATH_HANDOFF,
    ];
    let mut combined = ControlCapabilities::NONE;
    for flag in flags {
        assert_eq!(flag.bits().count_ones(), 1);
        assert!(!combined.intersects(flag), "duplicate capability bit");
        combined |= flag;
    }
    assert_eq!(combined, all);

    // Unknown higher bits are preserved by `from_bits` and stripped by `from_bits_truncate`.
    let future_bit = ControlCapabilities::from_bits(1u128 << 120);
    let with_future = all | future_bit;
    assert!(with_future.contains(future_bit));
    assert_eq!(
        ControlCapabilities::from_bits_truncate(with_future.bits()),
        all
    );

    // Platform matrix matches legacy probe conditions.
    let mac = ControlCapabilities::for_platform(Platform::MacOs);
    assert!(mac.contains(ControlCapabilities::TASKS));
    assert!(mac.contains(ControlCapabilities::FILE_DRAG));
    assert!(mac.contains(ControlCapabilities::FILE_CLIPBOARD));
    assert!(mac.contains(ControlCapabilities::USP_STREAM));
    assert!(!mac.contains(ControlCapabilities::MOBILE_TABLE));

    let linux = ControlCapabilities::for_platform(Platform::Linux);
    assert!(linux.contains(ControlCapabilities::TASKS));
    assert!(!linux.contains(ControlCapabilities::FILE_DRAG));
    assert!(!linux.contains(ControlCapabilities::FILE_CLIPBOARD));

    let ios = ControlCapabilities::for_platform(Platform::Ios);
    assert!(!ios.contains(ControlCapabilities::TASKS));
    assert!(!ios.contains(ControlCapabilities::FILE_DRAG));
    assert!(!ios.contains(ControlCapabilities::FILE_CLIPBOARD));
    assert!(ios.contains(ControlCapabilities::USP_STREAM));

    // Mode scoping matches admission rules.
    let personal = mac.scoped_for_mode(HandshakeMode::PersonalResume);
    assert!(!personal.contains(ControlCapabilities::SPACE_SYNC));
    assert!(personal.contains(ControlCapabilities::MULTI_MONITOR));
    assert!(personal.contains(ControlCapabilities::WAN_P2P));
    assert!(personal.contains(ControlCapabilities::WAN_P2P_SYMMETRIC_V2));
    assert!(personal.contains(ControlCapabilities::INPUT_TEXT));
    assert!(personal.contains(ControlCapabilities::WAKE_ON_LAN));

    let standard = mac.scoped_for_mode(HandshakeMode::Standard);
    assert!(standard.contains(ControlCapabilities::SPACE_SYNC));
    assert!(!standard.contains(ControlCapabilities::MULTI_MONITOR));
    assert!(!standard.contains(ControlCapabilities::WAN_P2P));
    assert!(!standard.contains(ControlCapabilities::WAN_P2P_SYMMETRIC_V2));
    assert!(standard.contains(ControlCapabilities::INPUT_TEXT));
    assert!(!standard.contains(ControlCapabilities::WAKE_ON_LAN));

    let table_only = mac.scoped_for_mode(HandshakeMode::TableOnly);
    assert_eq!(table_only, ControlCapabilities::TABLE_METADATA);
}

#[test]
fn v4_handshake_roundtrips_all_modes_and_preserves_unknown_bits_and_tlvs() {
    let dev = sample_device("mac-studio", Platform::MacOs);
    let token = [0x42u8; 16];
    let invite = CircleInviteOffer {
        invite_id: 7,
        circle_id: "CR-HOME-1234".to_owned(),
        name: "Home".to_owned(),
        preset: CirclePreset::Home,
        inviter_owner: "Owner".to_owned(),
        expires_at_ms: Some(1_765_000_000_000),
    };
    let attest = SpaceAttestation {
        space_fp: "SP-1122-3344".to_owned(),
        space_pubkey_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned(),
        device_fp_hex: "aa".repeat(32),
        owner_label: "Owner".to_owned(),
        issued_at_ms: 1_765_000_000_000,
        signature_b64: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA==".to_owned(),
    };

    let future_cap =
        ControlCapabilities::for_platform_and_mode(Platform::MacOs, HandshakeMode::PersonalPair)
            | ControlCapabilities::from_bits(1u128 << 99);

    let cases = vec![
        {
            let mut hs = ControlHandshakeV4::new(
                HandshakeRole::Client,
                HandshakeMode::Standard,
                dev.clone(),
                ControlCapabilities::for_platform_and_mode(
                    Platform::MacOs,
                    HandshakeMode::Standard,
                ),
            );
            hs.bulk_pair_token = Some(token);
            hs
        },
        {
            let mut hs = ControlHandshakeV4::new(
                HandshakeRole::Client,
                HandshakeMode::PersonalPair,
                dev.clone(),
                future_cap,
            );
            hs.bulk_pair_token = Some(token);
            hs.push_tlv(TLV_TAG_SPACE_METADATA, b"region=lan".to_vec())
                .expect("push known tlv");
            hs.push_tlv(0x9001, vec![1, 2, 3, 4])
                .expect("push unknown forward-compat tlv");
            hs
        },
        ControlHandshakeV4::new(
            HandshakeRole::Server,
            HandshakeMode::PersonalResume,
            dev.clone(),
            ControlCapabilities::for_platform_and_mode(
                Platform::Windows,
                HandshakeMode::PersonalResume,
            ),
        ),
        ControlHandshakeV4::new(
            HandshakeRole::Client,
            HandshakeMode::TableOnly,
            dev.clone(),
            ControlCapabilities::TABLE_METADATA,
        ),
        {
            let mut hs = ControlHandshakeV4::new(
                HandshakeRole::Client,
                HandshakeMode::CircleInvite,
                dev.clone(),
                ControlCapabilities::for_platform_and_mode(
                    Platform::MacOs,
                    HandshakeMode::CircleInvite,
                ),
            );
            hs.circle_invite = Some(Box::new(invite));
            hs
        },
        {
            let mut hs = ControlHandshakeV4::new(
                HandshakeRole::Server,
                HandshakeMode::SpaceAttest,
                dev,
                ControlCapabilities::for_platform_and_mode(
                    Platform::MacOs,
                    HandshakeMode::SpaceAttest,
                ),
            );
            hs.space_attestation = Some(Box::new(attest));
            hs
        },
    ];

    for hs in cases {
        let encoded = encode_v4_handshake(&hs).expect("encode v4 handshake");
        let decoded = decode_v4_handshake(&encoded).expect("decode v4 handshake");
        assert_eq!(decoded, hs);
        assert_eq!(
            decoded.tlv(TLV_TAG_APP_VERSION),
            Some(APP_VERSION.as_bytes())
        );
    }
}

#[test]
fn v4_handshake_golden_wire_vector_is_compact_and_deterministic() {
    let mut hs = ControlHandshakeV4::new(
        HandshakeRole::Client,
        HandshakeMode::PersonalResume,
        sample_device("mac-studio", Platform::MacOs),
        ControlCapabilities::for_platform_and_mode(Platform::MacOs, HandshakeMode::PersonalResume),
    );
    hs.tlvs = vec![CapabilityTlv {
        tag: TLV_TAG_APP_VERSION,
        value: b"0.3.12".to_vec(),
    }];

    let encoded = encode_v4_handshake(&hs).expect("encode golden v4 handshake");
    assert!(
        encoded.len() < 128,
        "v4 handshake envelope should stay compact, got {} bytes",
        encoded.len()
    );
    // Protocol version 4 + Client(0) + PersonalResume(2) are the opening positional fields.
    assert_eq!(&encoded[..3], &[4, 0, 2]);
    let decoded = decode_v4_handshake(&encoded).expect("decode golden v4 handshake");
    assert_eq!(decoded, hs);
}

#[test]
fn v4_handshake_rejects_oversized_and_malformed_tlv_inputs_without_oom() {
    let dev = sample_device("mac-studio", Platform::MacOs);

    // 1. Frame exceeding MAX_V4_HANDSHAKE_BYTES rejected before decode.
    let huge = vec![0u8; MAX_V4_HANDSHAKE_BYTES + 1];
    assert!(matches!(
        decode_v4_handshake(&huge),
        Err(WireError::InvalidHandshake(_))
    ));

    // 2. Trailing garbage bytes rejected.
    let valid_hs = ControlHandshakeV4::new(
        HandshakeRole::Client,
        HandshakeMode::Standard,
        dev.clone(),
        ControlCapabilities::USP_STREAM,
    );
    let mut with_trailing = encode_v4_handshake(&valid_hs).expect("encode valid");
    with_trailing.push(0xAA);
    assert!(matches!(
        decode_v4_handshake(&with_trailing),
        Err(WireError::InvalidHandshake(_))
    ));

    // 3. Single TLV exceeding MAX_CAPABILITY_TLV_VALUE_BYTES rejected on encode AND raw decode.
    let mut oversized_tlv_hs = valid_hs.clone();
    oversized_tlv_hs.tlvs = vec![CapabilityTlv {
        tag: 0x8001,
        value: vec![0x77; MAX_CAPABILITY_TLV_VALUE_BYTES + 1],
    }];
    assert!(encode_v4_handshake(&oversized_tlv_hs).is_err());
    let raw_oversized_tlv = encode_frame(&oversized_tlv_hs).expect("raw encode oversized tlv");
    assert!(
        decode_v4_handshake(&raw_oversized_tlv).is_err(),
        "decoder must reject TLV value exceeding MAX_CAPABILITY_TLV_VALUE_BYTES"
    );

    // 4. Too many TLV entries (> MAX_CAPABILITY_TLVS) rejected on encode AND raw decode.
    let mut too_many_tlvs = valid_hs.clone();
    too_many_tlvs.tlvs = (0..=MAX_CAPABILITY_TLVS)
        .map(|i| CapabilityTlv {
            tag: 0x8000 + i as u16,
            value: vec![1],
        })
        .collect();
    assert!(encode_v4_handshake(&too_many_tlvs).is_err());
    let raw_too_many = encode_frame(&too_many_tlvs).expect("raw encode too many tlvs");
    assert!(
        decode_v4_handshake(&raw_too_many).is_err(),
        "decoder must reject TLV count > MAX_CAPABILITY_TLVS"
    );

    // 5. Aggregate TLV payload exceeding MAX_CAPABILITY_TLV_TOTAL_BYTES rejected even when each
    //    individual TLV is within MAX_CAPABILITY_TLV_VALUE_BYTES.
    let mut aggregate_overflow = valid_hs.clone();
    let per_tlv = MAX_CAPABILITY_TLV_VALUE_BYTES;
    let count = (MAX_CAPABILITY_TLV_TOTAL_BYTES / per_tlv) + 1;
    assert!(count <= MAX_CAPABILITY_TLVS);
    aggregate_overflow.tlvs = (0..count)
        .map(|i| CapabilityTlv {
            tag: 0x8100 + i as u16,
            value: vec![0x33; per_tlv],
        })
        .collect();
    assert!(encode_v4_handshake(&aggregate_overflow).is_err());
    let raw_agg = encode_frame(&aggregate_overflow).expect("raw encode aggregate overflow");
    assert!(
        decode_v4_handshake(&raw_agg).is_err(),
        "decoder must reject aggregate TLV bytes > MAX_CAPABILITY_TLV_TOTAL_BYTES"
    );

    // 6. Crafted varint claiming 0x7FFF_FFFF TLVs or 0x7FFF_FFFF TLV value bytes must fail
    //    immediately in O(1) without attempting gigabyte allocation.
    let mut base_no_tlvs = valid_hs.clone();
    base_no_tlvs.tlvs.clear();
    let base_bytes = encode_v4_handshake(&base_no_tlvs).expect("encode empty tlvs");
    assert_eq!(
        *base_bytes.last().unwrap(),
        0,
        "final byte is empty tlv len 0"
    );

    let mut forged_tlv_count = base_bytes[..base_bytes.len() - 1].to_vec();
    forged_tlv_count.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0x07]); // varint 0x7FFF_FFFF
    assert!(
        decode_v4_handshake(&forged_tlv_count).is_err(),
        "forged huge TLV count varint must fail immediately"
    );

    let mut forged_tlv_value_len = base_bytes[..base_bytes.len() - 1].to_vec();
    forged_tlv_value_len.push(1); // 1 TLV entry
    forged_tlv_value_len.push(1); // tag = 1
    forged_tlv_value_len.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0x07]); // value len = 0x7FFF_FFFF
    assert!(
        decode_v4_handshake(&forged_tlv_value_len).is_err(),
        "forged huge TLV value len varint must fail immediately"
    );

    // 7. Truncated buffers of every prefix length must return Err and never panic.
    for cut in 0..base_bytes.len() {
        assert!(decode_v4_handshake(&base_bytes[..cut]).is_err());
    }

    // 8. Role/mode semantic mismatches are rejected.
    let mut bad_server_token = ControlHandshakeV4::new(
        HandshakeRole::Server,
        HandshakeMode::Standard,
        dev.clone(),
        ControlCapabilities::NONE,
    );
    bad_server_token.bulk_pair_token = Some([1u8; 16]);
    assert!(encode_v4_handshake(&bad_server_token).is_err());

    let mut bad_table_token = ControlHandshakeV4::new(
        HandshakeRole::Client,
        HandshakeMode::TableOnly,
        dev.clone(),
        ControlCapabilities::TABLE_METADATA,
    );
    bad_table_token.bulk_pair_token = Some([2u8; 16]);
    assert!(encode_v4_handshake(&bad_table_token).is_err());

    let missing_invite = ControlHandshakeV4::new(
        HandshakeRole::Client,
        HandshakeMode::CircleInvite,
        dev.clone(),
        ControlCapabilities::NONE,
    );
    assert!(encode_v4_handshake(&missing_invite).is_err());

    let missing_attest = ControlHandshakeV4::new(
        HandshakeRole::Server,
        HandshakeMode::SpaceAttest,
        dev,
        ControlCapabilities::NONE,
    );
    assert!(encode_v4_handshake(&missing_attest).is_err());
}

#[test]
fn v4_handshake_decoder_survives_arbitrary_fuzz_bytes_without_panic_or_oom() {
    let mut state = 0x5EED_CAFE_1234_5678u64;
    for iter in 0..4_000u64 {
        let len = (iter as usize * 37) % 512;
        let mut buf = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            buf.push((state >> 56) as u8);
        }
        if let Ok(hs) = decode_v4_handshake(&buf) {
            assert!(hs.tlvs.len() <= MAX_CAPABILITY_TLVS);
            let total: usize = hs.tlvs.iter().map(|t| t.value.len()).sum();
            assert!(total <= MAX_CAPABILITY_TLV_TOTAL_BYTES);
            for tlv in &hs.tlvs {
                assert!(tlv.value.len() <= MAX_CAPABILITY_TLV_VALUE_BYTES);
            }
        }
    }
}
