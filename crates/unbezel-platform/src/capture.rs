//! Platform-neutral PNG encoding and fast bilinear downscaling for remote screen captures.

use std::io::Cursor;

use png::{BitDepth, ColorType, Compression, Decoder, Encoder, Transformations};

use crate::error::PlatformError;

/// Encodes tightly packed 8-bit RGBA pixels into a fast-compressed PNG byte buffer.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, PlatformError> {
    if width == 0 || height == 0 {
        return Err(PlatformError::Os("cannot encode empty screenshot".to_owned()));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| PlatformError::Os("screenshot dimensions overflow".to_owned()))?;
    if rgba.len() < expected {
        return Err(PlatformError::Os(format!(
            "screenshot RGBA buffer too small: got {}, expected {expected}",
            rgba.len()
        )));
    }

    let mut out = Vec::with_capacity((expected / 8).max(4096));
    {
        let mut encoder = Encoder::new(&mut out, width, height);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        encoder.set_compression(Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| PlatformError::Os(format!("png header write failed: {e}")))?;
        writer
            .write_image_data(&rgba[..expected])
            .map_err(|e| PlatformError::Os(format!("png pixel write failed: {e}")))?;
    }
    Ok(out)
}

/// Resizes an 8-bit RGBA image using bilinear sampling.
pub fn resize_rgba_bilinear(
    src_w: u32,
    src_h: u32,
    rgba: &[u8],
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let dst_w_us = dst_w.max(1) as usize;
    let dst_h_us = dst_h.max(1) as usize;
    let src_w_us = src_w.max(1) as usize;
    let src_h_us = src_h.max(1) as usize;

    let mut out = vec![0u8; dst_w_us * dst_h_us * 4];
    let x_scale = src_w_us as f32 / dst_w_us as f32;
    let y_scale = src_h_us as f32 / dst_h_us as f32;

    for dy in 0..dst_h_us {
        let sy = ((dy as f32 + 0.5) * y_scale - 0.5).clamp(0.0, (src_h_us - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_h_us - 1);
        let fy = sy - y0 as f32;

        for dx in 0..dst_w_us {
            let sx = ((dx as f32 + 0.5) * x_scale - 0.5).clamp(0.0, (src_w_us - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(src_w_us - 1);
            let fx = sx - x0 as f32;

            let i00 = (y0 * src_w_us + x0) * 4;
            let i10 = (y0 * src_w_us + x1) * 4;
            let i01 = (y1 * src_w_us + x0) * 4;
            let i11 = (y1 * src_w_us + x1) * 4;
            let dst_idx = (dy * dst_w_us + dx) * 4;

            for c in 0..4 {
                let top = f32::from(rgba[i00 + c]) * (1.0 - fx) + f32::from(rgba[i10 + c]) * fx;
                let bot = f32::from(rgba[i01 + c]) * (1.0 - fx) + f32::from(rgba[i11 + c]) * fx;
                let val = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
                out[dst_idx + c] = val;
            }
        }
    }
    out
}

/// Decodes a PNG image, reads its dimensions, and optionally downscales it so `width <= max_width`.
pub fn process_png_bytes(
    raw_png: &[u8],
    max_width: Option<u32>,
) -> Result<(u32, u32, Vec<u8>), PlatformError> {
    let mut decoder = Decoder::new(Cursor::new(raw_png));
    decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| PlatformError::Os(format!("png decode info failed: {e}")))?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;

    let needs_resize = max_width.is_some_and(|mw| mw > 0 && width > mw);
    if !needs_resize {
        return Ok((width, height, raw_png.to_vec()));
    }

    let mut buf = vec![0u8; reader.output_buffer_size()];
    let out_info = reader
        .next_frame(&mut buf)
        .map_err(|e| PlatformError::Os(format!("png frame decode failed: {e}")))?;
    let frame = &buf[..out_info.buffer_size()];
    let rgba = to_rgba(frame, out_info.color_type, width, height)?;

    let target_w = max_width.unwrap_or(width).max(1);
    let target_h = ((u64::from(height) * u64::from(target_w)) / u64::from(width.max(1)))
        .max(1) as u32;
    let resized = resize_rgba_bilinear(width, height, &rgba, target_w, target_h);
    let encoded = encode_rgba_png(target_w, target_h, &resized)?;
    Ok((target_w, target_h, encoded))
}

fn to_rgba(
    src: &[u8],
    color_type: ColorType,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, PlatformError> {
    let pixels = (width as usize) * (height as usize);
    match color_type {
        ColorType::Rgba => Ok(src.to_vec()),
        ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixels * 4);
            for &[r, g, b] in src.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            Ok(out)
        }
        ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixels * 4);
            for &g in src {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            Ok(out)
        }
        ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixels * 4);
            for &[g, a] in src.as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            Ok(out)
        }
        ColorType::Indexed => Err(PlatformError::Os(
            "unexpected indexed PNG after EXPAND transformation".to_owned(),
        )),
    }
}

/// Generates a deterministic gradient PNG for [`crate::MockPlatform`] tests.
pub fn generate_synthetic_png(width: u32, height: u32) -> Result<Vec<u8>, PlatformError> {
    let w = width.max(1);
    let h = height.max(1);
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for y in 0..h {
        let g = ((y * 255) / h.max(1)) as u8;
        for x in 0..w {
            let r = ((x * 255) / w.max(1)) as u8;
            rgba.extend_from_slice(&[r, g, 160, 255]);
        }
    }
    encode_rgba_png(w, h, &rgba)
}
