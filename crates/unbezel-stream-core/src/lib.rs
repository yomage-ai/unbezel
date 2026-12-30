//! Pure-Rust, zero-unsafe, zero-allocation hot-path streaming algorithm core for
//! the Unbezel Stream Protocol (USP v1).
//!
//! This crate is self-contained and has no OS, network, or wire-protocol crate
//! dependencies. All hot-path state machines operate on pre-allocated fixed
//! buffers and explicit microsecond timestamps for deterministic simulation and
//! multi-GB/s throughput.

#![forbid(unsafe_code)]

pub mod cc;
pub mod chaos;
pub mod fec;
pub mod ltr;
pub mod pll;
pub mod reassembler;

pub use cc::{
    BandwidthState, CcFeedback, CcSnapshot, FecRecommendation, GilbertElliottConfig,
    GilbertElliottTracker, LinkProfile, PacingDecision, SendTimestampTracker, SlicePacer,
    TwccCalibration, UspCc, UspCcConfig,
};
pub use chaos::{
    BandwidthStep, ChaosConfig, ChaosNetwork, ChaosStats, DeliveredPacket, DropReason, SendOutcome,
    XorShift64Star,
};
pub use fec::{FecDecoder, FecEncoder, FecError, MAX_DATA_K, MAX_PARITY_M, MAX_TOTAL_SYMBOLS};
pub use ltr::{DecoderFeedback, EncodeDirective, LtrConfig, LtrController, LtrSlotState, LtrStats};
pub use pll::{VsyncPll, VsyncPllConfig, VsyncPllSample, VsyncPllSnapshot};
pub use reassembler::{
    CompletedFrame, FrameRingReassembler, IngestEvent, ReassemblerConfig, ReassemblerError,
    ReassemblerStats, SliceSpan,
};

/// USP protocol version encoded in the upper nibble of wire header byte 0.
pub const USP_VERSION: u8 = 1;

/// Exact byte length of the little-endian USP v1 wire header.
pub const USP_HEADER_LEN: usize = 16;

/// Exact byte length of the deterministic AEAD nonce derived from the USP header.
pub const USP_NONCE_LEN: usize = 12;

/// Bitmask for 24-bit `frame_id` values (`0..=0x00FF_FFFF`).
pub const FRAME_ID_MASK: u32 = 0x00FF_FFFF;

/// Wire header flag bit: packet belongs to a keyframe / IDR frame.
pub const FLAG_KEYFRAME: u8 = 0x01;
/// Wire header flag bit: final data symbol of the current slice.
pub const FLAG_END_OF_SLICE: u8 = 0x02;
/// Wire header flag bit: final data symbol of the current frame.
pub const FLAG_END_OF_FRAME: u8 = 0x04;
/// Wire header flag bit: frame is marked as a Long-Term Reference candidate.
pub const FLAG_LTR_CANDIDATE: u8 = 0x08;
/// Wire header flag bit: retransmission / recovery hint.
pub const FLAG_RETRANSMIT_HINT: u8 = 0x10;
/// Wire header flag bit: payload is AEAD encrypted.
pub const FLAG_ENCRYPTED: u8 = 0x20;
/// Wire header flag bit: jumbo LAN MTU packet.
pub const FLAG_JUMBO_MTU: u8 = 0x40;
/// Wire header flag bit: idle heartbeat packet.
pub const FLAG_IDLE_HEARTBEAT: u8 = 0x80;

/// Packet metadata mirroring the 16-byte USP v1 wire header fields.
///
/// Designed so `unbezel-stream-proto` integration requires only a trivial
/// `From<&PacketHeader>` conversion without pulling wire-codec dependencies
/// into the algorithm core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacketMeta {
    /// 24-bit wrapping frame identifier (`0..=0x00FF_FFFF`).
    pub frame_id: u32,
    /// 4-bit slice index within the frame (`0..=15`).
    pub slice_id: u8,
    /// Symbol index within the FEC block (`0..data_k` for source, `data_k..data_k+parity_m` for parity).
    pub sym_idx: u8,
    /// Number of source (data) symbols `K` in this FEC block (`1..=128`).
    pub data_k: u8,
    /// Number of Cauchy RS parity symbols `M` in this FEC block (`0..=64`).
    pub parity_m: u8,
    /// 16-bit wrapping per-stream packet sequence number.
    pub packet_seq: u16,
    /// 32-bit wrapping sender capture timestamp in microseconds.
    pub capture_ts_us: u32,
    /// Wire flags bitmask (`FLAG_*`).
    pub flags: u8,
}

