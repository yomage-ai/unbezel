//! Comprehensive wire-contract tests, byte-size/alignment assertions, error rejection tests,
//! control-plane serialization roundtrips, and `proptest` property tests for `unbezel-stream-proto`.

#![forbid(unsafe_code)]

use core::cmp::Ordering;
use core::mem::{align_of, size_of};

use proptest::prelude::*;
use unbezel_stream_proto::{
    AEAD_NONCE_LEN, AEAD_TAG_LEN, AUDIO_CODEC_IMA_ADPCM, AUDIO_CODEC_OPUS, AUDIO_CODEC_PCM16,
    AUDIO_FLAG_DISCONTINUITY, AUDIO_FLAG_NONE, AUDIO_FLAG_PLC_HINT, AUDIO_FLAG_SILENCE,
    AUDIO_FRAME_HDR_LEN, AudioCodecTag, AudioConfig, AudioFrameHeader, BLIT_OP_LEN, BitDepth,
    BlitFlags, BlitOp, BlitOpIter, CONTROL_SYNC_LEN, CURSOR_MOVE_LEN, CURSOR_SHAPE_HDR_LEN,
    CURSOR_SHAPE_HEADER_LEN, ChromaFormat, CipherSuite, CodecMode, ControlSync, ControlSyncKind,
    CursorFlags, CursorPacket, CursorPacketKind, CursorPixelFormat, CursorShapeHeader,
    DAMAGE_TILE_HEADER_LEN, DEFAULT_INITIAL_MTU, DEFAULT_PREFERRED_SLICES_PER_FRAME,
    DESKTOP_MAX_HEIGHT, DESKTOP_MAX_WIDTH, DamageTileHeader, FEC_SYMBOL_PREFIX_LEN,
    FEEDBACK_ACK_LEN, FRAME_ID_MASK, FeedbackAck, FeedbackFlags, HEADER_LEN, MAX_FEC_DATA_K,
    MAX_FRAME_ID, MAX_KEY_EPOCH, MAX_SLICE_ID, MAX_STREAM_ID, MEDIA_OVERHEAD_LEN, PacketFlags,
    PacketHeader, PacketType, ProtoError, StreamAccept, StreamCapabilities, StreamMode,
    StreamOffer, StreamRejectReason, TileEncoding, TileFlags, TransportMode, USP_VERSION,
    build_aead_nonce, build_aead_nonce_from_wire, decode_audio_frame_header, decode_blit_op,
    decode_control_sync, decode_cursor_packet, decode_cursor_shape_header,
    decode_damage_tile_header, decode_fec_symbol_len, decode_feedback_ack, decode_header,
    encode_audio_frame_header_into, encode_blit_op_into, encode_blit_ops_into,
    encode_control_sync_into, encode_cursor_packet_into, encode_cursor_shape_header_into,
    encode_damage_tile_header_into, encode_fec_symbol_len_into, encode_feedback_ack_into,
    encode_header_into, frame_id_cmp, frame_id_diff, frame_id_is_newer, frame_id_wrapping_add,
    frame_id_wrapping_sub, mask_frame_id, seq_is_newer, seq_wrapping_diff,
};

#[test]
fn exact_wire_sizes_and_struct_alignments() {
    // Wire length constants
    assert_eq!(HEADER_LEN, 16);
    assert_eq!(AEAD_NONCE_LEN, 12);
    assert_eq!(AEAD_TAG_LEN, 16);
    assert_eq!(MEDIA_OVERHEAD_LEN, 32);
    assert_eq!(BLIT_OP_LEN, 16);
    assert_eq!(DAMAGE_TILE_HEADER_LEN, 12);
    assert_eq!(FEEDBACK_ACK_LEN, 28);
    assert_eq!(CURSOR_SHAPE_HEADER_LEN, 20);
    assert_eq!(CURSOR_MOVE_LEN, 16);
    assert_eq!(CURSOR_SHAPE_HDR_LEN, 20);
    assert_eq!(AUDIO_FRAME_HDR_LEN, 12);
    assert_eq!(CONTROL_SYNC_LEN, 16);
    assert_eq!(FEC_SYMBOL_PREFIX_LEN, 2);

    // Rust memory layout & alignment assertions
    assert_eq!(size_of::<PacketType>(), 1);
    assert_eq!(align_of::<PacketType>(), 1);
    assert_eq!(size_of::<CodecMode>(), 1);
    assert_eq!(align_of::<CodecMode>(), 1);
    assert_eq!(size_of::<PacketFlags>(), 1);
    assert_eq!(align_of::<PacketFlags>(), 1);
    assert_eq!(size_of::<PacketHeader>(), 20);
    assert_eq!(align_of::<PacketHeader>(), 4);
    assert_eq!(size_of::<ChromaFormat>(), 1);
    assert_eq!(size_of::<BitDepth>(), 1);
    assert_eq!(size_of::<CursorPacketKind>(), 1);
    assert_eq!(size_of::<AudioCodecTag>(), 1);
    assert_eq!(size_of::<AudioFrameHeader>(), 12);
    assert_eq!(align_of::<AudioFrameHeader>(), 4);

    assert_eq!(size_of::<BlitOp>(), 16);
    assert_eq!(align_of::<BlitOp>(), 2);
    assert_eq!(size_of::<DamageTileHeader>(), 12);
    assert_eq!(align_of::<DamageTileHeader>(), 2);
    assert_eq!(size_of::<FeedbackAck>(), 32);
    assert_eq!(align_of::<FeedbackAck>(), 8);
    assert_eq!(size_of::<CursorShapeHeader>(), 24);
    assert_eq!(align_of::<CursorShapeHeader>(), 8);
    assert!(size_of::<ControlSync>() <= 20);
}

#[test]
fn golden_16_byte_header_and_12_byte_aead_nonce_contract() {
    let flags = PacketFlags::KEYFRAME
        | PacketFlags::END_OF_SLICE
        | PacketFlags::ENCRYPTED
        | PacketFlags::JUMBO_MTU;
    assert_eq!(flags.bits(), 0x01 | 0x02 | 0x20 | 0x40);

    let header = PacketHeader::new(
        PacketType::DamageTile, // 3
        flags,                  // 0x63
        0x0A,                   // stream_id = 10
        0x05,                   // key_epoch = 5
        0x0C,                   // slice_id = 12
        CodecMode::YCoCgRLossless,
        0xBEEF,      // packet_seq LE -> [0xEF, 0xBE]
        0xFFAB_CDEF, // intentionally dirty upper byte -> masked to 0x00AB_CDEF -> [0xEF, 0xCD, 0xAB]
        0x07,        // sym_idx
        16,          // data_k
        4,           // parity_m
        0x1234_5678, // capture_ts_us LE -> [0x78, 0x56, 0x34, 0x12]
    );
    assert_eq!(header.frame_id, 0x00AB_CDEF);

    let mut wire = [0xAAu8; HEADER_LEN];
    let written = encode_header_into(&header, &mut wire).expect("encode header");
    assert_eq!(written, HEADER_LEN);

    let expected_wire: [u8; 16] = [
        0x13, // (version=1 << 4) | (DamageTile=3)
        0x63, // flags
        0xA5, // (stream_id=0xA << 4) | (key_epoch=0x5)
        0xC3, // (slice_id=0xC << 4) | (YCoCgRLossless=3)
        0xEF, 0xBE, // packet_seq = 0xBEEF LE
        0xEF, 0xCD, 0xAB, // frame_id = 0x00AB_CDEF LE
        0x07, // sym_idx
        0x10, // data_k = 16
        0x04, // parity_m = 4
        0x78, 0x56, 0x34, 0x12, // capture_ts_us = 0x1234_5678 LE
    ];
    assert_eq!(wire, expected_wire);

    let decoded = decode_header(&wire).expect("decode header");
    assert_eq!(decoded, header);

    // Deterministic 12-byte AEAD Nonce exact cross-crate contract
    let salt = [0xDE, 0xAD, 0xCA, 0xFE];
    let expected_nonce: [u8; 12] = [
        0xDE, 0xAD, 0xCA, 0xFE, // nonce[0..4] = session_salt[0..4]
        0xA5, // nonce[4] = header[2] = (stream_id << 4) | key_epoch
        0xEF, 0xCD, 0xAB, // nonce[5..8] = header[6..9] = frame_id_le[0..3]
        0xEF, 0xBE, // nonce[8..10] = header[4..6] = packet_seq_le[0..2]
        0x0C, // nonce[10] = header[3] >> 4 = slice_id
        0x07, // nonce[11] = header[9] = sym_idx
    ];
    assert_eq!(build_aead_nonce(&header, salt), expected_nonce);
    assert_eq!(header.aead_nonce(salt), expected_nonce);
    assert_eq!(build_aead_nonce_from_wire(&wire, salt), expected_nonce);
}

