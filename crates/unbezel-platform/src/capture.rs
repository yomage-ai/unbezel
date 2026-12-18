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

const FIXED_WEIGHT_SHIFT: u32 = 15;
const FIXED_WEIGHT_SCALE: u32 = 1 << FIXED_WEIGHT_SHIFT;
const FIXED_WEIGHT_HALF: u32 = FIXED_WEIGHT_SCALE / 2;

#[derive(Clone, Copy)]
struct AxisSample {
    i0: usize,
    i1: usize,
    w0: u16,
    w1: u16,
}

fn build_axis_samples(src_len: usize, dst_len: usize) -> Vec<AxisSample> {
    let scale = src_len as f32 / dst_len as f32;
    let max_idx = (src_len - 1) as f32;
    let mut samples = Vec::with_capacity(dst_len);
    for d in 0..dst_len {
        let s = ((d as f32 + 0.5) * scale - 0.5).clamp(0.0, max_idx);
        let i0 = s.floor() as usize;
        let i1 = (i0 + 1).min(src_len - 1);
        let frac = s - i0 as f32;
        let w1 = (frac * FIXED_WEIGHT_SCALE as f32).round() as u16;
        let w0 = (FIXED_WEIGHT_SCALE as u16).saturating_sub(w1);
        samples.push(AxisSample { i0, i1, w0, w1 });
    }
    samples
}

#[inline]
fn blend_pair_rgba(p0: [u8; 4], p1: [u8; 4], w0: u32, w1: u32) -> [u8; 4] {
    [
        ((u32::from(p0[0]) * w0 + u32::from(p1[0]) * w1 + FIXED_WEIGHT_HALF) >> FIXED_WEIGHT_SHIFT)
            as u8,
        ((u32::from(p0[1]) * w0 + u32::from(p1[1]) * w1 + FIXED_WEIGHT_HALF) >> FIXED_WEIGHT_SHIFT)
            as u8,
        ((u32::from(p0[2]) * w0 + u32::from(p1[2]) * w1 + FIXED_WEIGHT_HALF) >> FIXED_WEIGHT_SHIFT)
            as u8,
        ((u32::from(p0[3]) * w0 + u32::from(p1[3]) * w1 + FIXED_WEIGHT_HALF) >> FIXED_WEIGHT_SHIFT)
            as u8,
    ]
}

#[inline]
fn blend_quad_rgba(
    p00: [u8; 4],
    p10: [u8; 4],
    p01: [u8; 4],
    p11: [u8; 4],
    wx1: u32,
    wy1: u32,
) -> [u8; 4] {
    let w11 = (wx1 * wy1 + FIXED_WEIGHT_HALF) >> FIXED_WEIGHT_SHIFT;
    let w10 = wx1 - w11;
    let w01 = wy1 - w11;
    let w00 = FIXED_WEIGHT_SCALE - wx1 - w01;
    [
        ((u32::from(p00[0]) * w00
            + u32::from(p10[0]) * w10
            + u32::from(p01[0]) * w01
            + u32::from(p11[0]) * w11
            + FIXED_WEIGHT_HALF)
            >> FIXED_WEIGHT_SHIFT) as u8,
        ((u32::from(p00[1]) * w00
            + u32::from(p10[1]) * w10
            + u32::from(p01[1]) * w01
            + u32::from(p11[1]) * w11
            + FIXED_WEIGHT_HALF)
            >> FIXED_WEIGHT_SHIFT) as u8,
        ((u32::from(p00[2]) * w00
            + u32::from(p10[2]) * w10
            + u32::from(p01[2]) * w01
            + u32::from(p11[2]) * w11
            + FIXED_WEIGHT_HALF)
            >> FIXED_WEIGHT_SHIFT) as u8,
        ((u32::from(p00[3]) * w00
            + u32::from(p10[3]) * w10
            + u32::from(p01[3]) * w01
            + u32::from(p11[3]) * w11
            + FIXED_WEIGHT_HALF)
            >> FIXED_WEIGHT_SHIFT) as u8,
    ]
}