impl PacketMeta {
    /// Returns the 24-bit masked `frame_id`.
    #[inline]
    pub const fn frame_id_u24(self) -> u32 {
        self.frame_id & FRAME_ID_MASK
    }

    /// Returns `true` if `sym_idx` refers to a source (data) symbol (`sym_idx < data_k`).
    #[inline]
    pub const fn is_data_symbol(self) -> bool {
        self.sym_idx < self.data_k
    }

    /// Returns `true` if `sym_idx` refers to a parity symbol (`data_k <= sym_idx < data_k + parity_m`).
    #[inline]
    pub const fn is_parity_symbol(self) -> bool {
        self.sym_idx >= self.data_k
            && (self.sym_idx as u16) < (self.data_k as u16 + self.parity_m as u16)
    }

    /// Returns `true` if `FLAG_END_OF_SLICE` is set.
    #[inline]
    pub const fn is_end_of_slice(self) -> bool {
        (self.flags & FLAG_END_OF_SLICE) != 0
    }

    /// Returns `true` if `FLAG_END_OF_FRAME` is set.
    #[inline]
    pub const fn is_end_of_frame(self) -> bool {
        (self.flags & FLAG_END_OF_FRAME) != 0
    }

    /// Returns `true` if `FLAG_KEYFRAME` is set.
    #[inline]
    pub const fn is_keyframe(self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }

    /// Returns `true` if `FLAG_LTR_CANDIDATE` is set.
    #[inline]
    pub const fn is_ltr_candidate(self) -> bool {
        (self.flags & FLAG_LTR_CANDIDATE) != 0
    }

    /// Decodes the core metadata fields from an exact 16-byte little-endian USP v1 wire header.
    ///
    /// Wire contract:
    /// - Byte 0: `(version: 4b << 4) | (packet_type: 4b)`
    /// - Byte 1: `flags`
    /// - Byte 2: `(stream_id: 4b << 4) | (key_epoch: 4b)`
    /// - Byte 3: `(slice_id: 4b << 4) | (codec_mode: 4b)`
    /// - Bytes 4..6: `packet_seq: u16` LE
    /// - Bytes 6..9: `frame_id: u24` LE
    /// - Byte 9: `sym_idx: u8`
    /// - Byte 10: `data_k: u8`
    /// - Byte 11: `parity_m: u8`
    /// - Bytes 12..16: `capture_ts_us: u32` LE
    #[inline]
    pub const fn from_usp_header_bytes(header: &[u8; USP_HEADER_LEN]) -> Self {
        let flags = header[1];
        let slice_id = header[3] >> 4;
        let packet_seq = u16::from_le_bytes([header[4], header[5]]);
        let frame_id = u32::from_le_bytes([header[6], header[7], header[8], 0]);
        let sym_idx = header[9];
        let data_k = header[10];
        let parity_m = header[11];
        let capture_ts_us = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
        Self {
            frame_id,
            slice_id,
            sym_idx,
            data_k,
            parity_m,
            packet_seq,
            capture_ts_us,
            flags,
        }
    }

    /// Encodes this metadata plus protocol routing nibbles into the exact 16-byte LE USP v1 header.
    #[inline]
    pub const fn to_usp_header_bytes(
        self,
        packet_type: u8,
        stream_id: u8,
        key_epoch: u8,
        codec_mode: u8,
    ) -> [u8; USP_HEADER_LEN] {
        let seq_le = self.packet_seq.to_le_bytes();
        let fid_le = (self.frame_id & FRAME_ID_MASK).to_le_bytes();
        let ts_le = self.capture_ts_us.to_le_bytes();
        [
            (USP_VERSION << 4) | (packet_type & 0x0F),
            self.flags,
            ((stream_id & 0x0F) << 4) | (key_epoch & 0x0F),
            ((self.slice_id & 0x0F) << 4) | (codec_mode & 0x0F),
            seq_le[0],
            seq_le[1],
            fid_le[0],
            fid_le[1],
            fid_le[2],
            self.sym_idx,
            self.data_k,
            self.parity_m,
            ts_le[0],
            ts_le[1],
            ts_le[2],
            ts_le[3],
        ]
    }

