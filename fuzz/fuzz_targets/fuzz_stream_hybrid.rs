#![no_main]

use libfuzzer_sys::fuzz_target;
use unbezel_stream_hybrid::{
    codec::{DamageTileHeader, TileCodec, TileCodecScratch, fast_lz_decompress},
    compositor::Compositor,
    tile::PixelFormat,
};
use unbezel_stream_proto::{TileEncoding, TileFlags, decode_blit_op};

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }

    let mut lz_out = Vec::new();
    let expected = usize::from(data[0]) * 16;
    let _ = fast_lz_decompress(&data[1..], expected, &mut lz_out);

    let enc = match data[0] % 5 {
        0 => TileEncoding::RawPixels,
        1 => TileEncoding::SolidFill,
        2 => TileEncoding::YCoCgRLossless,
        3 => TileEncoding::YCoCgRPaletteRle,
        _ => TileEncoding::HistoryRef,
    };
    let payload = &data[1..];
    let hdr = DamageTileHeader {
        x: 0,
        y: 0,
        width: 32,
        height: 32,
        encoding: enc,
        flags: TileFlags::NONE,
        payload_len: u16::try_from(payload.len()).unwrap_or(u16::MAX),
    };
    let mut fb = vec![0u8; 64 * 64 * 4];
    let mut scratch = TileCodecScratch::default();
    let codec = TileCodec::default();
    let _ = codec.decode_tile_into(
        hdr,
        payload,
        &mut fb,
        64,
        64,
        64 * 4,
        PixelFormat::Rgba8,
        &mut scratch,
    );

    if let Ok(op) = decode_blit_op(data)
        && let Ok(mut comp) = Compositor::new(64, 64, PixelFormat::Rgba8)
    {
        let _ = comp.apply_blit(op.into());
    }
});
