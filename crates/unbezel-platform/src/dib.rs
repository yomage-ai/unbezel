//! Pure-Rust Windows `CF_DIB` / `CF_DIBV5` clipboard bitmap decoder & PNG encoder.
//!
//! Windows screenshot tools (`WeChat`, Feishu/Lark, QQ, Snipping Tool, browsers) frequently place
//! `CF_DIB` / `CF_DIBV5` on the Win32 clipboard without registering a custom `"PNG"` format.
//! Keeping the decoder platform-independent allows full unit testing on macOS and Linux CI.

use crate::error::PlatformError;

const BITMAPINFOHEADER_SIZE: usize = 40;
const BITMAPV4HEADER_MIN_SIZE: usize = 108;
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const MAX_DIB_DIMENSION: u32 = 16_384;
const MAX_DIB_RGBA_BYTES: usize = 128 * 1024 * 1024;

/// Decodes a Windows `CF_DIB` or `CF_DIBV5` memory block into a standard RGBA PNG byte buffer.
pub fn dib_to_png(raw: &[u8]) -> Result<Vec<u8>, PlatformError> {
    if raw.len() < BITMAPINFOHEADER_SIZE {
        return Err(PlatformError::Clipboard(
            "Windows DIB clipboard buffer too short".to_owned(),
        ));
    }

    let header_size = read_u32_le(raw, 0) as usize;
    if header_size < BITMAPINFOHEADER_SIZE || header_size > raw.len() {
        return Err(PlatformError::Clipboard(format!(
            "invalid Windows DIB header size {header_size}"
        )));
    }

    let width_i32 = read_i32_le(raw, 4);
    let height_i32 = read_i32_le(raw, 8);
    let planes = read_u16_le(raw, 12);
    let bpp = read_u16_le(raw, 14);
    let compression = read_u32_le(raw, 16);
    let clr_used = read_u32_le(raw, 32) as usize;

    if planes != 1 || width_i32 <= 0 || height_i32 == 0 {
        return Err(PlatformError::Clipboard(format!(
            "unsupported Windows DIB geometry {width_i32}x{height_i32} planes={planes}"
        )));
    }

    let width = width_i32.unsigned_abs();
    let height = height_i32.unsigned_abs();
    let top_down = height_i32 < 0;
    if width > MAX_DIB_DIMENSION || height > MAX_DIB_DIMENSION {
        return Err(PlatformError::Clipboard(format!(
            "Windows DIB dimensions {width}x{height} exceed limit"
        )));
    }

    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| PlatformError::Clipboard("Windows DIB size overflow".to_owned()))?;
    if rgba_len > MAX_DIB_RGBA_BYTES {
        return Err(PlatformError::Clipboard(format!(
            "Windows DIB pixel buffer {rgba_len} bytes exceeds limit"
        )));
    }

    let (pixel_offset, masks) = resolve_dib_layout(raw, header_size, bpp, compression, clr_used)?;
    let bytes_per_pixel = usize::from(bpp / 8);
    let row_unpadded = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| PlatformError::Clipboard("Windows DIB stride overflow".to_owned()))?;
    let row_stride = (row_unpadded + 3) & !3;
    let needed_pixels = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| PlatformError::Clipboard("Windows DIB image size overflow".to_owned()))?;
    let end = pixel_offset
        .checked_add(needed_pixels)
        .ok_or_else(|| PlatformError::Clipboard("Windows DIB pixel offset overflow".to_owned()))?;
    if end > raw.len() {
        return Err(PlatformError::Clipboard(format!(
            "truncated Windows DIB pixel data: need {end} bytes, got {}",
            raw.len()
        )));
    }

    let pixels = &raw[pixel_offset..end];
    let mut rgba = vec![0u8; rgba_len];
    let mut any_nonzero_alpha = false;

    for dst_y in 0..height as usize {
        let src_y = if top_down {
            dst_y
        } else {
            (height as usize - 1) - dst_y
        };
        let src_row = &pixels[src_y * row_stride..src_y * row_stride + row_unpadded];
        let dst_row = &mut rgba[dst_y * (width as usize) * 4..(dst_y + 1) * (width as usize) * 4];
        if decode_dib_row(src_row, dst_row, bpp, masks)? {
            any_nonzero_alpha = true;
        }
    }

    // Windows GDI screenshots and chat tools often leave the 4th byte of 32-bit DIBs as 0x00
    // (BGRX). Promote all-zero alpha to opaque 0xFF ONLY when no explicit alpha bitmask was
    // declared, so deliberately transparent DIBV5 images preserve `alpha == 0`.
    let has_explicit_alpha_mask = masks.is_some_and(|[_, _, _, a]| a != 0);
    if !has_explicit_alpha_mask && !any_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    encode_rgba_png(width, height, &rgba)
}