#[test]
fn all_header_enum_discriminants_and_flag_bits() {
    let packet_types = [
        (0u8, PacketType::VideoSlice),
        (1, PacketType::FecParity),
        (2, PacketType::BlitOp),
        (3, PacketType::DamageTile),
        (4, PacketType::CursorShape),
        (5, PacketType::AudioFrame),
        (6, PacketType::FeedbackAck),
        (7, PacketType::ControlSync),
    ];
    for (raw, expected) in packet_types {
        assert_eq!(expected.as_u8(), raw);
        assert_eq!(PacketType::try_from(raw), Ok(expected));
    }
    for reserved in 8u8..=15 {
        assert_eq!(
            PacketType::try_from(reserved),
            Err(ProtoError::UnknownPacketType(reserved))
        );
    }

    let codec_modes = [
        (0u8, CodecMode::Hevc),
        (1, CodecMode::H264),
        (2, CodecMode::Av1),
        (3, CodecMode::YCoCgRLossless),
        (4, CodecMode::BlitOps),
        (5, CodecMode::Opus),
        (6, CodecMode::RawControl),
    ];
    for (raw, expected) in codec_modes {
        assert_eq!(expected.as_u8(), raw);
        assert_eq!(CodecMode::try_from(raw), Ok(expected));
    }
    for reserved in 7u8..=15 {
        assert_eq!(
            CodecMode::try_from(reserved),
            Err(ProtoError::UnknownCodecMode(reserved))
        );
    }

    // Verify all 8 PacketFlags bit positions
    assert_eq!(PacketFlags::KEYFRAME.bits(), 0x01);
    assert_eq!(PacketFlags::END_OF_SLICE.bits(), 0x02);
    assert_eq!(PacketFlags::END_OF_FRAME.bits(), 0x04);
    assert_eq!(PacketFlags::LTR_CANDIDATE.bits(), 0x08);
    assert_eq!(PacketFlags::RETRANSMIT_HINT.bits(), 0x10);
    assert_eq!(PacketFlags::ENCRYPTED.bits(), 0x20);
    assert_eq!(PacketFlags::JUMBO_MTU.bits(), 0x40);
    assert_eq!(PacketFlags::IDLE_HEARTBEAT.bits(), 0x80);

    let all = PacketFlags::KEYFRAME
        | PacketFlags::END_OF_SLICE
        | PacketFlags::END_OF_FRAME
        | PacketFlags::LTR_CANDIDATE
        | PacketFlags::RETRANSMIT_HINT
        | PacketFlags::ENCRYPTED
        | PacketFlags::JUMBO_MTU
        | PacketFlags::IDLE_HEARTBEAT;
    assert_eq!(all.bits(), 0xFF);
    assert!(all.contains(PacketFlags::ENCRYPTED));
    assert!(
        !all.without(PacketFlags::ENCRYPTED)
            .contains(PacketFlags::ENCRYPTED)
    );
}

#[test]
fn header_error_rejection_cases() {
    let valid = PacketHeader::new(
        PacketType::VideoSlice,
        PacketFlags::ENCRYPTED,
        0,
        0,
        0,
        CodecMode::Hevc,
        1,
        1,
        0,
        1,
        0,
        100,
    );
    let mut short = [0u8; 15];
    assert_eq!(
        encode_header_into(&valid, &mut short),
        Err(ProtoError::BufferTooShort {
            expected: 16,
            actual: 15,
        })
    );
    assert_eq!(
        decode_header(&short),
        Err(ProtoError::BufferTooShort {
            expected: 16,
            actual: 15,
        })
    );

    let mut bad_ver = valid;
    bad_ver.version = 2;
    let mut buf = [0u8; 16];
    assert_eq!(
        encode_header_into(&bad_ver, &mut buf),
        Err(ProtoError::UnsupportedVersion {
            expected: USP_VERSION,
            actual: 2,
        })
    );

    let mut bad_stream = valid;
    bad_stream.stream_id = 16;
    assert_eq!(
        encode_header_into(&bad_stream, &mut buf),
        Err(ProtoError::FieldOutOfRange {
            field: "stream_id",
            value: 16,
            max: 15,
        })
    );

    let mut bad_epoch = valid;
    bad_epoch.key_epoch = 16;
    assert_eq!(
        encode_header_into(&bad_epoch, &mut buf),
        Err(ProtoError::FieldOutOfRange {
            field: "key_epoch",
            value: 16,
            max: 15,
        })
    );

    let mut bad_slice = valid;
    bad_slice.slice_id = 16;
    assert_eq!(
        encode_header_into(&bad_slice, &mut buf),
        Err(ProtoError::FieldOutOfRange {
            field: "slice_id",
            value: 16,
            max: 15,
        })
    );

    // Wire decode rejections
    encode_header_into(&valid, &mut buf).expect("valid encode");
    let mut corrupt = buf;
    corrupt[0] = 0x20; // version=2, VideoSlice=0
    assert_eq!(
        decode_header(&corrupt),
        Err(ProtoError::UnsupportedVersion {
            expected: 1,
            actual: 2,
        })
    );

    corrupt = buf;
    corrupt[0] = 0x19; // version=1, reserved PacketType=9
    assert_eq!(
        decode_header(&corrupt),
        Err(ProtoError::UnknownPacketType(9))
    );

    corrupt = buf;
    corrupt[3] = 0x0B; // slice_id=0, reserved CodecMode=11
    assert_eq!(
        decode_header(&corrupt),
        Err(ProtoError::UnknownCodecMode(11))
    );
}

#[test]
fn frame_id_and_seq_wrap_around_arithmetic() {
    assert_eq!(mask_frame_id(0xDEAD_BEEF), 0x00AD_BEEF);
    assert_eq!(frame_id_wrapping_add(MAX_FRAME_ID, 1), 0);
    assert_eq!(frame_id_wrapping_add(MAX_FRAME_ID, 5), 4);
    assert_eq!(frame_id_wrapping_sub(0, 1), MAX_FRAME_ID);
    assert_eq!(frame_id_wrapping_sub(3, MAX_FRAME_ID), 4);

    // Across 24-bit rollover boundary
    assert_eq!(frame_id_diff(0, MAX_FRAME_ID), 1);
    assert_eq!(frame_id_diff(MAX_FRAME_ID, 0), -1);
    assert!(frame_id_is_newer(0, MAX_FRAME_ID));
    assert!(!frame_id_is_newer(MAX_FRAME_ID, 0));
    assert_eq!(frame_id_cmp(0, MAX_FRAME_ID), Ordering::Greater);
    assert_eq!(frame_id_cmp(MAX_FRAME_ID, 0), Ordering::Less);
    assert_eq!(frame_id_cmp(42, 42), Ordering::Equal);

    // Half-range boundaries
    assert_eq!(frame_id_diff(0x007F_FFFF, 0), 8_388_607);
    assert!(frame_id_is_newer(0x007F_FFFF, 0));
    assert_eq!(frame_id_diff(0x0080_0000, 0), -8_388_608);
    assert!(!frame_id_is_newer(0x0080_0000, 0));
    assert_eq!(frame_id_diff(0x0080_0001, 0), -8_388_607);

    // 16-bit packet_seq wrap helpers
    assert_eq!(seq_wrapping_diff(0, u16::MAX), 1);
    assert_eq!(seq_wrapping_diff(u16::MAX, 0), -1);
    assert!(seq_is_newer(0, u16::MAX));
    assert!(!seq_is_newer(u16::MAX, 0));
}