    /// Converts this core metadata into a full [`unbezel_stream_proto::PacketHeader`].
    #[inline]
    pub const fn to_packet_header(
        self,
        packet_type: unbezel_stream_proto::PacketType,
        stream_id: u8,
        key_epoch: u8,
        codec_mode: unbezel_stream_proto::CodecMode,
    ) -> unbezel_stream_proto::PacketHeader {
        unbezel_stream_proto::PacketHeader::new(
            packet_type,
            unbezel_stream_proto::PacketFlags::from_bits(self.flags),
            stream_id & 0x0F,
            key_epoch & 0x0F,
            self.slice_id & 0x0F,
            codec_mode,
            self.packet_seq,
            self.frame_id,
            self.sym_idx,
            self.data_k,
            self.parity_m,
            self.capture_ts_us,
        )
    }

    /// Derives the deterministic 12-byte AEAD nonce matching the USP v1 wire contract.
    ///
    /// Layout:
    /// - `nonce[0..4] = session_salt[0..4]`
    /// - `nonce[4]    = (stream_id << 4) | (key_epoch & 0x0F)`
    /// - `nonce[5..8] = frame_id_le[0..3]`
    /// - `nonce[8..10]= packet_seq_le[0..2]`
    /// - `nonce[10]   = slice_id & 0x0F`
    /// - `nonce[11]   = sym_idx`
    #[inline]
    pub const fn derive_aead_nonce(
        self,
        session_salt: [u8; 4],
        stream_id: u8,
        key_epoch: u8,
    ) -> [u8; USP_NONCE_LEN] {
        let fid_le = (self.frame_id & FRAME_ID_MASK).to_le_bytes();
        let seq_le = self.packet_seq.to_le_bytes();
        [
            session_salt[0],
            session_salt[1],
            session_salt[2],
            session_salt[3],
            ((stream_id & 0x0F) << 4) | (key_epoch & 0x0F),
            fid_le[0],
            fid_le[1],
            fid_le[2],
            seq_le[0],
            seq_le[1],
            self.slice_id & 0x0F,
            self.sym_idx,
        ]
    }
}

impl From<&unbezel_stream_proto::PacketHeader> for PacketMeta {
    #[inline]
    fn from(h: &unbezel_stream_proto::PacketHeader) -> Self {
        Self {
            frame_id: h.frame_id & FRAME_ID_MASK,
            slice_id: h.slice_id & 0x0F,
            sym_idx: h.sym_idx,
            data_k: h.data_k,
            parity_m: h.parity_m,
            packet_seq: h.packet_seq,
            capture_ts_us: h.capture_ts_us,
            flags: h.flags.bits(),
        }
    }
}

impl From<unbezel_stream_proto::PacketHeader> for PacketMeta {
    #[inline]
    fn from(h: unbezel_stream_proto::PacketHeader) -> Self {
        Self::from(&h)
    }
}

/// Derives the deterministic 12-byte AEAD nonce directly from a raw 16-byte USP v1 wire header.
#[inline]
pub const fn derive_aead_nonce_from_header(
    header: &[u8; USP_HEADER_LEN],
    session_salt: [u8; 4],
) -> [u8; USP_NONCE_LEN] {
    [
        session_salt[0],
        session_salt[1],
        session_salt[2],
        session_salt[3],
        header[2],
        header[6],
        header[7],
        header[8],
        header[4],
        header[5],
        header[3] >> 4,
        header[9],
    ]
}

/// Signed modular difference `a - b` in 24-bit wrapping frame-ID space.
///
/// Returns a value in `[-(1 << 23), (1 << 23) - 1]`. Positive values mean `a`
/// is newer than `b`.
#[inline]
pub const fn frame_id_diff(a: u32, b: u32) -> i32 {
    // Shift into the top 24 bits of a 32-bit signed integer so wrapping subtraction
    // sign-extends bit 23 automatically.
    let diff = (a.wrapping_sub(b) & FRAME_ID_MASK) << 8;
    (diff.cast_signed()) >> 8
}

/// Adds `delta` to a 24-bit `frame_id` modulo `2^24`.
#[inline]
pub const fn frame_id_wrapping_add(frame_id: u32, delta: u32) -> u32 {
    frame_id.wrapping_add(delta) & FRAME_ID_MASK
}

/// Returns `true` if `candidate` is strictly newer than `reference` in 24-bit wrapping space.
#[inline]
pub const fn frame_id_is_newer(candidate: u32, reference: u32) -> bool {
    frame_id_diff(candidate, reference) > 0
}