/// Returns `true` when `bytes` starts with a valid PNG signature and decodable IHDR header.
#[must_use]
pub fn is_valid_png(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return false;
    }
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder
        .read_info()
        .is_ok_and(|reader| reader.info().width > 0 && reader.info().height > 0)
}

/// Selects the first usable Windows clipboard image representation in `PNG -> CF_DIBV5 -> CF_DIB`
/// order, validating the PNG header before committing so malformed registered PNG data falls back
/// cleanly to DIBV5/DIB.
#[must_use]
pub fn select_best_win_image_png(
    png_bytes: Option<&[u8]>,
    dibv5_bytes: Option<&[u8]>,
    dib_bytes: Option<&[u8]>,
) -> Option<Vec<u8>> {
    if let Some(raw) = png_bytes
        && is_valid_png(raw)
    {
        return Some(raw.to_vec());
    }
    if let Some(raw) = dibv5_bytes
        && let Ok(encoded) = dib_to_png(raw)
        && !encoded.is_empty()
    {
        return Some(encoded);
    }
    if let Some(raw) = dib_bytes
        && let Ok(encoded) = dib_to_png(raw)
        && !encoded.is_empty()
    {
        return Some(encoded);
    }
    None
}

fn decode_dib_row(
    src_row: &[u8],
    dst_row: &mut [u8],
    bpp: u16,
    masks: Option<[u32; 4]>,
) -> Result<bool, PlatformError> {
    let mut any_nonzero_alpha = false;
    match bpp {
        24 => {
            for (src_px, dst_px) in src_row
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = 255;
            }
            any_nonzero_alpha = true;
        }
        32 => {
            if let Some([r_mask, g_mask, b_mask, a_mask]) = masks {
                let r_shift = mask_shift(r_mask);
                let g_shift = mask_shift(g_mask);
                let b_shift = mask_shift(b_mask);
                let a_shift = mask_shift(a_mask);
                for (src_px, dst_px) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    let word = u32::from_le_bytes(*src_px);
                    dst_px[0] = extract_channel(word, r_mask, r_shift);
                    dst_px[1] = extract_channel(word, g_mask, g_shift);
                    dst_px[2] = extract_channel(word, b_mask, b_shift);
                    let alpha = if a_mask == 0 {
                        255
                    } else {
                        extract_channel(word, a_mask, a_shift)
                    };
                    if alpha != 0 {
                        any_nonzero_alpha = true;
                    }
                    dst_px[3] = alpha;
                }
            } else {
                for (src_px, dst_px) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = src_px[3];
                    if src_px[3] != 0 {
                        any_nonzero_alpha = true;
                    }
                }
            }
        }
        _ => {
            return Err(PlatformError::Clipboard(format!(
                "unsupported Windows DIB bit depth {bpp}"
            )));
        }
    }
    Ok(any_nonzero_alpha)
}