#[test]
fn golden_payload_codecs_blit_tile_and_feedback() {
    // 1. BlitOp (16B) single & batch
    let op1 = BlitOp {
        src_x: 100,
        src_y: 200,
        dst_x: 100,
        dst_y: 168,
        width: 1720,
        height: 880,
        surface_id: 1,
        flags: BlitFlags::OVERLAP_SAFE | BlitFlags::VERTICAL_SCROLL,
    };
    let op2 = BlitOp::new(0, 64, 0, 0, 1920, 1016);
    let mut single_blit = [0u8; BLIT_OP_LEN];
    assert_eq!(encode_blit_op_into(&op1, &mut single_blit), Ok(16));
    assert_eq!(decode_blit_op(&single_blit), Ok(op1));

    let mut blit_buf = [0u8; BLIT_OP_LEN * 2];
    let n = encode_blit_ops_into(&[op1, op2], &mut blit_buf).expect("encode blit ops");
    assert_eq!(n, 32);
    assert_eq!(&blit_buf[..16], &single_blit);
    let iter = BlitOpIter::new(&blit_buf).expect("valid blit payload");
    assert_eq!(iter.len(), 2);
    let collected: Vec<BlitOp> = iter.collect();
    assert_eq!(collected, vec![op1, op2]);
    assert!(matches!(
        BlitOpIter::new(&blit_buf[..15]),
        Err(ProtoError::InvalidPayloadLength { actual: 15, .. })
    ));

    // 2. DamageTileHeader (12B)
    let tile = DamageTileHeader {
        x: 64,
        y: 128,
        width: 64,
        height: 64,
        payload_len: 1234,
        encoding: TileEncoding::YCoCgRLossless,
        flags: TileFlags::SETTLE_REFINEMENT | TileFlags::ALPHA_OPAQUE,
    };
    let mut tile_buf = [0u8; DAMAGE_TILE_HEADER_LEN];
    assert_eq!(encode_damage_tile_header_into(&tile, &mut tile_buf), Ok(12));
    assert_eq!(tile_buf[8], TileEncoding::YCoCgRLossless.as_u8());
    assert_eq!(tile_buf[9], 0x03);
    assert_eq!(decode_damage_tile_header(&tile_buf), Ok(tile));
    tile_buf[8] = 99;
    assert_eq!(
        decode_damage_tile_header(&tile_buf),
        Err(ProtoError::UnknownTileEncoding(99))
    );

    // 3. FeedbackAck (28B) + 64-bit SACK wrap-around
    let mut ack = FeedbackAck {
        sack_bitmap: 0,
        echo_capture_ts_us: 0x1122_3344,
        owd_gradient_us: -420,
        ltr_frame_id: 0x0012_3456,
        recv_rate_kbps: 85_000,
        highest_packet_seq: 2, // wrapped past u16::MAX!
        decode_queue_depth: 3,
        flags: FeedbackFlags::LTR_ACK_VALID | FeedbackFlags::FEC_RECOVERED,
        ltr_slot_id: 2,
    };
    assert!(ack.mark_received(2));
    assert!(ack.mark_received(1));
    assert!(ack.mark_received(0));
    assert!(ack.mark_received(u16::MAX)); // delta = 3 -> bit 2
    assert!(ack.mark_received(u16::MAX - 61)); // delta = 64 -> bit 63
    assert!(!ack.mark_received(u16::MAX - 62)); // delta = 65 -> outside window
    assert!(ack.is_acked(2));
    assert!(ack.is_acked(u16::MAX));
    assert!(ack.is_acked(u16::MAX - 61));
    assert!(!ack.is_acked(u16::MAX - 1));
    assert_eq!(ack.acked_count(), 5);

    let mut ack_buf = [0u8; FEEDBACK_ACK_LEN];
    assert_eq!(encode_feedback_ack_into(&ack, &mut ack_buf), Ok(28));
    assert_eq!(decode_feedback_ack(&ack_buf), Ok(ack));
    // Verify exact byte offsets for ltr_frame_id (20..23) and ltr_slot_id (23)
    assert_eq!(&ack_buf[20..23], &[0x56, 0x34, 0x12]);
    assert_eq!(ack_buf[23], 2);
}

#[test]
#[allow(clippy::too_many_lines)]
fn golden_payload_codecs_cursor_control_and_fec_prefix() {
    // 4. CursorShapeHeader (20B)
    let cursor = CursorShapeHeader {
        shape_hash: 0x0123_4567_89AB_CDEF,
        width: 64,
        height: 64,
        hotspot_x: 12,
        hotspot_y: 4,
        payload_len: 16_384,
        format: CursorPixelFormat::Bgra8Premul,
        flags: CursorFlags::VISIBLE | CursorFlags::HIDPI_2X,
    };
    let mut cur_buf = [0u8; CURSOR_SHAPE_HEADER_LEN];
    assert_eq!(
        encode_cursor_shape_header_into(&cursor, &mut cur_buf),
        Ok(20)
    );
    assert_eq!(decode_cursor_shape_header(&cur_buf), Ok(cursor));
    cur_buf[16] = 42;
    assert_eq!(
        decode_cursor_shape_header(&cur_buf),
        Err(ProtoError::UnknownCursorFormat(42))
    );

    // 5. ControlSync (16B) — all 8 variants
    let controls = [
        ControlSync::MtuProbe {
            probe_id: 77,
            probe_mtu: 8952,
            is_jumbo: true,
        },
        ControlSync::MtuProbeReply {
            probe_id: 77,
            acked_mtu: 4096,
            rx_ts_us: 999_123,
        },
        ControlSync::VsyncPhase {
            phase_error_us: -350,
            refresh_interval_us: 8_333,
            vblank_seq: 120_000,
        },
        ControlSync::LtrRequest {
            base_ltr_frame_id: 0x00AA_BBCC,
            ltr_slot_id: 3,
            force_idr: false,
            target_bitrate_kbps: 25_000,
        },
        ControlSync::Pause { reason_code: 2 },
        ControlSync::Resume {
            request_keyframe: true,
            resume_epoch: 9,
        },
        ControlSync::KeyEpochRotate {
            next_epoch: 10,
            effective_frame_id: 0x00FE_DCBA,
        },
        ControlSync::ResolutionChange {
            width: 2560,
            height: 1440,
            scale_factor_x100: 200,
            effective_frame_id: 0x0012_3456,
        },
        ControlSync::VideoRegionRect {
            reset_regions: true,
            clear_all: false,
            x: 640,
            y: 128,
            width: 960,
            height: 540,
            tile_size: 64,
            effective_frame_id: 0x0012_3457,
            region_count: 3,
        },
        ControlSync::nack(0x00AB_CDEF, 64, 0x8000_0000_0000_0105),
    ];
    let mut ctrl_buf = [0u8; CONTROL_SYNC_LEN];
    for (idx, msg) in controls.iter().enumerate() {
        assert_eq!(msg.kind().as_u8() as usize, idx);
        assert_eq!(encode_control_sync_into(msg, &mut ctrl_buf), Ok(16));
        assert_eq!(decode_control_sync(&ctrl_buf), Ok(*msg));
    }

    // Exact 16-byte golden layout & range validation for ControlSync::Nack (kind = 9)
    let nack = ControlSync::Nack {
        frame_id: 0xFF12_3456, // top 8 bits masked to 24-bit 0x0012_3456
        base_sym_idx: 64,
        missing_mask_lo: 0x0123_4567,
        missing_mask_hi: 0x89AB_CDEF,
    };
    let mut nack_buf = [0xAAu8; CONTROL_SYNC_LEN];
    assert_eq!(encode_control_sync_into(&nack, &mut nack_buf), Ok(16));
    let expected_nack: [u8; 16] = [
        0x09, // kind = Nack (9)
        0x40, // base_sym_idx = 64
        0x00, 0x00, // reserved = 0
        0x56, 0x34, 0x12, 0x00, // frame_id = 0x0012_3456 LE
        0x67, 0x45, 0x23, 0x01, // missing_mask low u32 LE
        0xEF, 0xCD, 0xAB, 0x89, // missing_mask high u32 LE
    ];
    assert_eq!(nack_buf, expected_nack);
    let decoded_nack = decode_control_sync(&nack_buf).expect("decode Nack");
    assert_eq!(
        decoded_nack,
        ControlSync::nack(0x0012_3456, 64, 0x89AB_CDEF_0123_4567)
    );
    assert_eq!(
        decoded_nack.nack_missing_mask(),
        Some(0x89AB_CDEF_0123_4567)
    );
    assert_eq!(
        encode_control_sync_into(&ControlSync::nack(1, MAX_FEC_DATA_K, 1), &mut nack_buf),
        Err(ProtoError::FieldOutOfRange {
            field: "base_sym_idx",
            value: u32::from(MAX_FEC_DATA_K),
            max: u32::from(MAX_FEC_DATA_K - 1),
        })
    );
    let mut bad_nack_wire = expected_nack;
    bad_nack_wire[1] = MAX_FEC_DATA_K;
    assert_eq!(
        decode_control_sync(&bad_nack_wire),
        Err(ProtoError::FieldOutOfRange {
            field: "base_sym_idx",
            value: u32::from(MAX_FEC_DATA_K),
            max: u32::from(MAX_FEC_DATA_K - 1),
        })
    );

    // ControlSync error checks
    ctrl_buf[0] = 99;
    assert_eq!(
        decode_control_sync(&ctrl_buf),
        Err(ProtoError::UnknownControlSyncKind(99))
    );
    ctrl_buf = [0u8; 16];
    ctrl_buf[0] = ControlSyncKind::MtuProbe.as_u8();
    ctrl_buf[1] = 2; // invalid bool
    assert_eq!(
        decode_control_sync(&ctrl_buf),
        Err(ProtoError::InvalidBooleanByte {
            field: "is_jumbo",
            value: 2,
        })
    );
    assert_eq!(
        encode_control_sync_into(
            &ControlSync::Resume {
                request_keyframe: false,
                resume_epoch: 16,
            },
            &mut ctrl_buf,
        ),
        Err(ProtoError::FieldOutOfRange {
            field: "resume_epoch",
            value: 16,
            max: 15,
        })
    );

    // 6. FEC symbol prefix helper (2B)
    let mut sym = [0u8; 64];
    assert_eq!(encode_fec_symbol_len_into(62, &mut sym), Ok(2));
    assert_eq!(decode_fec_symbol_len(&sym), Ok(62));
    assert_eq!(encode_fec_symbol_len_into(63, &mut sym), Ok(2));
    assert!(matches!(
        decode_fec_symbol_len(&sym),
        Err(ProtoError::InvalidPayloadLength { actual: 63, .. })
    ));
}