/// Signed modular difference `a - b` in 16-bit wrapping packet-sequence space.
#[inline]
pub const fn seq_diff(a: u16, b: u16) -> i32 {
    a.wrapping_sub(b).cast_signed() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_header_and_nonce_match_usp_contract() {
        let meta = PacketMeta {
            frame_id: 0x00AB_CDEF,
            slice_id: 0x0A,
            sym_idx: 19,
            data_k: 16,
            parity_m: 4,
            packet_seq: 0x1234,
            capture_ts_us: 0x89AB_CDEF,
            flags: FLAG_KEYFRAME | FLAG_END_OF_SLICE | FLAG_ENCRYPTED,
        };
        let hdr = meta.to_usp_header_bytes(1, 0x05, 0x03, 0x02);
        assert_eq!(hdr[0], 0x11); // version=1, packet_type=1
        assert_eq!(hdr[1], FLAG_KEYFRAME | FLAG_END_OF_SLICE | FLAG_ENCRYPTED);
        assert_eq!(hdr[2], 0x53); // stream_id=5, key_epoch=3
        assert_eq!(hdr[3], 0xA2); // slice_id=0xA, codec_mode=2
        assert_eq!(&hdr[4..6], &0x1234u16.to_le_bytes());
        assert_eq!(&hdr[6..9], &[0xEF, 0xCD, 0xAB]);
        assert_eq!(hdr[9], 19);
        assert_eq!(hdr[10], 16);
        assert_eq!(hdr[11], 4);
        assert_eq!(&hdr[12..16], &0x89AB_CDEFu32.to_le_bytes());

        assert_eq!(PacketMeta::from_usp_header_bytes(&hdr), meta);

        let salt = [0xDE, 0xAD, 0xBE, 0xEF];
        let n1 = meta.derive_aead_nonce(salt, 0x05, 0x03);
        let n2 = derive_aead_nonce_from_header(&hdr, salt);
        assert_eq!(n1, n2);
        assert_eq!(
            n1,
            [
                0xDE, 0xAD, 0xBE, 0xEF, // salt[0..4]
                0x53, // header[2]
                0xEF, 0xCD, 0xAB, // frame_id LE
                0x34, 0x12, // packet_seq LE
                0x0A, // slice_id
                19,   // sym_idx
            ]
        );
    }

    #[test]
    fn frame_id_24bit_wrap_arithmetic() {
        assert_eq!(frame_id_wrapping_add(FRAME_ID_MASK, 1), 0);
        assert_eq!(frame_id_diff(0, FRAME_ID_MASK), 1);
        assert_eq!(frame_id_diff(FRAME_ID_MASK, 0), -1);
        assert_eq!(frame_id_diff(5, FRAME_ID_MASK - 2), 8);
        assert!(frame_id_is_newer(0, FRAME_ID_MASK));
        assert!(!frame_id_is_newer(FRAME_ID_MASK, 0));
        assert_eq!(seq_diff(0, 65535), 1);
        assert_eq!(seq_diff(65535, 0), -1);
    }

    #[test]
    fn packet_meta_roundtrips_with_proto_packet_header() {
        let proto = unbezel_stream_proto::PacketHeader::new(
            unbezel_stream_proto::PacketType::FecParity,
            unbezel_stream_proto::PacketFlags::KEYFRAME
                | unbezel_stream_proto::PacketFlags::END_OF_SLICE
                | unbezel_stream_proto::PacketFlags::ENCRYPTED,
            0x05,
            0x03,
            0x0A,
            unbezel_stream_proto::CodecMode::Hevc,
            0x1234,
            0x00AB_CDEF,
            19,
            16,
            4,
            0x89AB_CDEF,
        );
        let meta = PacketMeta::from(&proto);
        let back = meta.to_packet_header(
            unbezel_stream_proto::PacketType::FecParity,
            0x05,
            0x03,
            unbezel_stream_proto::CodecMode::Hevc,
        );
        assert_eq!(back, proto);

        let mut proto_wire = [0u8; USP_HEADER_LEN];
        proto.encode_into(&mut proto_wire).unwrap();
        let meta_wire = meta.to_usp_header_bytes(
            unbezel_stream_proto::PacketType::FecParity.as_u8(),
            0x05,
            0x03,
            unbezel_stream_proto::CodecMode::Hevc.as_u8(),
        );
        assert_eq!(meta_wire, proto_wire);

        let salt = [0xDE, 0xAD, 0xBE, 0xEF];
        assert_eq!(
            meta.derive_aead_nonce(salt, 0x05, 0x03),
            proto.aead_nonce(salt)
        );
    }
}