fn resolve_dib_layout(
    raw: &[u8],
    header_size: usize,
    bpp: u16,
    compression: u32,
    clr_used: usize,
) -> Result<(usize, Option<[u32; 4]>), PlatformError> {
    if !matches!(bpp, 24 | 32) {
        return Err(PlatformError::Clipboard(format!(
            "unsupported Windows DIB bit depth {bpp}"
        )));
    }
    let palette_bytes = clr_used
        .checked_mul(4)
        .ok_or_else(|| PlatformError::Clipboard("Windows DIB palette overflow".to_owned()))?;

    match compression {
        BI_RGB => {
            let offset = header_size.checked_add(palette_bytes).ok_or_else(|| {
                PlatformError::Clipboard("Windows DIB offset overflow".to_owned())
            })?;
            Ok((offset, None))
        }
        BI_BITFIELDS if bpp == 32 => {
            let (masks, extra_mask_bytes) = if header_size >= BITMAPV4HEADER_MIN_SIZE {
                // BITMAPV4HEADER / BITMAPV5HEADER embed RGBA masks directly at bytes 40..56.
                let r = read_u32_le(raw, 40);
                let g = read_u32_le(raw, 44);
                let b = read_u32_le(raw, 48);
                let a = read_u32_le(raw, 52);
                ([r, g, b, a], 0usize)
            } else {
                // Classic BITMAPINFOHEADER + BI_BITFIELDS appends 3 DWORD RGB masks after header.
                let mask_end = header_size.checked_add(12).ok_or_else(|| {
                    PlatformError::Clipboard("Windows DIB mask offset overflow".to_owned())
                })?;
                if mask_end > raw.len() {
                    return Err(PlatformError::Clipboard(
                        "truncated Windows DIB bitfield masks".to_owned(),
                    ));
                }
                let r = read_u32_le(raw, header_size);
                let g = read_u32_le(raw, header_size + 4);
                let b = read_u32_le(raw, header_size + 8);
                ([r, g, b, 0], 12usize)
            };
            if masks[0] == 0 || masks[1] == 0 || masks[2] == 0 {
                return Err(PlatformError::Clipboard(
                    "Windows DIB bitfield masks contain zero channel".to_owned(),
                ));
            }
            let offset = header_size
                .checked_add(extra_mask_bytes)
                .and_then(|o| o.checked_add(palette_bytes))
                .ok_or_else(|| {
                    PlatformError::Clipboard("Windows DIB offset overflow".to_owned())
                })?;
            Ok((offset, Some(masks)))
        }
        other => Err(PlatformError::Clipboard(format!(
            "unsupported Windows DIB compression {other} for {bpp}bpp"
        ))),
    }
}

fn mask_shift(mask: u32) -> u32 {
    if mask == 0 { 0 } else { mask.trailing_zeros() }
}