#[test]
fn negotiation_structs_serde_roundtrip_and_validation() {
    let offer = StreamOffer {
        protocol_version: USP_VERSION,
        session_id: [0x42; 16],
        stream_id: 1,
        preferred_mode: StreamMode::HybridAdaptive,
        preferred_transport: TransportMode::RawUdp,
        sender_udp_port: 49_152,
        width: 3840,
        height: 2160,
        target_fps: 120,
        initial_bitrate_kbps: 30_000,
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 120_000,
        initial_mtu: DEFAULT_INITIAL_MTU,
        audio: Some(AudioConfig::stereo_low_latency()),
        capabilities: StreamCapabilities::desktop_default(),
        preferred_slices_per_frame: DEFAULT_PREFERRED_SLICES_PER_FRAME,
    };
    offer.validate().expect("valid offer");

    let offer_bin = postcard::to_allocvec(&offer).expect("postcard encode offer");
    assert!(
        offer_bin.len() < 128,
        "offer should stay compact on QUIC control stream (got {} bytes)",
        offer_bin.len()
    );
    let offer_dec: StreamOffer = postcard::from_bytes(&offer_bin).expect("postcard decode offer");
    assert_eq!(offer_dec, offer);

    let offer_json = serde_json::to_string(&offer).expect("json encode offer");
    let offer_json_dec: StreamOffer = serde_json::from_str(&offer_json).expect("json decode offer");
    assert_eq!(offer_json_dec, offer);

    let accept = StreamAccept {
        protocol_version: USP_VERSION,
        session_id: offer.session_id,
        stream_id: offer.stream_id,
        accepted: true,
        reject_reason: None,
        selected_mode: StreamMode::HybridAdaptive,
        selected_transport: TransportMode::RawUdp,
        selected_video_codec: CodecMode::Hevc,
        selected_cipher: CipherSuite::Aes128Gcm,
        receiver_udp_port: 51_200,
        negotiated_width: 3840,
        negotiated_height: 2160,
        negotiated_fps: 120,
        negotiated_mtu: 1452,
        negotiated_slices_per_frame: 4,
        initial_key_epoch: 0,
        audio: offer.audio,
        capabilities: StreamCapabilities::desktop_default(),
        selected_chroma: ChromaFormat::Yuv444,
        selected_bit_depth: BitDepth::Bit10,
        hdr_enabled: true,
        cursor_channel_enabled: true,
        ltr_enabled: true,
    };
    accept.validate().expect("valid accept");
    let accept_bin = postcard::to_allocvec(&accept).expect("postcard encode accept");
    let accept_dec: StreamAccept =
        postcard::from_bytes(&accept_bin).expect("postcard decode accept");
    assert_eq!(accept_dec, accept);
    let accept_json = serde_json::to_string(&accept).expect("json encode accept");
    let accept_json_dec: StreamAccept =
        serde_json::from_str(&accept_json).expect("json decode accept");
    assert_eq!(accept_json_dec, accept);

    // Rejected offer validation
    let mut reject = accept.clone();
    reject.accepted = false;
    assert!(reject.validate().is_err());
    reject.reject_reason = Some(StreamRejectReason::PermissionDenied);
    reject.validate().expect("valid rejection");

    // Invalid offer checks
    let mut bad_offer = offer.clone();
    bad_offer.stream_id = MAX_STREAM_ID + 1;
    assert!(bad_offer.validate().is_err());

    let mut bad_slices_zero = offer.clone();
    bad_slices_zero.preferred_slices_per_frame = 0;
    assert_eq!(
        bad_slices_zero.validate(),
        Err(ProtoError::FieldOutOfRange {
            field: "preferred_slices_per_frame",
            value: 0,
            max: 16,
        })
    );

    let mut bad_slices_over = offer.clone();
    bad_slices_over.preferred_slices_per_frame = 17;
    assert_eq!(
        bad_slices_over.validate(),
        Err(ProtoError::FieldOutOfRange {
            field: "preferred_slices_per_frame",
            value: 17,
            max: 16,
        })
    );

    let mut bad_bitrate = offer;
    bad_bitrate.min_bitrate_kbps = 50_000;
    assert!(bad_bitrate.validate().is_err());
}

#[test]
fn desktop_default_capabilities_support_8k_444_10bit_cursor_ltr_and_4_slices() {
    let caps = StreamCapabilities::desktop_default();
    assert_eq!(caps.max_width, DESKTOP_MAX_WIDTH);
    assert_eq!(caps.max_height, DESKTOP_MAX_HEIGHT);
    assert!(caps.max_width >= 7680);
    assert!(caps.max_height >= 4320);

    // Native 3440x1440 ultrawide, 4K, 5K, and 8K displays all fit cleanly without downscaling.
    for (w, h) in [(3440u16, 1440u16), (3840, 2160), (5120, 2880), (7680, 4320)] {
        assert!(w <= caps.max_width && h <= caps.max_height);
    }

    assert_eq!(caps.max_slices_per_frame, 4);
    assert!(caps.supports_ltr);
    assert!(caps.supports_ltr_recovery);
    assert!(caps.supports_cursor_overlay);
    assert!(caps.supports_hardware_cursor);
    assert_eq!(
        caps.supported_chroma_formats,
        vec![ChromaFormat::Yuv420, ChromaFormat::Yuv444]
    );
    assert_eq!(
        caps.supported_bit_depths,
        vec![BitDepth::Bit8, BitDepth::Bit10]
    );
    assert!(!caps.supports_hdr, "HDR should remain opt-in by default");
}

