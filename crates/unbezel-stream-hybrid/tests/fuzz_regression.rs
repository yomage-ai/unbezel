//! Malformed-input & fuzz-regression suite for `unbezel-stream-hybrid` decoders and compositor.
//!
//! Ensures hostile `fast_lz_decompress` streams, out-of-bounds `BlitOp` / `DamageTileHeader`
//! rectangles, and random tile payloads never panic, index out of bounds, or corrupt memory.

use proptest::prelude::*;
use unbezel_stream_hybrid::{
    codec::{DamageTileHeader, TileCodec, TileCodecScratch, fast_lz_decompress},
    compositor::Compositor,
    tile::PixelFormat,
};
use unbezel_stream_proto::{BlitFlags, BlitOp, TileEncoding, TileFlags};

#[test]
fn compositor_rejects_out_of_bounds_blit_and_damage_tiles_without_panic() {
    let mut comp = Compositor::new(128, 128, PixelFormat::Rgba8).expect("compositor");
    let bad_blits = [
        BlitOp {
            src_x: 100,
            src_y: 0,
            dst_x: 0,
            dst_y: 0,
            width: 64,
            height: 32,
            surface_id: 0,
            flags: BlitFlags::NONE,
        },
        BlitOp {
            src_x: 0,
            src_y: 0,
            dst_x: 120,
            dst_y: 120,
            width: 32,
            height: 32,
            surface_id: 0,
            flags: BlitFlags::OVERLAP_SAFE,
        },
        BlitOp {
            src_x: u16::MAX,
            src_y: u16::MAX,
            dst_x: u16::MAX,
            dst_y: u16::MAX,
            width: u16::MAX,
            height: u16::MAX,
            surface_id: 0,
            flags: BlitFlags::NONE,
        },
    ];

    for op in bad_blits {
        assert!(
            comp.apply_blit(op.into()).is_err(),
            "out-of-bounds blit must fail: {op:?}"
        );
    }

    let bad_hdr = DamageTileHeader {
        x: 96,
        y: 96,
        width: 64,
        height: 64,
        encoding: TileEncoding::YCoCgRLossless,
        flags: TileFlags::NONE,
        payload_len: 16,
    };
    assert!(comp.apply_damage_tile(bad_hdr, &[0u8; 16]).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_bytes_never_panic_fast_lz_or_tile_decoder(
        payload in prop::collection::vec(any::<u8>(), 0..512),
        enc_idx in 0u8..=4u8,
        expected_len in 0usize..4096usize,
    ) {
        let mut out = Vec::new();
        let _ = fast_lz_decompress(&payload, expected_len, &mut out);
        prop_assert!(out.len() <= expected_len);

        let encoding = match enc_idx {
            0 => TileEncoding::RawPixels,
            1 => TileEncoding::SolidFill,
            2 => TileEncoding::YCoCgRLossless,
            3 => TileEncoding::YCoCgRPaletteRle,
            _ => TileEncoding::HistoryRef,
        };
        let hdr = DamageTileHeader {
            x: 0,
            y: 0,
            width: 32,
            height: 32,
            encoding,
            flags: TileFlags::NONE,
            payload_len: u16::try_from(payload.len()).unwrap_or(u16::MAX),
        };
        let mut fb = vec![0u8; 64 * 64 * 4];
        let mut scratch = TileCodecScratch::default();
        let codec = TileCodec::default();
        let _ = codec.decode_tile_into(hdr, &payload, &mut fb, 64, 64, 64 * 4, PixelFormat::Rgba8, &mut scratch);
    }
}
