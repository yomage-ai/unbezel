//! Golden wire-format test vectors for `unbezel-stream-proto` (USP v1/v2 binary framing).

use unbezel_stream_proto::{
    AUDIO_CODEC_IMA_ADPCM, AUDIO_FLAG_NONE, AUDIO_FRAME_HDR_LEN, AudioFrameHeader, BLIT_OP_LEN,
    BlitFlags, BlitOp, CONTROL_SYNC_LEN, CURSOR_MOVE_LEN, CodecMode, ControlSync, CursorPacket,
    FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags, HEADER_LEN, PacketFlags, PacketHeader,
    PacketType, build_aead_nonce, build_aead_nonce_from_wire, decode_audio_frame_header,
    decode_blit_op, decode_control_sync, decode_cursor_packet, decode_feedback_ack, decode_header,
    encode_audio_frame_header_into, encode_blit_op_into, encode_control_sync_into,
    encode_cursor_packet_into, encode_feedback_ack_into, encode_header_into,
};

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[test]
fn usp_header_and_deterministic_nonce_golden_vector() {
    let hdr = PacketHeader::new(
        PacketType::VideoSlice,
        PacketFlags::KEYFRAME | PacketFlags::END_OF_FRAME | PacketFlags::ENCRYPTED,
        2,
        3,
        1,
        CodecMode::Hevc,
        0xABCD,
        0x0012_3456,
        4,
        16,
        4,
        0x1122_3344,
    );

    let mut raw = [0u8; HEADER_LEN];
    encode_header_into(&hdr, &mut raw).expect("encode header");
    assert_eq!(
        to_hex(&raw),
        "10252310cdab56341204100444332211",
        "USP 16-byte wire header layout drifted!"
    );
    assert_eq!(decode_header(&raw).expect("decode header"), hdr);

    let salt = [0xAA, 0xBB, 0xCC, 0xDD];
    let nonce = build_aead_nonce_from_wire(&raw, salt);
    assert_eq!(nonce, build_aead_nonce(&hdr, salt));
    assert_eq!(
        to_hex(&nonce),
        "aabbccdd23563412cdab0104",
        "USP 12-byte deterministic AEAD nonce layout drifted!"
    );
}

#[test]
fn usp_fixed_payload_codecs_golden_vectors() {
    // 1. BlitOp (16 bytes)
    let blit = BlitOp {
        src_x: 0,
        src_y: 32,
        dst_x: 0,
        dst_y: 0,
        width: 1920,
        height: 1048,
        surface_id: 0,
        flags: BlitFlags::OVERLAP_SAFE | BlitFlags::VERTICAL_SCROLL,
    };
    let mut blit_buf = [0u8; BLIT_OP_LEN];
    encode_blit_op_into(&blit, &mut blit_buf).expect("encode blit");
    assert_eq!(to_hex(&blit_buf), "00002000000000008007180400000300");
    assert_eq!(decode_blit_op(&blit_buf).expect("decode blit"), blit);

    // 2. FeedbackAck (28 bytes)
    let ack = FeedbackAck {
        sack_bitmap: 0x00FF_FFFF_0000_0001,
        echo_capture_ts_us: 500_000,
        owd_gradient_us: 1_250,
        ltr_frame_id: 0x0000_007F,
        recv_rate_kbps: 25_000,
        highest_packet_seq: 1024,
        decode_queue_depth: 2,
        flags: FeedbackFlags::LTR_ACK_VALID,
        ltr_slot_id: 1,
    };
    let mut ack_buf = [0u8; FEEDBACK_ACK_LEN];
    encode_feedback_ack_into(&ack, &mut ack_buf).expect("encode ack");
    assert_eq!(
        to_hex(&ack_buf),
        "0004020120a1070001000000ffffff00e20400007f000001a8610000"
    );
    assert_eq!(decode_feedback_ack(&ack_buf).expect("decode ack"), ack);

    // 3. ControlSync (16 bytes)
    let sync = ControlSync::MtuProbe {
        probe_id: 7,
        probe_mtu: 1452,
        is_jumbo: false,
    };
    let mut sync_buf = [0u8; CONTROL_SYNC_LEN];
    encode_control_sync_into(&sync, &mut sync_buf).expect("encode sync");
    assert_eq!(to_hex(&sync_buf), "0000ac05070000000000000000000000");
    assert_eq!(decode_control_sync(&sync_buf).expect("decode sync"), sync);

    // 4. CursorPacket::Move (16 bytes)
    let cursor = CursorPacket::Move {
        x: 1280,
        y: 720,
        visible: true,
        shape_id: 0x1122_3344_5566_7788,
    };
    let mut cur_buf = [0u8; CURSOR_MOVE_LEN];
    let written = encode_cursor_packet_into(&cursor, &mut cur_buf).expect("encode cursor move");
    assert_eq!(written, CURSOR_MOVE_LEN);
    assert_eq!(to_hex(&cur_buf), "000100000005d0028877665544332211");
    assert_eq!(
        decode_cursor_packet(&cur_buf).expect("decode cursor move"),
        cursor
    );

    // 5. AudioFrameHeader (12 bytes)
    let audio = AudioFrameHeader {
        capture_ts_us: 1_000_000,
        frame_samples: 120,
        seq: 42,
        codec_tag: AUDIO_CODEC_IMA_ADPCM,
        channels: 2,
        sample_rate_khz: 48,
        flags: AUDIO_FLAG_NONE,
    };
    let mut aud_buf = [0u8; AUDIO_FRAME_HDR_LEN];
    encode_audio_frame_header_into(&audio, &mut aud_buf).expect("encode audio hdr");
    assert_eq!(to_hex(&aud_buf), "0102300078002a0040420f00");
    assert_eq!(
        decode_audio_frame_header(&aud_buf).expect("decode audio hdr"),
        audio
    );
}