#[test]
fn negotiation_serde_v1_json_backward_compatibility() {
    // Exact USP v1 JSON payload with NONE of the v2 fields present.
    let v1_caps_json = r#"{
        "supported_codecs": ["Hevc", "H264", "YCoCgRLossless"],
        "supported_ciphers": ["Aes128Gcm"],
        "supported_modes": ["HybridAdaptive", "SharpDesktop"],
        "max_width": 3840,
        "max_height": 2160,
        "max_fps": 120,
        "max_slices_per_frame": 4,
        "max_fec_data_k": 128,
        "max_fec_parity_m": 64,
        "max_mtu": 1452,
        "supports_ltr": true,
        "supports_blit_ops": true,
        "supports_ycocgr_444": true,
        "supports_cursor_overlay": true,
        "supports_jumbo_mtu": false,
        "supports_audio_opus": true
    }"#;
    let caps: StreamCapabilities =
        serde_json::from_str(v1_caps_json).expect("v1 StreamCapabilities JSON must decode");
    assert_eq!(caps.supported_chroma_formats, vec![ChromaFormat::Yuv420]);
    assert_eq!(caps.supported_bit_depths, vec![BitDepth::Bit8]);
    assert!(!caps.supports_hdr);
    assert!(!caps.supports_hardware_cursor);
    assert!(!caps.supports_ltr_recovery);

    let v1_offer_json = format!(
        r#"{{
            "protocol_version": 1,
            "session_id": [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16],
            "stream_id": 0,
            "preferred_mode": "HybridAdaptive",
            "preferred_transport": "RawUdp",
            "sender_udp_port": 50000,
            "width": 3440,
            "height": 1440,
            "target_fps": 120,
            "initial_bitrate_kbps": 25000,
            "min_bitrate_kbps": 2000,
            "max_bitrate_kbps": 100000,
            "initial_mtu": 1452,
            "audio": null,
            "capabilities": {v1_caps_json}
        }}"#
    );
    let offer: StreamOffer =
        serde_json::from_str(&v1_offer_json).expect("v1 StreamOffer JSON must decode");
    assert_eq!(
        offer.preferred_slices_per_frame,
        DEFAULT_PREFERRED_SLICES_PER_FRAME
    );
    assert_eq!(offer.width, 3440);
    assert_eq!(offer.height, 1440);
    offer.validate().expect("v1 decoded offer must validate");

    let v1_accept_json = format!(
        r#"{{
            "protocol_version": 1,
            "session_id": [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16],
            "stream_id": 0,
            "accepted": true,
            "reject_reason": null,
            "selected_mode": "HybridAdaptive",
            "selected_transport": "RawUdp",
            "selected_video_codec": "Hevc",
            "selected_cipher": "Aes128Gcm",
            "receiver_udp_port": 50001,
            "negotiated_width": 3440,
            "negotiated_height": 1440,
            "negotiated_fps": 120,
            "negotiated_mtu": 1452,
            "negotiated_slices_per_frame": 4,
            "initial_key_epoch": 0,
            "audio": null,
            "capabilities": {v1_caps_json}
        }}"#
    );
    let accept: StreamAccept =
        serde_json::from_str(&v1_accept_json).expect("v1 StreamAccept JSON must decode");
    assert_eq!(accept.selected_chroma, ChromaFormat::Yuv420);
    assert_eq!(accept.selected_bit_depth, BitDepth::Bit8);
    assert!(!accept.hdr_enabled);
    assert!(!accept.cursor_channel_enabled);
    assert!(!accept.ltr_enabled);
    accept.validate().expect("v1 decoded accept must validate");
}

#[test]
fn golden_cursor_packet_move_and_shape_wire_contract() {
    // 1. CursorPacket::Move exact 16-byte Little-Endian layout
    let mv = CursorPacket::Move {
        x: -320,
        y: 1440,
        visible: true,
        shape_id: 0x0102_0304_0506_0708,
    };
    assert_eq!(mv.kind(), CursorPacketKind::Move);
    assert_eq!(mv.encoded_len(), CURSOR_MOVE_LEN);

    let mut move_wire = [0xFFu8; CURSOR_MOVE_LEN];
    assert_eq!(encode_cursor_packet_into(&mv, &mut move_wire), Ok(16));
    let expected_move: [u8; 16] = [
        0x00, // kind = Move (0)
        0x01, // visible = true
        0x00, 0x00, // reserved = 0
        0xC0, 0xFE, // x = -320i16 LE
        0xA0, 0x05, // y = 1440i16 LE
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // shape_id LE
    ];
    assert_eq!(move_wire, expected_move);
    assert_eq!(decode_cursor_packet(&move_wire), Ok(mv));
    assert_eq!(CursorPacket::decode(&move_wire), Ok(mv));

    // 2. CursorPacket::Shape exact 20-byte header + zero-copy borrowed payload slice
    let payload: [u8; 8] = [0xDE, 0xAD, 0xBE, 0xEF, 0x11, 0x22, 0x33, 0x44];
    let shape = CursorPacket::Shape {
        shape_id: 0xFEDC_BA98_7654_3210,
        width: 32,
        height: 48,
        hotspot_x: 4,
        hotspot_y: 7,
        compressed_bgra: &payload,
    };
    assert_eq!(shape.kind(), CursorPacketKind::Shape);
    assert_eq!(shape.encoded_len(), CURSOR_SHAPE_HDR_LEN + payload.len());

    // Extra trailing scratch bytes confirm exact payload_len slicing without copying.
    let mut shape_wire = [0xAAu8; CURSOR_SHAPE_HDR_LEN + 16];
    assert_eq!(shape.encode_into(&mut shape_wire), Ok(28));
    let expected_hdr: [u8; 20] = [
        0x01, // kind = Shape (1)
        0x00, // flags/reserved = 0
        0x08, 0x00, // payload_len = 8 LE
        0x20, 0x00, // width = 32 LE
        0x30, 0x00, // height = 48 LE
        0x10, 0x32, 0x54, 0x76, 0x98, 0xBA, 0xDC, 0xFE, // shape_id LE
        0x04, 0x00, // hotspot_x = 4 LE
        0x07, 0x00, // hotspot_y = 7 LE
    ];
    assert_eq!(&shape_wire[..20], &expected_hdr);
    assert_eq!(&shape_wire[20..28], &payload);

    let decoded = decode_cursor_packet(&shape_wire).expect("decode shape");
    assert_eq!(decoded, shape);
    if let CursorPacket::Shape {
        compressed_bgra, ..
    } = decoded
    {
        assert!(core::ptr::eq(
            compressed_bgra.as_ptr(),
            shape_wire[20..].as_ptr()
        ));
    } else {
        panic!("expected CursorPacket::Shape");
    }

    // Empty shape payload is valid (20B exact).
    let empty_shape = CursorPacket::Shape {
        shape_id: 0,
        width: 0,
        height: 0,
        hotspot_x: 0,
        hotspot_y: 0,
        compressed_bgra: &[],
    };
    let mut hdr_only = [0u8; CURSOR_SHAPE_HDR_LEN];
    assert_eq!(
        encode_cursor_packet_into(&empty_shape, &mut hdr_only),
        Ok(20)
    );
    assert_eq!(decode_cursor_packet(&hdr_only), Ok(empty_shape));

    // Max-size shape payload (u16::MAX = 65535 bytes) roundtrips cleanly.
    let max_payload = vec![0x5Au8; usize::from(u16::MAX)];
    let max_shape = CursorPacket::Shape {
        shape_id: u64::MAX,
        width: 128,
        height: 128,
        hotspot_x: 64,
        hotspot_y: 64,
        compressed_bgra: &max_payload,
    };
    let mut max_wire = vec![0u8; max_shape.encoded_len()];
    assert_eq!(
        encode_cursor_packet_into(&max_shape, &mut max_wire),
        Ok(CURSOR_SHAPE_HDR_LEN + usize::from(u16::MAX))
    );
    assert_eq!(decode_cursor_packet(&max_wire), Ok(max_shape));
}