fn extract_channel(word: u32, mask: u32, shift: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let val = (word & mask) >> shift;
    let max_val = mask >> shift;
    if max_val == 255 {
        val as u8
    } else if max_val == 0 {
        0
    } else {
        ((u64::from(val) * 255 + u64::from(max_val) / 2) / u64::from(max_val)) as u8
    }
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, PlatformError> {
    let mut out = Vec::with_capacity((rgba.len() / 2).max(256));
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| PlatformError::Clipboard(format!("PNG header encode failed: {e}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| PlatformError::Clipboard(format!("PNG pixel encode failed: {e}")))?;
    }
    Ok(out)
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn read_i32_le(buf: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_png_rgba(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().expect("valid png header");
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).expect("decode png frame");
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    fn build_header(size: u32, width: i32, height: i32, bpp: u16, compression: u32) -> Vec<u8> {
        let mut out = vec![0u8; size as usize];
        out[0..4].copy_from_slice(&size.to_le_bytes());
        out[4..8].copy_from_slice(&width.to_le_bytes());
        out[8..12].copy_from_slice(&height.to_le_bytes());
        out[12..14].copy_from_slice(&1u16.to_le_bytes());
        out[14..16].copy_from_slice(&bpp.to_le_bytes());
        out[16..20].copy_from_slice(&compression.to_le_bytes());
        out
    }

    #[test]
    fn decodes_24bit_bottom_up_dib_with_row_padding() {
        // 1x2 image: top pixel red (255,0,0), bottom pixel blue (0,0,255).
        // Bottom-up DIB stores bottom row first, each 3-byte row padded to 4 bytes.
        let mut dib = build_header(40, 1, 2, 24, BI_RGB);
        dib.extend_from_slice(&[255, 0, 0, 0]); // bottom row: BGR = (255,0,0) -> RGB (0,0,255)
        dib.extend_from_slice(&[0, 0, 255, 0]); // top row:    BGR = (0,0,255) -> RGB (255,0,0)

        let png = dib_to_png(&dib).expect("24-bit dib to png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let (w, h, rgba) = decode_png_rgba(&png);
        assert_eq!((w, h), (1, 2));
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn decodes_32bit_top_down_bgrx_and_promotes_zero_alpha_to_opaque() {
        let mut dib = build_header(40, 2, -1, 32, BI_RGB);
        // BGRX with alpha=0 (typical Windows GDI / WeChat screenshot DIB)
        dib.extend_from_slice(&[0x33, 0x22, 0x11, 0x00, 0xCC, 0xBB, 0xAA, 0x00]);

        let png = dib_to_png(&dib).expect("32-bit bgrx dib to png");
        let (w, h, rgba) = decode_png_rgba(&png);
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![0x11, 0x22, 0x33, 255, 0xAA, 0xBB, 0xCC, 255]);
    }

    #[test]
    fn decodes_dibv5_bi_bitfields_preserving_explicit_alpha() {
        let mut dib = build_header(124, 1, -1, 32, BI_BITFIELDS);
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        dib[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
        let pixel: u32 = 0x80_12_34_56;
        dib.extend_from_slice(&pixel.to_le_bytes());

        let png = dib_to_png(&dib).expect("dibv5 bitfields to png");
        let (w, h, rgba) = decode_png_rgba(&png);
        assert_eq!((w, h), (1, 1));
        assert_eq!(rgba, vec![0x12, 0x34, 0x56, 0x80]);
    }

    #[test]
    fn rejects_truncated_or_malformed_dib() {
        assert!(dib_to_png(&[0u8; 10]).is_err());
        let bad_dims = build_header(40, 20_000, 20_000, 32, BI_RGB);
        assert!(dib_to_png(&bad_dims).is_err());
        let truncated = build_header(40, 4, 4, 32, BI_RGB);
        assert!(dib_to_png(&truncated).is_err());
    }

    #[test]
    fn preserves_fully_transparent_dibv5_with_explicit_alpha_mask() {
        let mut dib = build_header(124, 2, -1, 32, BI_BITFIELDS);
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        dib[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // explicit A mask
        dib.extend_from_slice(&0x0010_2030u32.to_le_bytes());
        dib.extend_from_slice(&0x0040_5060u32.to_le_bytes());

        let png = dib_to_png(&dib).expect("transparent dibv5 -> png");
        let (w, h, rgba) = decode_png_rgba(&png);
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![0x10, 0x20, 0x30, 0x00, 0x40, 0x50, 0x60, 0x00]);
    }

    #[test]
    fn malformed_nonempty_png_falls_back_to_valid_dib() {
        let mut dib = build_header(40, 1, -1, 24, BI_RGB);
        dib.extend_from_slice(&[0x11, 0x22, 0x33, 0x00]); // BGR + pad

        let bad_png = b"not-a-valid-png-payload";
        let chosen = select_best_win_image_png(Some(bad_png), None, Some(&dib))
            .expect("must fall back to valid DIB");
        let (w, h, rgba) = decode_png_rgba(&chosen);
        assert_eq!((w, h), (1, 1));
        assert_eq!(rgba, vec![0x33, 0x22, 0x11, 0xFF]);
    }
}
