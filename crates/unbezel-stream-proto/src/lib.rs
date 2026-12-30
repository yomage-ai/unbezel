//! USP (Unbezel Stream Protocol v1) wire protocol crate.
//!
//! Provides:
//! - [`header`]: Exact 16-byte Little-Endian wire header codec, deterministic 12-byte AEAD
//!   nonce builder (zero wire nonce overhead), and wrap-aware 24-bit `frame_id` helpers.
//! - [`payload`]: Zero-allocation fixed binary codecs for hot-plane packet payloads
//!   ([`BlitOp`], [`DamageTileHeader`], [`FeedbackAck`], [`CursorShapeHeader`],
//!   [`CursorPacket`], [`AudioFrameHeader`], [`ControlSync`]).
//! - [`negotiation`]: `serde`-enabled 0-RTT QUIC control-plane session negotiation structs
//!   ([`StreamOffer`], [`StreamAccept`], [`StreamCapabilities`], [`StreamMode`],
//!   [`ChromaFormat`], [`BitDepth`]).
//!
//! All hot-path codecs operate strictly on `&[u8]` / `&mut [u8]` with **zero heap allocations**
//! and `#![forbid(unsafe_code)]`.
//!
//! # Example
//! ```
//! use unbezel_stream_proto::{
//!     CodecMode, HEADER_LEN, PacketFlags, PacketHeader, PacketType, build_aead_nonce,
//!     build_aead_nonce_from_wire, decode_header, encode_header_into,
//! };
//!
//! let header = PacketHeader::new(
//!     PacketType::VideoSlice,
//!     PacketFlags::KEYFRAME | PacketFlags::ENCRYPTED,
//!     0,
//!     0,
//!     0,
//!     CodecMode::Hevc,
//!     1,
//!     42,
//!     0,
//!     1,
//!     0,
//!     12_345,
//! );
//! let mut wire = [0u8; HEADER_LEN];
//! encode_header_into(&header, &mut wire).unwrap();
//! assert_eq!(decode_header(&wire).unwrap(), header);
//!
//! let salt = [0xAA, 0xBB, 0xCC, 0xDD];
//! assert_eq!(
//!     build_aead_nonce(&header, salt),
//!     build_aead_nonce_from_wire(&wire, salt),
//! );
//! ```

#![forbid(unsafe_code)]

pub mod error;
pub mod header;
pub mod negotiation;
pub mod payload;

pub use error::ProtoError;
pub use header::{
    AEAD_NONCE_LEN, AEAD_TAG_LEN, CodecMode, FRAME_ID_MASK, HEADER_LEN, MAX_FEC_DATA_K,
    MAX_FEC_PARITY_M, MAX_FRAME_ID, MAX_KEY_EPOCH, MAX_NIBBLE, MAX_SLICE_ID, MAX_STREAM_ID,
    MEDIA_OVERHEAD_LEN, PacketFlags, PacketHeader, PacketType, USP_VERSION, build_aead_nonce,
    build_aead_nonce_from_wire, decode_header, encode_header_into, frame_id_cmp, frame_id_diff,
    frame_id_is_newer, frame_id_wrapping_add, frame_id_wrapping_sub, mask_frame_id, seq_is_newer,
    seq_wrapping_diff,
};
pub use negotiation::{
    AudioConfig, BitDepth, ChromaFormat, CipherSuite, DEFAULT_INITIAL_MTU,
    DEFAULT_PREFERRED_SLICES_PER_FRAME, DESKTOP_MAX_HEIGHT, DESKTOP_MAX_WIDTH, HKDF_DIR_C2S,
    HKDF_DIR_S2C, HKDF_EXPORTER_LABEL, HKDF_INFO_PREFIX, HKDF_KEY_SEGMENT, HKDF_PATH_SEP,
    HKDF_SALT_SEGMENT, JUMBO_LAN_MTU, MTU_PROBE_LADDER, STANDARD_LAN_MTU, StreamAccept,
    StreamCapabilities, StreamMode, StreamOffer, StreamRejectReason, TransportMode,
};
pub use payload::{
    AUDIO_CODEC_IMA_ADPCM, AUDIO_CODEC_OPUS, AUDIO_CODEC_PCM16, AUDIO_FLAG_DISCONTINUITY,
    AUDIO_FLAG_HAS_RED, AUDIO_FLAG_NONE, AUDIO_FLAG_PLC_HINT, AUDIO_FLAG_SILENCE,
    AUDIO_FRAME_HDR_LEN, AUDIO_RED_SUBHDR_LEN, AudioCodecTag, AudioFrameHeader, BLIT_OP_LEN,
    BlitFlags, BlitOp, BlitOpIter, CONTROL_SYNC_LEN, CURSOR_MOVE_LEN, CURSOR_SHAPE_HDR_LEN,
    CURSOR_SHAPE_HEADER_LEN, ControlSync, ControlSyncKind, CursorFlags, CursorPacket,
    CursorPacketKind, CursorPixelFormat, CursorShapeHeader, DAMAGE_TILE_HEADER_LEN,
    DamageTileHeader, FEC_SYMBOL_PREFIX_LEN, FEEDBACK_ACK_LEN, FeedbackAck, FeedbackFlags,
    TILE_HISTORY_REF_LEN, TileEncoding, TileFlags, decode_audio_frame_header,
    decode_audio_red_subhdr, decode_blit_op, decode_control_sync, decode_cursor_packet,
    decode_cursor_shape_header, decode_damage_tile_header, decode_fec_symbol_len,
    decode_feedback_ack, encode_audio_frame_header_into, encode_audio_red_subhdr_into,
    encode_blit_op_into, encode_blit_ops_into, encode_control_sync_into, encode_cursor_packet_into,
    encode_cursor_shape_header_into, encode_damage_tile_header_into, encode_fec_symbol_len_into,
    encode_feedback_ack_into,
};