#[test]
fn cursor_packet_error_rejection_cases() {
    let mv = CursorPacket::Move {
        x: i16::MIN,
        y: i16::MAX,
        visible: false,
        shape_id: 42,
    };
    let mut move_wire = [0u8; CURSOR_MOVE_LEN];
    assert_eq!(encode_cursor_packet_into(&mv, &mut move_wire), Ok(16));
    assert_eq!(decode_cursor_packet(&move_wire), Ok(mv));

    let payload = [0x11u8; 8];
    let shape = CursorPacket::Shape {
        shape_id: 99,
        width: 16,
        height: 16,
        hotspot_x: 2,
        hotspot_y: 2,
        compressed_bgra: &payload,
    };
    let mut shape_wire = [0u8; CURSOR_SHAPE_HDR_LEN + 8];
    assert_eq!(encode_cursor_packet_into(&shape, &mut shape_wire), Ok(28));

    assert_eq!(
        decode_cursor_packet(&[]),
        Err(ProtoError::BufferTooShort {
            expected: CURSOR_MOVE_LEN,
            actual: 0
        })
    );
    assert_eq!(
        decode_cursor_packet(&move_wire[..15]),
        Err(ProtoError::BufferTooShort {
            expected: CURSOR_MOVE_LEN,
            actual: 15
        })
    );
    let mut bad_vis = move_wire;
    bad_vis[1] = 2;
    assert_eq!(
        decode_cursor_packet(&bad_vis),
        Err(ProtoError::InvalidBooleanByte {
            field: "visible",
            value: 2
        })
    );
    let mut bad_kind = move_wire;
    bad_kind[0] = 7;
    assert_eq!(
        decode_cursor_packet(&bad_kind),
        Err(ProtoError::UnknownCursorPacketKind(7))
    );
    assert_eq!(
        CursorPacketKind::try_from(2),
        Err(ProtoError::UnknownCursorPacketKind(2))
    );
    assert_eq!(
        decode_cursor_packet(&shape_wire[..19]),
        Err(ProtoError::BufferTooShort {
            expected: CURSOR_SHAPE_HDR_LEN,
            actual: 19
        })
    );
    assert_eq!(
        decode_cursor_packet(&shape_wire[..27]),
        Err(ProtoError::BufferTooShort {
            expected: 28,
            actual: 27
        })
    );
    assert_eq!(
        encode_cursor_packet_into(&mv, &mut [0u8; 15]),
        Err(ProtoError::BufferTooShort {
            expected: CURSOR_MOVE_LEN,
            actual: 15
        })
    );
    assert_eq!(
        encode_cursor_packet_into(&shape, &mut [0u8; 27]),
        Err(ProtoError::BufferTooShort {
            expected: 28,
            actual: 27
        })
    );
    let oversized = vec![0u8; usize::from(u16::MAX) + 1];
    let oversized_shape = CursorPacket::Shape {
        shape_id: 1,
        width: 128,
        height: 128,
        hotspot_x: 0,
        hotspot_y: 0,
        compressed_bgra: &oversized,
    };
    let mut big_out = vec![0u8; CURSOR_SHAPE_HDR_LEN + oversized.len()];
    assert_eq!(
        encode_cursor_packet_into(&oversized_shape, &mut big_out),
        Err(ProtoError::FieldOutOfRange {
            field: "compressed_bgra_len",
            value: 65_536,
            max: 65_535
        })
    );
}

#[test]
fn golden_audio_frame_header_12_byte_wire_contract() {
    assert_eq!(AudioCodecTag::Pcm16.as_u8(), AUDIO_CODEC_PCM16);
    assert_eq!(AudioCodecTag::ImaAdpcm.as_u8(), AUDIO_CODEC_IMA_ADPCM);
    assert_eq!(AudioCodecTag::Opus.as_u8(), AUDIO_CODEC_OPUS);
    assert_eq!(AudioCodecTag::try_from(0), Ok(AudioCodecTag::Pcm16));
    assert_eq!(AudioCodecTag::try_from(1), Ok(AudioCodecTag::ImaAdpcm));
    assert_eq!(AudioCodecTag::try_from(2), Ok(AudioCodecTag::Opus));
    assert_eq!(
        AudioCodecTag::try_from(3),
        Err(ProtoError::UnknownAudioCodec(3))
    );

    // 2.5 ms @ 48 kHz stereo IMA-ADPCM frame (120 samples)
    let hdr_2_5ms = AudioFrameHeader::new(
        AudioCodecTag::ImaAdpcm,
        2,
        48,
        120,
        AUDIO_FLAG_DISCONTINUITY | AUDIO_FLAG_PLC_HINT,
        0x1234,
        0x89AB_CDEF,
    );
    assert_eq!(hdr_2_5ms.codec(), Ok(AudioCodecTag::ImaAdpcm));

    let mut wire = [0xAAu8; AUDIO_FRAME_HDR_LEN];
    assert_eq!(
        encode_audio_frame_header_into(&hdr_2_5ms, &mut wire),
        Ok(12)
    );
    let expected: [u8; 12] = [
        0x01, // codec_tag = ImaAdpcm (1)
        0x02, // channels = 2
        0x30, // sample_rate_khz = 48
        0x05, // flags = DISCONTINUITY (0x01) | PLC_HINT (0x04)
        0x78, 0x00, // frame_samples = 120 LE
        0x34, 0x12, // seq = 0x1234 LE
        0xEF, 0xCD, 0xAB, 0x89, // capture_ts_us = 0x89ABCDEF LE
    ];
    assert_eq!(wire, expected);
    assert_eq!(decode_audio_frame_header(&wire), Ok(hdr_2_5ms));
    assert_eq!(AudioFrameHeader::decode(&wire), Ok(hdr_2_5ms));

    // 5 ms @ 48 kHz stereo Opus silence frame (240 samples)
    let hdr_5ms = AudioFrameHeader {
        codec_tag: AUDIO_CODEC_OPUS,
        channels: 2,
        sample_rate_khz: 48,
        frame_samples: 240,
        flags: AUDIO_FLAG_NONE | AUDIO_FLAG_SILENCE,
        seq: 65_535,
        capture_ts_us: 5_000,
    };
    assert_eq!(hdr_5ms.encode_into(&mut wire), Ok(12));
    assert_eq!(decode_audio_frame_header(&wire), Ok(hdr_5ms));

    // Error rejection cases
    let mut short = [0u8; 11];
    assert_eq!(
        encode_audio_frame_header_into(&hdr_2_5ms, &mut short),
        Err(ProtoError::BufferTooShort {
            expected: AUDIO_FRAME_HDR_LEN,
            actual: 11,
        })
    );
    assert_eq!(
        decode_audio_frame_header(&short),
        Err(ProtoError::BufferTooShort {
            expected: AUDIO_FRAME_HDR_LEN,
            actual: 11,
        })
    );
    let mut bad_codec_hdr = hdr_2_5ms;
    bad_codec_hdr.codec_tag = 9;
    assert_eq!(
        encode_audio_frame_header_into(&bad_codec_hdr, &mut wire),
        Err(ProtoError::UnknownAudioCodec(9))
    );
    wire[0] = 42;
    assert_eq!(
        decode_audio_frame_header(&wire),
        Err(ProtoError::UnknownAudioCodec(42))
    );
}

// ============================================================================
// Proptest roundtrip & algebraic invariant suites
// ============================================================================

fn arb_packet_type() -> impl Strategy<Value = PacketType> {
    prop_oneof![
        Just(PacketType::VideoSlice),
        Just(PacketType::FecParity),
        Just(PacketType::BlitOp),
        Just(PacketType::DamageTile),
        Just(PacketType::CursorShape),
        Just(PacketType::AudioFrame),
        Just(PacketType::FeedbackAck),
        Just(PacketType::ControlSync),
    ]
}

fn arb_codec_mode() -> impl Strategy<Value = CodecMode> {
    prop_oneof![
        Just(CodecMode::Hevc),
        Just(CodecMode::H264),
        Just(CodecMode::Av1),
        Just(CodecMode::YCoCgRLossless),
        Just(CodecMode::BlitOps),
        Just(CodecMode::Opus),
        Just(CodecMode::RawControl),
    ]
}