/// Resizes an 8-bit RGBA image using precomputed 16-bit fixed-point bilinear sampling.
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

    let expected_src_bytes = src_w_us * src_h_us * 4;
    if src_w_us == dst_w_us && src_h_us == dst_h_us && rgba.len() >= expected_src_bytes {
        return rgba[..expected_src_bytes].to_vec();
    }

    let x_samples = build_axis_samples(src_w_us, dst_w_us);
    let y_samples = build_axis_samples(src_h_us, dst_h_us);
    let x_exact = x_samples.iter().all(|s| s.w1 == 0);

    let src_pixels = rgba.as_chunks::<4>().0;
    let mut out = vec![0u8; dst_w_us * dst_h_us * 4];
    let (dst_pixels, _) = out.as_chunks_mut::<4>();

    for (dst_row, &ys) in dst_pixels.chunks_exact_mut(dst_w_us).zip(&y_samples) {
        let row0 = &src_pixels[ys.i0 * src_w_us..(ys.i0 + 1) * src_w_us];
        if ys.w1 == 0 {
            if x_exact {
                for (dst, &xs) in dst_row.iter_mut().zip(&x_samples) {
                    *dst = row0[xs.i0];
                }
            } else {
                for (dst, &xs) in dst_row.iter_mut().zip(&x_samples) {
                    *dst = blend_pair_rgba(
                        row0[xs.i0],
                        row0[xs.i1],
                        u32::from(xs.w0),
                        u32::from(xs.w1),
                    );
                }
            }
            continue;
        }

        let row1 = &src_pixels[ys.i1 * src_w_us..(ys.i1 + 1) * src_w_us];
        let wy0 = u32::from(ys.w0);
        let wy1 = u32::from(ys.w1);

        if x_exact {
            for (dst, &xs) in dst_row.iter_mut().zip(&x_samples) {
                *dst = blend_pair_rgba(row0[xs.i0], row1[xs.i0], wy0, wy1);
            }
            continue;
        }

        for (dst, &xs) in dst_row.iter_mut().zip(&x_samples) {
            *dst = blend_quad_rgba(
                row0[xs.i0],
                row0[xs.i1],
                row1[xs.i0],
                row1[xs.i1],
                u32::from(xs.w1),
                wy1,
            );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn resize_rgba_bilinear_f32_ref(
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
                    let top =
                        f32::from(rgba[i00 + c]) * (1.0 - fx) + f32::from(rgba[i10 + c]) * fx;
                    let bot =
                        f32::from(rgba[i01 + c]) * (1.0 - fx) + f32::from(rgba[i11 + c]) * fx;
                    out[dst_idx + c] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        out
    }

    fn synthetic_pattern(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for py in 0..height {
            for px in 0..width {
                let red = ((px.wrapping_mul(37) ^ py.wrapping_mul(17)) & 0xFF) as u8;
                let green = ((px.wrapping_mul(13).wrapping_add(py.wrapping_mul(29))) & 0xFF) as u8;
                let blue = ((py.wrapping_mul(255)) / height.max(1)) as u8;
                let alpha = if (px + py) % 5 == 0 { 128 } else { 255 };
                rgba.extend_from_slice(&[red, green, blue, alpha]);
            }
        }
        rgba
    }

    #[test]
    fn resize_rgba_bilinear_matches_f32_reference_across_scales() {
        let cases = [
            (300, 180, 100, 60), // exact 3:1 downscale (same ratio as 4K -> 720p)
            (128, 96, 64, 48),   // exact 2:1 downscale (fx=0.5, fy=0.5)
            (137, 89, 47, 31),   // arbitrary fractional downscale
            (13, 11, 37, 29),    // arbitrary upscaling
            (32, 24, 32, 24),    // 1:1 identity
            (1, 1, 1, 1),        // 1x1 edge case
            (9, 7, 1, 1),        // collapse to 1x1
        ];

        for (sw, sh, dw, dh) in cases {
            let src = synthetic_pattern(sw, sh);
            let fast = resize_rgba_bilinear(sw, sh, &src, dw, dh);
            let expected = resize_rgba_bilinear_f32_ref(sw, sh, &src, dw, dh);
            assert_eq!(fast.len(), expected.len());
            for (idx, (&a, &b)) in fast.iter().zip(&expected).enumerate() {
                let diff = a.abs_diff(b);
                assert!(
                    diff <= 1,
                    "mismatch for {sw}x{sh}->{dw}x{dh} at byte {idx}: fast={a} ref={b}"
                );
            }
        }
    }

    #[test]
    fn blend_quad_weights_never_underflow_and_preserve_constants() {
        let constant = [0, 127, 255, 42];
        let edge_weights = [
            0,
            1,
            2,
            16_383,
            16_384,
            16_385,
            32_766,
            32_767,
            FIXED_WEIGHT_SCALE,
        ];
        for &wx1 in &edge_weights {
            for &wy1 in &edge_weights {
                assert_eq!(
                    blend_quad_rgba(constant, constant, constant, constant, wx1, wy1),
                    constant
                );
            }
        }
        // Exhaustive stride check over the entire 15-bit weight space.
        for wx1 in (0..=FIXED_WEIGHT_SCALE).step_by(257) {
            for wy1 in (0..=FIXED_WEIGHT_SCALE).step_by(257) {
                assert_eq!(
                    blend_quad_rgba(constant, constant, constant, constant, wx1, wy1),
                    constant
                );
            }
        }
    }
}
