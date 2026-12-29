#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_stream_proto::{
    BlitOpIter, build_aead_nonce_from_wire, decode_audio_frame_header, decode_blit_op,
    decode_control_sync, decode_cursor_packet, decode_cursor_shape_header,
    decode_damage_tile_header, decode_fec_symbol_len, decode_feedback_ack, decode_header,
};

fuzz_target!(|data: &[u8]| {
    let _ = decode_header(data);
    if data.len() >= 16 {
        let mut hdr = [0u8; 16];
        hdr.copy_from_slice(&data[..16]);
        let _ = build_aead_nonce_from_wire(&hdr, [1, 2, 3, 4]);
    }
    let _ = decode_blit_op(data);
    if let Ok(iter) = BlitOpIter::new(data) {
        for _ in iter {}
    }
    let _ = decode_damage_tile_header(data);
    let _ = decode_feedback_ack(data);
    let _ = decode_control_sync(data);
    let _ = decode_cursor_packet(data);
    let _ = decode_cursor_shape_header(data);
    let _ = decode_audio_frame_header(data);
    let _ = decode_fec_symbol_len(data);
});