fn arb_header() -> impl Strategy<Value = PacketHeader> {
    (
        arb_packet_type(),
        any::<u8>(),
        0u8..=MAX_STREAM_ID,
        0u8..=MAX_KEY_EPOCH,
        0u8..=MAX_SLICE_ID,
        arb_codec_mode(),
        any::<u16>(),
        0u32..=MAX_FRAME_ID,
        any::<u8>(),
        any::<u8>(),
        any::<u8>(),
        any::<u32>(),
    )
        .prop_map(
            |(
                packet_type,
                flags,
                stream_id,
                key_epoch,
                slice_id,
                codec_mode,
                packet_seq,
                frame_id,
                sym_idx,
                data_k,
                parity_m,
                capture_ts_us,
            )| {
                PacketHeader::new(
                    packet_type,
                    PacketFlags::from_bits(flags),
                    stream_id,
                    key_epoch,
                    slice_id,
                    codec_mode,
                    packet_seq,
                    frame_id,
                    sym_idx,
                    data_k,
                    parity_m,
                    capture_ts_us,
                )
            },
        )
}

fn arb_blit_op() -> impl Strategy<Value = BlitOp> {
    (
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
    )
        .prop_map(
            |(src_x, src_y, dst_x, dst_y, width, height, surface_id, flags)| BlitOp {
                src_x,
                src_y,
                dst_x,
                dst_y,
                width,
                height,
                surface_id,
                flags: BlitFlags::from_bits(flags),
            },
        )
}

fn arb_tile_encoding() -> impl Strategy<Value = TileEncoding> {
    prop_oneof![
        Just(TileEncoding::RawPixels),
        Just(TileEncoding::YCoCgRLossless),
        Just(TileEncoding::YCoCgRPaletteRle),
        Just(TileEncoding::SolidFill),
        Just(TileEncoding::HistoryRef),
    ]
}

fn arb_cursor_format() -> impl Strategy<Value = CursorPixelFormat> {
    prop_oneof![
        Just(CursorPixelFormat::Rgba8Premul),
        Just(CursorPixelFormat::Bgra8Premul),
        Just(CursorPixelFormat::MonochromeMask),
        Just(CursorPixelFormat::CachedReference),
    ]
}

fn arb_audio_codec_tag() -> impl Strategy<Value = AudioCodecTag> {
    prop_oneof![
        Just(AudioCodecTag::Pcm16),
        Just(AudioCodecTag::ImaAdpcm),
        Just(AudioCodecTag::Opus),
    ]
}

fn arb_chroma_format() -> impl Strategy<Value = ChromaFormat> {
    prop_oneof![Just(ChromaFormat::Yuv420), Just(ChromaFormat::Yuv444)]
}

fn arb_bit_depth() -> impl Strategy<Value = BitDepth> {
    prop_oneof![Just(BitDepth::Bit8), Just(BitDepth::Bit10)]
}

fn arb_control_sync() -> impl Strategy<Value = ControlSync> {
    prop_oneof![
        (any::<u32>(), any::<u16>(), any::<bool>()).prop_map(|(probe_id, probe_mtu, is_jumbo)| {
            ControlSync::MtuProbe {
                probe_id,
                probe_mtu,
                is_jumbo,
            }
        }),
        (any::<u32>(), any::<u16>(), any::<u32>()).prop_map(|(probe_id, acked_mtu, rx_ts_us)| {
            ControlSync::MtuProbeReply {
                probe_id,
                acked_mtu,
                rx_ts_us,
            }
        }),
        (any::<i32>(), any::<u32>(), any::<u32>()).prop_map(
            |(phase_error_us, refresh_interval_us, vblank_seq)| ControlSync::VsyncPhase {
                phase_error_us,
                refresh_interval_us,
                vblank_seq,
            }
        ),
        (
            0u32..=MAX_FRAME_ID,
            any::<u8>(),
            any::<bool>(),
            any::<u32>()
        )
            .prop_map(
                |(base_ltr_frame_id, ltr_slot_id, force_idr, target_bitrate_kbps)| {
                    ControlSync::LtrRequest {
                        base_ltr_frame_id,
                        ltr_slot_id,
                        force_idr,
                        target_bitrate_kbps,
                    }
                }
            ),
        any::<u16>().prop_map(|reason_code| ControlSync::Pause { reason_code }),
        (any::<bool>(), 0u8..=MAX_KEY_EPOCH).prop_map(|(request_keyframe, resume_epoch)| {
            ControlSync::Resume {
                request_keyframe,
                resume_epoch,
            }
        }),
        (0u8..=MAX_KEY_EPOCH, 0u32..=MAX_FRAME_ID).prop_map(|(next_epoch, effective_frame_id)| {
            ControlSync::KeyEpochRotate {
                next_epoch,
                effective_frame_id,
            }
        }),
        (1u16..=u16::MAX, 1u16..=u16::MAX, any::<u16>(), 0u32..=FRAME_ID_MASK).prop_map(
            |(width, height, scale_factor_x100, effective_frame_id)| {
                ControlSync::ResolutionChange {
                    width,
                    height,
                    scale_factor_x100,
                    effective_frame_id,
                }
            },
        ),
        (0u32..=FRAME_ID_MASK, 0u8..MAX_FEC_DATA_K, any::<u64>()).prop_map(
            |(frame_id, base_sym_idx, missing_mask)| {
                ControlSync::nack(frame_id, base_sym_idx, missing_mask)
            },
        ),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_header_roundtrip_and_nonce_equivalence(
        header in arb_header(),
        salt in any::<[u8; 4]>(),
    ) {
        let mut wire = [0u8; HEADER_LEN];
        let written = encode_header_into(&header, &mut wire).unwrap();
        prop_assert_eq!(written, HEADER_LEN);

        let decoded = decode_header(&wire).unwrap();
        prop_assert_eq!(decoded, header);

        // Struct-based nonce builder and raw wire-header nonce builder MUST match byte-for-byte.
        let n_struct = build_aead_nonce(&header, salt);
        let n_wire = build_aead_nonce_from_wire(&wire, salt);
        prop_assert_eq!(n_struct, n_wire);
        prop_assert_eq!(&n_wire[0..4], &salt[..]);
        prop_assert_eq!(n_wire[4], wire[2]);
        prop_assert_eq!(&n_wire[5..8], &wire[6..9]);
        prop_assert_eq!(&n_wire[8..10], &wire[4..6]);
        prop_assert_eq!(n_wire[10], wire[3] >> 4);
        prop_assert_eq!(n_wire[11], wire[9]);
    }

    #[test]
    fn prop_blit_ops_batch_roundtrip(ops in prop::collection::vec(arb_blit_op(), 0..32)) {
        let mut buf = vec![0u8; ops.len() * BLIT_OP_LEN];
        let written = encode_blit_ops_into(&ops, &mut buf).unwrap();
        prop_assert_eq!(written, ops.len() * BLIT_OP_LEN);

        let decoded: Vec<BlitOp> = BlitOpIter::new(&buf).unwrap().collect();
        prop_assert_eq!(decoded, ops);
    }

    #[test]
    fn prop_damage_tile_header_roundtrip(
        x in any::<u16>(),
        y in any::<u16>(),
        width in any::<u16>(),
        height in any::<u16>(),
        payload_len in any::<u16>(),
        encoding in arb_tile_encoding(),
        flags in any::<u8>(),
    ) {
        let tile = DamageTileHeader {
            x,
            y,
            width,
            height,
            payload_len,
            encoding,
            flags: TileFlags::from_bits(flags),
        };
        let mut buf = [0u8; DAMAGE_TILE_HEADER_LEN];
        prop_assert_eq!(encode_damage_tile_header_into(&tile, &mut buf).unwrap(), 12);
        prop_assert_eq!(decode_damage_tile_header(&buf).unwrap(), tile);
    }

    #[test]
    fn prop_feedback_ack_roundtrip(
        sack_bitmap in any::<u64>(),
        echo_capture_ts_us in any::<u32>(),
        owd_gradient_us in any::<i32>(),
        ltr_frame_id in 0u32..=MAX_FRAME_ID,
        recv_rate_kbps in any::<u32>(),
        highest_packet_seq in any::<u16>(),
        decode_queue_depth in any::<u8>(),
        flags in any::<u8>(),
        ltr_slot_id in any::<u8>(),
    ) {
        let ack = FeedbackAck {
            sack_bitmap,
            echo_capture_ts_us,
            owd_gradient_us,
            ltr_frame_id,
            recv_rate_kbps,
            highest_packet_seq,
            decode_queue_depth,
            flags: FeedbackFlags::from_bits(flags),
            ltr_slot_id,
        };
        let mut buf = [0u8; FEEDBACK_ACK_LEN];
        prop_assert_eq!(encode_feedback_ack_into(&ack, &mut buf).unwrap(), 28);
        prop_assert_eq!(decode_feedback_ack(&buf).unwrap(), ack);
    }

    #[test]
    fn prop_cursor_shape_header_roundtrip(
        shape_hash in any::<u64>(),
        width in any::<u16>(),
        height in any::<u16>(),
        hotspot_x in any::<u16>(),
        hotspot_y in any::<u16>(),
        payload_len in any::<u16>(),
        format in arb_cursor_format(),
        flags in any::<u8>(),
    ) {
        let cursor = CursorShapeHeader {
            shape_hash,
            width,
            height,
            hotspot_x,
            hotspot_y,
            payload_len,
            format,
            flags: CursorFlags::from_bits(flags),
        };
        let mut buf = [0u8; CURSOR_SHAPE_HEADER_LEN];
        prop_assert_eq!(encode_cursor_shape_header_into(&cursor, &mut buf).unwrap(), 20);
        prop_assert_eq!(decode_cursor_shape_header(&buf).unwrap(), cursor);
    }

    #[test]
    fn prop_control_sync_roundtrip(msg in arb_control_sync()) {
        let mut buf = [0u8; CONTROL_SYNC_LEN];
        prop_assert_eq!(encode_control_sync_into(&msg, &mut buf).unwrap(), 16);
        prop_assert_eq!(decode_control_sync(&buf).unwrap(), msg);
    }

    #[test]
    fn prop_frame_id_wrap_arithmetic(base in 0u32..=MAX_FRAME_ID, delta in 1u32..0x0080_0000) {
        let advanced = frame_id_wrapping_add(base, delta);
        prop_assert!(advanced <= FRAME_ID_MASK);
        prop_assert_eq!(frame_id_wrapping_sub(advanced, base), delta);
        prop_assert_eq!(frame_id_diff(advanced, base), delta.cast_signed());
        prop_assert_eq!(frame_id_diff(base, advanced), -delta.cast_signed());
        prop_assert!(frame_id_is_newer(advanced, base));
        prop_assert!(!frame_id_is_newer(base, advanced));
        prop_assert_eq!(frame_id_cmp(advanced, base), Ordering::Greater);
        prop_assert_eq!(frame_id_cmp(base, advanced), Ordering::Less);
    }

    #[test]
    fn prop_cursor_packet_move_roundtrip(
        x in any::<i16>(),
        y in any::<i16>(),
        visible in any::<bool>(),
        shape_id in any::<u64>(),
    ) {
        let pkt = CursorPacket::Move {
            x,
            y,
            visible,
            shape_id,
        };
        let mut buf = [0u8; CURSOR_MOVE_LEN];
        prop_assert_eq!(encode_cursor_packet_into(&pkt, &mut buf).unwrap(), CURSOR_MOVE_LEN);
        prop_assert_eq!(decode_cursor_packet(&buf).unwrap(), pkt);
    }

    #[test]
    fn prop_cursor_packet_shape_roundtrip(
        shape_id in any::<u64>(),
        width in any::<u16>(),
        height in any::<u16>(),
        hotspot_x in any::<u16>(),
        hotspot_y in any::<u16>(),
        payload in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        let pkt = CursorPacket::Shape {
            shape_id,
            width,
            height,
            hotspot_x,
            hotspot_y,
            compressed_bgra: &payload,
        };
        let mut buf = vec![0u8; pkt.encoded_len()];
        let written = encode_cursor_packet_into(&pkt, &mut buf).unwrap();
        prop_assert_eq!(written, CURSOR_SHAPE_HDR_LEN + payload.len());
        prop_assert_eq!(decode_cursor_packet(&buf).unwrap(), pkt);
    }

    #[test]
    fn prop_audio_frame_header_roundtrip(
        codec in arb_audio_codec_tag(),
        channels in any::<u8>(),
        sample_rate_khz in any::<u8>(),
        frame_samples in any::<u16>(),
        flags in any::<u8>(),
        seq in any::<u16>(),
        capture_ts_us in any::<u32>(),
    ) {
        let hdr = AudioFrameHeader::new(
            codec,
            channels,
            sample_rate_khz,
            frame_samples,
            flags,
            seq,
            capture_ts_us,
        );
        let mut buf = [0u8; AUDIO_FRAME_HDR_LEN];
        prop_assert_eq!(
            encode_audio_frame_header_into(&hdr, &mut buf).unwrap(),
            AUDIO_FRAME_HDR_LEN
        );
        let decoded = decode_audio_frame_header(&buf).unwrap();
        prop_assert_eq!(decoded, hdr);
        prop_assert_eq!(decoded.codec(), Ok(codec));
    }

    #[test]
    fn prop_negotiation_v2_roundtrip(
        chroma in arb_chroma_format(),
        bit_depth in arb_bit_depth(),
        hdr_enabled in any::<bool>(),
        cursor_channel_enabled in any::<bool>(),
        ltr_enabled in any::<bool>(),
        preferred_slices in 1u8..=16,
        width in 64u16..=7680,
        height in 64u16..=4320,
    ) {
        let mut caps = StreamCapabilities::desktop_default();
        caps.supports_hdr = hdr_enabled;
        caps.supports_hardware_cursor = cursor_channel_enabled;
        caps.supports_ltr_recovery = ltr_enabled;

        let offer = StreamOffer {
            protocol_version: USP_VERSION,
            session_id: [0x5A; 16],
            stream_id: 2,
            preferred_mode: StreamMode::HybridAdaptive,
            preferred_transport: TransportMode::RawUdp,
            sender_udp_port: 44_000,
            width,
            height,
            target_fps: 120,
            initial_bitrate_kbps: 20_000,
            min_bitrate_kbps: 1_000,
            max_bitrate_kbps: 100_000,
            initial_mtu: DEFAULT_INITIAL_MTU,
            audio: Some(AudioConfig::stereo_low_latency()),
            capabilities: caps.clone(),
            preferred_slices_per_frame: preferred_slices,
        };
        prop_assert!(offer.validate().is_ok());

        let offer_bin = postcard::to_allocvec(&offer).unwrap();
        let offer_from_bin: StreamOffer = postcard::from_bytes(&offer_bin).unwrap();
        prop_assert_eq!(&offer_from_bin, &offer);

        let offer_json = serde_json::to_string(&offer).unwrap();
        let offer_from_json: StreamOffer = serde_json::from_str(&offer_json).unwrap();
        prop_assert_eq!(&offer_from_json, &offer);

        let accept = StreamAccept {
            protocol_version: USP_VERSION,
            session_id: offer.session_id,
            stream_id: offer.stream_id,
            accepted: true,
            reject_reason: None,
            selected_mode: StreamMode::HybridAdaptive,
            selected_transport: TransportMode::RawUdp,
            selected_video_codec: CodecMode::Hevc,
            selected_cipher: CipherSuite::Aes128Gcm,
            receiver_udp_port: 44_001,
            negotiated_width: width,
            negotiated_height: height,
            negotiated_fps: 120,
            negotiated_mtu: 1452,
            negotiated_slices_per_frame: preferred_slices,
            initial_key_epoch: 0,
            audio: offer.audio,
            capabilities: caps,
            selected_chroma: chroma,
            selected_bit_depth: bit_depth,
            hdr_enabled,
            cursor_channel_enabled,
            ltr_enabled,
        };
        prop_assert!(accept.validate().is_ok());

        let accept_bin = postcard::to_allocvec(&accept).unwrap();
        let accept_from_bin: StreamAccept = postcard::from_bytes(&accept_bin).unwrap();
        prop_assert_eq!(&accept_from_bin, &accept);

        let accept_json = serde_json::to_string(&accept).unwrap();
        let accept_from_json: StreamAccept = serde_json::from_str(&accept_json).unwrap();
        prop_assert_eq!(&accept_from_json, &accept);
    }
}
