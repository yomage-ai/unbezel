//! Cross-platform deterministic zero-permission capture and codec backend for CI and tests.
//!
//! Generates realistic 1080p/4K-capable desktop frames combining:
//! - A dark-mode IDE pane with crisp bitmap code text that scrolls vertically (emitting exact
//!   [`MoveRect`] + exposed-strip [`DirtyRect`] hints),
//! - A smooth animated color-block / gradient motion viewport (emitting tight [`DirtyRect`]s),
//! - High-contrast calibration color bars so hardware codec PSNR and color fidelity can be verified.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::error::{HwError, HwResult};
use crate::traits::{
    AudioCaptureSource, AudioRenderSink, CursorCaptureSource, HardwareVideoDecoder,
    HardwareVideoEncoder, VideoCaptureSource,
};
use crate::types::{
    AudioChunkMeta, BitstreamFormat, CaptureConfig, CapturedFrame, CpuFrameSurface,
    CursorCaptureConfig, CursorSnapshot, DecodeConfig, DecodedFrame, DirtyRect, EncodeConfig,
    EncodedSlice, MoveRect, ParameterSets, PixelFormat, VideoCodec, monotonic_now_us,
};

const SYNTH_MAGIC: [u8; 4] = *b"UZSY";
const SYNTH_HEADER_LEN: usize = 28;
const SYNTH_LTR_SLOTS: usize = 8;
const SYNTH_FLAG_KEYFRAME: u8 = 0x01;
const SYNTH_FLAG_MARK_LTR: u8 = 0x02;
const SYNTH_DELTA_NONE: u8 = 0x00;
const SYNTH_DELTA_PREV: u8 = 0x01;
const SYNTH_DELTA_LTR_MASK: u8 = 0x80;
const RLE_LITERAL_FLAG: u8 = 0x00;
const RLE_RUN_FLAG: u8 = 0x80;

/// Minimal 5x7 uppercase/symbol bitmap glyph patterns for deterministic IDE text rendering.
const GLYPH_WIDTH: usize = 5;
const GLYPH_HEIGHT: usize = 7;

fn glyph_rows(ch: u8) -> [u8; GLYPH_HEIGHT] {
    match ch.to_ascii_uppercase() {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x0E, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        _ => [0x00; GLYPH_HEIGHT],
    }
}

const CODE_SNIPPETS: [&str; 8] = [
    "FN ENCODE_SLICE(FRAME: U64) -> RESULT",
    "LET SURFACE = IOSURFACE_LOCK(HANDLE);",
    "VT_SESSION.SET_BITRATE(18_000_000);",
    "IF DIRTY_RECT.AREA() == 0 { RETURN }",
    "FEC_ENCODE_CAUCHY(DATA_K, PARITY_M);",
    "BLIT_SCROLL(SRC_Y, DST_Y, HEIGHT);",
    "USP_NONCE_BUILD(SALT, FRAME_ID, SEQ);",
    "METAL_PRESENT(SWAPCHAIN, VSYNC_TS);",
];

/// Deterministic zero-permission desktop capture source for CI and hardware encoder tests.
pub struct SyntheticCaptureSource {
    width: u32,
    height: u32,
    fps: u32,
    running: bool,
    frame_index: u64,
    framebuffer: Vec<u8>,
    prev_box: Option<DirtyRect>,
    exercise_transitions: bool,
    input_marker: Option<fn() -> u8>,
    grid_phase: Option<u8>,
}

impl fmt::Debug for SyntheticCaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyntheticCaptureSource")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("running", &self.running)
            .field("frame_index", &self.frame_index)
            .finish_non_exhaustive()
    }
}

impl SyntheticCaptureSource {
    /// Creates a new deterministic synthetic capture source from a [`CaptureConfig`].
    pub fn new(config: &CaptureConfig) -> HwResult<Self> {
        config.validate()?;
        let width = config.width.unwrap_or(1920);
        let height = config.height.unwrap_or(1080);
        if width < 64 || height < 64 {
            return Err(HwError::InvalidConfig(format!(
                "synthetic capture dimensions must be >= 64x64, got {width}x{height}"
            )));
        }
        let byte_len = PixelFormat::bgra_byte_len(width, height)?;
        Ok(Self {
            width,
            height,
            fps: config.fps,
            running: false,
            frame_index: 0,
            framebuffer: vec![0u8; byte_len],
            prev_box: None,
            exercise_transitions: false,
            input_marker: None,
            grid_phase: None,
        })
    }

    /// Convenience constructor for a specific resolution and frame rate.
    pub fn with_resolution(width: u32, height: u32, fps: u32) -> HwResult<Self> {
        Self::new(&CaptureConfig {
            width: Some(width),
            height: Some(height),
            fps,
            ..CaptureConfig::default()
        })
    }

    fn fill_rect(&mut self, rect: DirtyRect, bgra: [u8; 4]) {
        let Some(r) = rect.clamp_to(self.width, self.height) else {
            return;
        };
        let stride = (self.width as usize) * 4;
        for y in r.y..(r.y + r.height) {
            let row_start = (y as usize) * stride + (r.x as usize) * 4;
            let row_end = row_start + (r.width as usize) * 4;
            let (pixels, _) = self.framebuffer[row_start..row_end].as_chunks_mut::<4>();
            for px in pixels {
                *px = bgra;
            }
        }
    }

    fn draw_text_line(&mut self, x: u32, y: u32, text: &str, scale: u32, bgra: [u8; 4]) {
        let stride = (self.width as usize) * 4;
        let advance = ((GLYPH_WIDTH as u32) + 1) * scale;
        for (idx, &ch) in text.as_bytes().iter().enumerate() {
            let gx = x.saturating_add((idx as u32).saturating_mul(advance));
            if gx.saturating_add((GLYPH_WIDTH as u32) * scale) >= self.width {
                break;
            }
            let rows = glyph_rows(ch);
            for (ry, &bits) in rows.iter().enumerate() {
                for rx in 0..GLYPH_WIDTH {
                    if (bits & (1 << (GLYPH_WIDTH - 1 - rx))) == 0 {
                        continue;
                    }
                    let px_x = gx + (rx as u32) * scale;
                    let px_y = y + (ry as u32) * scale;
                    for sy in 0..scale {
                        let yy = px_y + sy;
                        if yy >= self.height {
                            continue;
                        }
                        let base = (yy as usize) * stride;
                        for sx in 0..scale {
                            let xx = px_x + sx;
                            if xx >= self.width {
                                continue;
                            }
                            let off = base + (xx as usize) * 4;
                            self.framebuffer[off..off + 4].copy_from_slice(&bgra);
                        }
                    }
                }
            }
        }
    }

    fn render_initial_scene(&mut self) {
        // Dark IDE theme background (BGRA: R=24, G=26, B=32 -> [32, 26, 24, 255]).
        let bg = [32u8, 26, 24, 255];
        let (pixels, _) = self.framebuffer.as_chunks_mut::<4>();
        for px in pixels {
            *px = bg;
        }

        // Top toolbar strip.
        let top_h = (self.height / 16).max(24);
        self.fill_rect(DirtyRect::new(0, 0, self.width, top_h), [48, 38, 34, 255]);
        self.draw_text_line(
            16,
            6,
            "UNBEZEL STREAM HW BENCHMARK",
            2,
            [235, 225, 220, 255],
        );

        // Left half: IDE code pane with deterministic syntax-highlighted lines.
        let split_x = self.width / 2;
        let line_h = 20u32;
        let mut y = top_h + 12;
        let mut line_idx = 0usize;
        while y + line_h < self.height {
            let color = match line_idx % 4 {
                0 => [240, 210, 150, 255],
                1 => [160, 225, 165, 255],
                2 => [140, 185, 245, 255],
                _ => [225, 225, 225, 255],
            };
            self.draw_text_line(
                16,
                y,
                CODE_SNIPPETS[line_idx % CODE_SNIPPETS.len()],
                2,
                color,
            );
            y += line_h;
            line_idx += 1;
        }

        // Right half: vibrant smooth gradient + calibration bars (tests codec color accuracy).
        let right_w = self.width - split_x;
        let grad_h = (self.height - top_h) * 2 / 3;
        let stride = (self.width as usize) * 4;
        for row in 0..grad_h {
            let y_abs = top_h + row;
            let base = (y_abs as usize) * stride;
            let g = ((row * 255) / grad_h.max(1)) as u8;
            for col in 0..right_w {
                let x_abs = split_x + col;
                let r = ((col * 255) / right_w.max(1)) as u8;
                let b = 255u8.saturating_sub((r / 2).saturating_add(g / 2));
                let off = base + (x_abs as usize) * 4;
                self.framebuffer[off] = b;
                self.framebuffer[off + 1] = g;
                self.framebuffer[off + 2] = r;
                self.framebuffer[off + 3] = 255;
            }
        }

        // Bottom-right calibration color bars (red, green, blue, yellow, cyan, white).
        let bar_y = top_h + grad_h;
        let bar_h = self.height - bar_y;
        let palette: [[u8; 4]; 6] = [
            [40, 40, 230, 255],   // Red
            [40, 220, 40, 255],   // Green
            [230, 60, 40, 255],   // Blue
            [40, 220, 230, 255],  // Yellow
            [230, 220, 40, 255],  // Cyan
            [235, 235, 235, 255], // White
        ];
        let bar_w = (right_w / (palette.len() as u32)).max(1);
        for (i, &color) in palette.iter().enumerate() {
            let bx = split_x + (i as u32) * bar_w;
            let bw = if i + 1 == palette.len() {
                self.width.saturating_sub(bx)
            } else {
                bar_w
            };
            self.fill_rect(DirtyRect::new(bx, bar_y, bw, bar_h), color);
        }
    }

    /// Opt-in mixed-motion fixture for cross-device verification. Existing
    /// microbenchmarks retain the same deterministic scrolling workload.
    pub fn exercise_transitions(&mut self) {
        self.exercise_transitions = true;
    }

    /// Optional virtual input echo visible in the media itself. Each bit has a
    /// complementary block, so a stale or partially drawn band is rejected.
    pub fn set_input_marker(&mut self, read: fn() -> u8) {
        self.input_marker = Some(read);
    }

    // End a mixed run with a known full redraw, one scroll and a sparse edit.
    // Keep rendering the same surface while the codec settles. The viewer checks
    // block centers independently, including regions outside the edited cell.
    fn grid(&mut self, phase: u8) -> (Vec<DirtyRect>, Vec<MoveRect>) {
        let prev = self.grid_phase.replace(phase);
        if prev == Some(phase) {
            return (Vec::new(), Vec::new());
        }
        if prev == Some(253) && phase == 254 {
            let edit = DirtyRect::new(32, 32, 32, 32);
            self.fill_rect(edit, [224, 224, 224, 255]);
            return (vec![edit], Vec::new());
        }
        let scroll = prev == Some(252) && phase == 253 && self.height > 64;
        let bottom = if scroll { 64 } else { self.height };
        let mut moves = Vec::new();
        if scroll {
            let stride = self.width as usize * 4;
            let end = self.framebuffer.len() - 32 * stride;
            self.framebuffer.copy_within(32 * stride..end, 64 * stride);
            moves.push(MoveRect::new(0, 32, 0, 64, self.width, self.height - 64));
        }
        for y in (0..bottom).step_by(32) {
            for x in (0..self.width).step_by(32) {
                let bright = (x / 32 + y / 32).is_multiple_of(2) == (phase == 252);
                let v = if bright || (phase == 254 && x == 32 && y == 32) {
                    224
                } else {
                    32
                };
                self.fill_rect(DirtyRect::new(x, y, 32, 32), [v, v, v, 255]);
            }
        }
        (vec![DirtyRect::new(0, 0, self.width, bottom)], moves)
    }

    fn mixed_motion(&mut self) -> Option<(Vec<DirtyRect>, Vec<MoveRect>)> {
        let tick = self.frame_index;
        let phase = (tick / u64::from(self.fps.max(1))) % 10;
        if phase < 2 || phase == 9 {
            return None;
        }
        let full = DirtyRect::new(0, 0, self.width, self.height);
        if phase >= 7 {
            self.render_initial_scene();
            self.prev_box = None;
            // Small edits during the transition back to lossless desktop.
            self.draw_text_line(16, 32, &format!("EDIT {tick}"), 2, [30, 200, 255, 255]);
            return Some((vec![full], Vec::new()));
        }
        let rect = if phase < 4 {
            DirtyRect::new(
                self.width / 2,
                self.height / 4,
                self.width / 3,
                self.height / 3,
            )
        } else {
            full
        };
        for y in rect.y..rect.y + rect.height {
            let offset = ((y * self.width + rect.x) as usize) * 4;
            let row = &mut self.framebuffer[offset..offset + rect.width as usize * 4];
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let t = tick as u8;
                let a = (x as u8).wrapping_add(t.wrapping_mul(5));
                let b = (y as u8).wrapping_add(t.wrapping_mul(3));
                *px = [a, b, (a ^ b).wrapping_add(t), 255];
            }
        }
        Some((vec![rect], Vec::new()))
    }

    fn advance_scene(&mut self) -> (Vec<DirtyRect>, Vec<MoveRect>) {
        if self.exercise_transitions
            && let Some(scene) = self.mixed_motion()
        {
            return scene;
        }
        let mut dirty_rects = Vec::new();
        let mut move_rects = Vec::new();

        let top_h = (self.height / 16).max(24);
        let split_x = self.width / 2;

        if self.frame_index == 0 {
            self.render_initial_scene();
            dirty_rects.push(DirtyRect::new(0, 0, self.width, self.height));
        } else {
            // 1. Scroll the left IDE editor pane upward by 4 pixels and render newly exposed bottom strip.
            let scroll_px = 4u32;
            let pane_y = top_h + 8;
            let pane_h = self.height.saturating_sub(pane_y + 8);
            if pane_h > scroll_px * 2 && split_x > 16 {
                let pane_w = split_x - 8;
                let stride = (self.width as usize) * 4;
                let row_bytes = (pane_w as usize) * 4;
                let move_h = pane_h - scroll_px;
                for dy in 0..move_h {
                    let dst_row = ((pane_y + dy) as usize) * stride;
                    let src_row = ((pane_y + dy + scroll_px) as usize) * stride;
                    self.framebuffer
                        .copy_within(src_row..src_row + row_bytes, dst_row);
                }
                move_rects.push(MoveRect::new(
                    0,
                    pane_y + scroll_px,
                    0,
                    pane_y,
                    pane_w,
                    move_h,
                ));

                let exposed = DirtyRect::new(0, pane_y + move_h, pane_w, scroll_px);
                self.fill_rect(exposed, [32, 26, 24, 255]);
                if self.frame_index.is_multiple_of(5) {
                    let snippet =
                        CODE_SNIPPETS[(self.frame_index as usize / 5) % CODE_SNIPPETS.len()];
                    let text_y = (pane_y + move_h).saturating_sub(14);
                    self.draw_text_line(16, text_y, snippet, 2, [195, 235, 175, 255]);
                    dirty_rects.push(DirtyRect::new(0, text_y, pane_w, 18));
                } else {
                    dirty_rects.push(exposed);
                }
            }

            // 2. Restore previous moving box background in the right motion viewport.
            let right_w = self.width - split_x;
            let grad_h = (self.height - top_h) * 2 / 3;
            let stride = (self.width as usize) * 4;
            if let Some(prev) = self.prev_box.take()
                && let Some(r) = prev.clamp_to(self.width, self.height)
            {
                for y_abs in r.y..(r.y + r.height) {
                    let row = y_abs.saturating_sub(top_h);
                    let g = ((row * 255) / grad_h.max(1)) as u8;
                    let base = (y_abs as usize) * stride;
                    for x_abs in r.x..(r.x + r.width) {
                        let col = x_abs.saturating_sub(split_x);
                        let r_c = ((col * 255) / right_w.max(1)) as u8;
                        let b_c = 255u8.saturating_sub((r_c / 2).saturating_add(g / 2));
                        let off = base + (x_abs as usize) * 4;
                        self.framebuffer[off] = b_c;
                        self.framebuffer[off + 1] = g;
                        self.framebuffer[off + 2] = r_c;
                        self.framebuffer[off + 3] = 255;
                    }
                }
                dirty_rects.push(r);
            }
        }

        // 3. Draw moving high-contrast animated block in the right viewport.
        let right_w = self.width - split_x;
        let grad_h = (self.height - top_h) * 2 / 3;
        let box_w = (right_w / 6).max(24);
        let box_h = (grad_h / 5).max(24);
        let travel_x = right_w.saturating_sub(box_w).max(1);
        let travel_y = grad_h.saturating_sub(box_h).max(1);
        let bx = split_x + ((self.frame_index as u32).wrapping_mul(19) % travel_x);
        let by = top_h + ((self.frame_index as u32).wrapping_mul(11) % travel_y);
        let cur_box = DirtyRect::new(bx, by, box_w, box_h);
        let hue = ((self.frame_index * 17) & 0xFF) as u8;
        self.fill_rect(cur_box, [hue, 255u8.wrapping_sub(hue), 220, 255]);
        self.prev_box = Some(cur_box);
        if self.frame_index > 0 {
            dirty_rects.push(cur_box);
        }

        (dirty_rects, move_rects)
    }
}

impl VideoCaptureSource for SyntheticCaptureSource {
    fn is_demand_driven(&self) -> bool {
        true
    }

    fn start(&mut self) -> HwResult<()> {
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.running = false;
        Ok(())
    }

    fn next_frame(&mut self, _timeout: Duration) -> HwResult<CapturedFrame> {
        if !self.running {
            return Err(HwError::Capture(
                "SyntheticCaptureSource is not started".to_owned(),
            ));
        }
        let marker = self.input_marker.map(|read| read());
        let (mut dirty_rects, move_rects) = match marker {
            Some(phase @ 252..=254) => self.grid(phase),
            _ if self.grid_phase.take().is_some() => {
                self.render_initial_scene();
                self.prev_box = None;
                (
                    vec![DirtyRect::new(0, 0, self.width, self.height)],
                    Vec::new(),
                )
            }
            _ => self.advance_scene(),
        };
        let is_idle = dirty_rects.is_empty() && move_rects.is_empty();
        if let Some(marker) = marker.filter(|_| !is_idle) {
            let block = (self.width / 16).min(16);
            for i in 0..16 {
                let light = (marker & (1 << (i % 8)) != 0) ^ (i >= 8);
                let v = if light { 255 } else { 0 };
                self.fill_rect(DirtyRect::new(i * block, 0, block, 16), [v, v, v, 255]);
            }
            dirty_rects.push(DirtyRect::new(0, 0, block * 16, 16));
        }
        let frame_id = self.frame_index;
        self.frame_index += 1;

        let surface = Arc::new(CpuFrameSurface::from_bgra(
            self.width,
            self.height,
            self.framebuffer.clone(),
        )?);

        Ok(CapturedFrame {
            frame_id,
            capture_ts_us: monotonic_now_us(),
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects,
            move_rects,
            surface,
            is_idle,
        })
    }

    fn is_running(&self) -> bool {
        self.running
    }
}

/// Fast byte-level RLE encoder for deterministic synthetic slice payloads.
fn rle_encode(input: &[u8], out: &mut Vec<u8>) {
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        let mut run = 1usize;
        while i + run < input.len() && run < 128 && input[i + run] == b {
            run += 1;
        }
        if run >= 3 {
            out.push(RLE_RUN_FLAG | ((run - 1) as u8));
            out.push(b);
            i += run;
        } else {
            let lit_start = i;
            let mut lit_len = 0usize;
            while i < input.len() && lit_len < 128 {
                let cur = input[i];
                if i + 2 < input.len() && input[i + 1] == cur && input[i + 2] == cur {
                    break;
                }
                i += 1;
                lit_len += 1;
            }
            out.push(RLE_LITERAL_FLAG | ((lit_len - 1) as u8));
            out.extend_from_slice(&input[lit_start..lit_start + lit_len]);
        }
    }
}

/// Fast byte-level RLE decoder with strict output bounds checking.
fn rle_decode(input: &[u8], expected_len: usize) -> HwResult<Vec<u8>> {
    let mut out = Vec::with_capacity(expected_len);
    let mut i = 0usize;
    while i < input.len() {
        let token = input[i];
        i += 1;
        let count = usize::from(token & 0x7F) + 1;
        if out.len().saturating_add(count) > expected_len {
            return Err(HwError::Codec(format!(
                "synthetic RLE payload overflows expected {expected_len} bytes"
            )));
        }
        if (token & RLE_RUN_FLAG) != 0 {
            if i >= input.len() {
                return Err(HwError::Codec("truncated synthetic RLE run".to_owned()));
            }
            let val = input[i];
            i += 1;
            out.resize(out.len() + count, val);
        } else {
            if i + count > input.len() {
                return Err(HwError::Codec("truncated synthetic RLE literal".to_owned()));
            }
            out.extend_from_slice(&input[i..i + count]);
            i += count;
        }
    }
    if out.len() != expected_len {
        return Err(HwError::Codec(format!(
            "synthetic RLE decoded {} bytes, expected {expected_len}",
            out.len()
        )));
    }
    Ok(out)
}

/// Cross-platform deterministic synthetic encoder supporting multi-slice output,
/// XOR delta P-frames, Long-Term Reference (LTR) marking/recovery, runtime bitrate updates,
/// and forced keyframes.
pub struct SyntheticVideoEncoder {
    config: EncodeConfig,
    force_next_keyframe: bool,
    frames_since_keyframe: u32,
    prev_bgra: Option<Vec<u8>>,
    ltr_slots: [Option<Vec<u8>>; SYNTH_LTR_SLOTS],
    native_ltr_slots: usize,
    scratch_bgra: Vec<u8>,
    scratch_delta: Vec<u8>,
    intra_refresh_requests: u64,
}

impl fmt::Debug for SyntheticVideoEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyntheticVideoEncoder")
            .field("config", &self.config)
            .field("force_next_keyframe", &self.force_next_keyframe)
            .field("frames_since_keyframe", &self.frames_since_keyframe)
            .finish_non_exhaustive()
    }
}

impl SyntheticVideoEncoder {
    /// Creates a new synthetic encoder validated against `config` (native LTR disabled by default).
    pub fn new(config: EncodeConfig) -> HwResult<Self> {
        Self::with_native_ltr_slots(config, 0)
    }

    /// Creates a new synthetic encoder advertising `max_slots` (`0..=8`) native LTR slots.
    pub fn with_native_ltr_slots(config: EncodeConfig, max_slots: usize) -> HwResult<Self> {
        config.validate()?;
        let byte_len = PixelFormat::bgra_byte_len(config.width, config.height)?;
        Ok(Self {
            config,
            force_next_keyframe: true,
            frames_since_keyframe: 0,
            prev_bgra: None,
            ltr_slots: std::array::from_fn(|_| None),
            native_ltr_slots: max_slots.min(SYNTH_LTR_SLOTS),
            scratch_bgra: vec![0u8; byte_len],
            scratch_delta: Vec::new(),
            intra_refresh_requests: 0,
        })
    }

    /// Number of gradual non-IDR intra-refresh recovery waves requested on this encoder.
    #[inline]
    pub const fn intra_refresh_requests(&self) -> u64 {
        self.intra_refresh_requests
    }

    fn plan_frame_mode(
        &mut self,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> (bool, u8, u8, Option<usize>) {
        let periodic_idr = self.config.max_keyframe_interval > 0
            && self.frames_since_keyframe >= self.config.max_keyframe_interval;

        let slot_cap = if self.native_ltr_slots > 0 {
            self.native_ltr_slots
        } else {
            SYNTH_LTR_SLOTS
        };
        let mut ltr_recover_idx: Option<usize> = None;
        let mut force_idr_for_missing_ltr = false;
        if let Some(slot) = recover_ltr_slot {
            let idx = usize::from(slot);
            if idx < slot_cap && self.ltr_slots[idx].is_some() && !self.force_next_keyframe {
                ltr_recover_idx = Some(idx);
            } else {
                force_idr_for_missing_ltr = true;
            }
        }

        let is_keyframe = ltr_recover_idx.is_none()
            && (self.force_next_keyframe
                || force_idr_for_missing_ltr
                || self.prev_bgra.is_none()
                || periodic_idr);
        self.force_next_keyframe = false;
        self.frames_since_keyframe = if is_keyframe {
            1
        } else {
            self.frames_since_keyframe.saturating_add(1)
        };

        let mark_slot_idx = mark_ltr_slot.map(usize::from).filter(|&idx| idx < slot_cap);
        let mut frame_flags = u8::from(is_keyframe) * SYNTH_FLAG_KEYFRAME;
        if let Some(m_idx) = mark_slot_idx {
            frame_flags |= SYNTH_FLAG_MARK_LTR | (((m_idx as u8) & 0x07) << 4);
        }

        let delta_mode = if is_keyframe {
            SYNTH_DELTA_NONE
        } else if let Some(r_idx) = ltr_recover_idx {
            SYNTH_DELTA_LTR_MASK | ((r_idx as u8) & 0x07)
        } else if self.prev_bgra.is_some() {
            SYNTH_DELTA_PREV
        } else {
            SYNTH_DELTA_NONE
        };

        (is_keyframe, frame_flags, delta_mode, mark_slot_idx)
    }

    fn encode_frame_inner(
        &mut self,
        frame: &CapturedFrame,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Vec<EncodedSlice>> {
        if frame.width != self.config.width || frame.height != self.config.height {
            return Err(HwError::InvalidInput(format!(
                "frame dimensions {}x{} do not match encoder {}x{}",
                frame.width, frame.height, self.config.width, self.config.height
            )));
        }

        let start = Instant::now();
        frame.surface.read_bgra_into(&mut self.scratch_bgra)?;

        let (is_keyframe, frame_flags, delta_mode, mark_slot_idx) =
            self.plan_frame_mode(mark_ltr_slot, recover_ltr_slot);

        let is_ltr = if self.native_ltr_slots > 0 {
            mark_slot_idx.is_some()
        } else {
            is_keyframe || mark_slot_idx.is_some()
        };
        let slice_count = self.config.slice_count;
        let stride = (self.config.width as usize) * 4;
        let rows_per_slice = (self.config.height / u32::from(slice_count)).max(1);
        let mut slices = Vec::with_capacity(usize::from(slice_count));

        for slice_id in 0..slice_count {
            let band_y = u32::from(slice_id) * rows_per_slice;
            let band_h = if slice_id + 1 == slice_count {
                self.config.height.saturating_sub(band_y)
            } else {
                rows_per_slice
            };
            let byte_start = (band_y as usize) * stride;
            let byte_len = (band_h as usize) * stride;
            let cur_band = &self.scratch_bgra[byte_start..byte_start + byte_len];

            let ref_frame: Option<&[u8]> = if delta_mode == SYNTH_DELTA_PREV {
                self.prev_bgra.as_deref()
            } else if (delta_mode & SYNTH_DELTA_LTR_MASK) != 0 {
                self.ltr_slots[usize::from(delta_mode & 0x07)].as_deref()
            } else {
                None
            };

            let raw_input: &[u8] = if let Some(ref_buf) = ref_frame {
                let ref_band = &ref_buf[byte_start..byte_start + byte_len];
                self.scratch_delta.resize(byte_len, 0);
                for (dst, (&c, &p)) in self
                    .scratch_delta
                    .iter_mut()
                    .zip(cur_band.iter().zip(ref_band.iter()))
                {
                    *dst = c ^ p;
                }
                &self.scratch_delta
            } else {
                cur_band
            };

            let mut payload = Vec::with_capacity(SYNTH_HEADER_LEN + byte_len / 4 + 16);
            payload.extend_from_slice(&[0, 0, 0, 1]);
            payload.extend_from_slice(&SYNTH_MAGIC);
            payload.extend_from_slice(&self.config.width.to_le_bytes());
            payload.extend_from_slice(&self.config.height.to_le_bytes());
            payload.extend_from_slice(&band_y.to_le_bytes());
            payload.extend_from_slice(&band_h.to_le_bytes());
            payload.push(slice_id);
            payload.push(slice_count);
            payload.push(frame_flags);
            payload.push(delta_mode);
            rle_encode(raw_input, &mut payload);

            let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            slices.push(EncodedSlice {
                frame_id: frame.frame_id,
                slice_id,
                slice_count,
                codec: self.config.codec,
                format: BitstreamFormat::AnnexB,
                is_keyframe,
                is_ltr,
                capture_ts_us: frame.capture_ts_us,
                encode_done_ts_us: monotonic_now_us(),
                encode_latency_us: elapsed_us,
                payload,
                parameter_sets: (is_keyframe && slice_id == 0)
                    .then(|| self.synthetic_parameter_sets()),
            });
        }

        if let Some(prev) = &mut self.prev_bgra {
            prev.copy_from_slice(&self.scratch_bgra);
        } else {
            self.prev_bgra = Some(self.scratch_bgra.clone());
        }
        if is_keyframe {
            self.ltr_slots.fill(None);
        }
        if let Some(m_idx) = mark_slot_idx {
            if let Some(slot_buf) = &mut self.ltr_slots[m_idx] {
                slot_buf.copy_from_slice(&self.scratch_bgra);
            } else {
                self.ltr_slots[m_idx] = Some(self.scratch_bgra.clone());
            }
        }

        Ok(slices)
    }

    fn synthetic_parameter_sets(&self) -> ParameterSets {
        let mut sps = Vec::with_capacity(12);
        sps.extend_from_slice(b"SYSPS");
        sps.extend_from_slice(&self.config.width.to_le_bytes());
        sps.extend_from_slice(&self.config.height.to_le_bytes());
        let pps = vec![
            b'P',
            b'P',
            self.config.slice_count,
            u8::from(self.config.low_latency),
        ];
        ParameterSets {
            vps: (self.config.codec == VideoCodec::Hevc).then(|| vec![0x40, 0x01, b'V', b'P']),
            sps,
            pps,
        }
    }
}

impl HardwareVideoEncoder for SyntheticVideoEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        false
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
        if bitrate_bps < 100_000 {
            return Err(HwError::InvalidConfig(format!(
                "bitrate_bps must be >= 100_000, got {bitrate_bps}"
            )));
        }
        self.config.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn force_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn supports_native_ltr(&self) -> bool {
        self.native_ltr_slots > 0
    }

    fn max_ltr_slots(&self) -> usize {
        self.native_ltr_slots
    }

    fn request_intra_refresh(&mut self, refresh_frames: u32) -> bool {
        if self.config.intra_refresh && refresh_frames > 0 {
            self.intra_refresh_requests = self.intra_refresh_requests.saturating_add(1);
            true
        } else {
            false
        }
    }

    fn reconfigure_resolution(&mut self, width: u32, height: u32) -> HwResult<()> {
        if width == self.config.width && height == self.config.height {
            return Ok(());
        }
        let byte_len = PixelFormat::bgra_byte_len(width, height)?;
        self.config.width = width;
        self.config.height = height;
        self.scratch_bgra.clear();
        self.scratch_bgra.resize(byte_len, 0);
        self.prev_bgra = None;
        self.ltr_slots.fill(None);
        self.force_next_keyframe = true;
        self.frames_since_keyframe = 0;
        Ok(())
    }

    fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
        self.encode_frame_inner(frame, None, None)
    }

    fn encode_frame_with_ltr(
        &mut self,
        frame: &CapturedFrame,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Vec<EncodedSlice>> {
        self.encode_frame_inner(frame, mark_ltr_slot, recover_ltr_slot)
    }

    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        Ok(Vec::new())
    }
}

/// Cross-platform deterministic synthetic decoder matching [`SyntheticVideoEncoder`].
pub struct SyntheticVideoDecoder {
    config: DecodeConfig,
    framebuffer: Vec<u8>,
    ltr_slots: [Option<Vec<u8>>; SYNTH_LTR_SLOTS],
    initialized: bool,
    pending_frame_id: Option<u64>,
    received_slices_mask: u128,
}

impl fmt::Debug for SyntheticVideoDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyntheticVideoDecoder")
            .field("config", &self.config)
            .field("initialized", &self.initialized)
            .field("pending_frame_id", &self.pending_frame_id)
            .finish_non_exhaustive()
    }
}

impl SyntheticVideoDecoder {
    /// Creates a new deterministic synthetic decoder.
    pub fn new(config: DecodeConfig) -> HwResult<Self> {
        config.validate()?;
        let byte_len = PixelFormat::bgra_byte_len(config.width, config.height)?;
        Ok(Self {
            config,
            framebuffer: vec![0u8; byte_len],
            ltr_slots: std::array::from_fn(|_| None),
            initialized: false,
            pending_frame_id: None,
            received_slices_mask: 0,
        })
    }
    fn apply_decoded_band(
        &mut self,
        delta_mode: u8,
        byte_start: usize,
        decoded_band: &[u8],
    ) -> HwResult<()> {
        let byte_end = byte_start + decoded_band.len();
        if delta_mode == SYNTH_DELTA_NONE {
            self.framebuffer[byte_start..byte_end].copy_from_slice(decoded_band);
        } else if delta_mode == SYNTH_DELTA_PREV {
            for (dst, &delta) in self.framebuffer[byte_start..byte_end]
                .iter_mut()
                .zip(decoded_band.iter())
            {
                *dst ^= delta;
            }
        } else if (delta_mode & SYNTH_DELTA_LTR_MASK) != 0 {
            let r_idx = usize::from(delta_mode & 0x07);
            let Some(ltr_ref) = self.ltr_slots[r_idx].as_deref() else {
                return Err(HwError::Codec(format!(
                    "referenced synthetic LTR slot {r_idx} not present in decoder"
                )));
            };
            for ((dst, &ref_b), &delta) in self.framebuffer[byte_start..byte_end]
                .iter_mut()
                .zip(ltr_ref[byte_start..byte_end].iter())
                .zip(decoded_band.iter())
            {
                *dst = ref_b ^ delta;
            }
        } else {
            return Err(HwError::InvalidInput(format!(
                "unknown synthetic delta mode 0x{delta_mode:02x}"
            )));
        }
        Ok(())
    }
}

impl HardwareVideoDecoder for SyntheticVideoDecoder {
    fn config(&self) -> &DecodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        false
    }

    fn decode_slice(&mut self, slice: &EncodedSlice) -> HwResult<Option<DecodedFrame>> {
        let start = Instant::now();
        let data = &slice.payload;
        if data.len() < SYNTH_HEADER_LEN || data[0..4] != [0, 0, 0, 1] || data[4..8] != SYNTH_MAGIC
        {
            return Err(HwError::InvalidInput(
                "invalid synthetic slice header or magic".to_owned(),
            ));
        }

        let width = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        let height = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
        let band_y = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
        let band_h = u32::from_le_bytes([data[20], data[21], data[22], data[23]]);
        let slice_id = data[24];
        let slice_count = data[25];
        let frame_flags = data[26];
        let delta_mode = data[27];
        let is_keyframe = (frame_flags & SYNTH_FLAG_KEYFRAME) != 0;
        let mark_ltr = (frame_flags & SYNTH_FLAG_MARK_LTR) != 0;
        let mark_ltr_slot = usize::from((frame_flags >> 4) & 0x07);

        if slice_count == 0 || slice_id >= slice_count || slice_count > 128 {
            return Err(HwError::InvalidInput(format!(
                "invalid synthetic slice index {slice_id}/{slice_count}"
            )));
        }
        if width != self.config.width || height != self.config.height {
            let new_len = PixelFormat::bgra_byte_len(width, height)?;
            self.config.width = width;
            self.config.height = height;
            self.framebuffer.resize(new_len, 0);
            self.ltr_slots.fill(None);
            self.initialized = false;
        }
        if delta_mode == SYNTH_DELTA_PREV && !self.initialized {
            return Err(HwError::Codec(
                "received synthetic delta slice before initial keyframe".to_owned(),
            ));
        }
        if band_y.saturating_add(band_h) > height {
            return Err(HwError::InvalidInput(
                "synthetic slice band exceeds frame height".to_owned(),
            ));
        }

        let stride = (width as usize) * 4;
        let byte_start = (band_y as usize) * stride;
        let byte_len = (band_h as usize) * stride;
        let decoded_band = rle_decode(&data[SYNTH_HEADER_LEN..], byte_len)?;
        self.apply_decoded_band(delta_mode, byte_start, &decoded_band)?;

        if self.pending_frame_id != Some(slice.frame_id) {
            self.pending_frame_id = Some(slice.frame_id);
            self.received_slices_mask = 0;
        }
        self.received_slices_mask |= 1u128 << slice_id;

        let expected_mask = if slice_count == 128 {
            u128::MAX
        } else {
            (1u128 << slice_count) - 1
        };

        if self.received_slices_mask == expected_mask {
            if is_keyframe || (delta_mode & SYNTH_DELTA_LTR_MASK) != 0 {
                self.initialized = true;
            }
            if mark_ltr {
                if let Some(slot_buf) = &mut self.ltr_slots[mark_ltr_slot] {
                    slot_buf.copy_from_slice(&self.framebuffer);
                } else {
                    self.ltr_slots[mark_ltr_slot] = Some(self.framebuffer.clone());
                }
            }
            self.pending_frame_id = None;
            self.received_slices_mask = 0;

            let surface = Arc::new(CpuFrameSurface::from_bgra(
                width,
                height,
                self.framebuffer.clone(),
            )?);
            let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            return Ok(Some(DecodedFrame {
                frame_id: slice.frame_id,
                capture_ts_us: slice.capture_ts_us,
                decode_done_ts_us: monotonic_now_us(),
                decode_latency_us: elapsed_us,
                width,
                height,
                pixel_format: PixelFormat::Bgra8,
                surface,
            }));
        }

        Ok(None)
    }

    fn flush(&mut self) -> HwResult<Vec<DecodedFrame>> {
        Ok(Vec::new())
    }
}

/// Deterministic zero-permission cursor capture source for CI and E2E tests.
///
/// Cycles smoothly across the stream surface and alternates between Arrow and I-Beam 16×16 BGRA8
/// cursor bitmaps so both shape-miss RLE transfers and 16-byte LRU-hit moves are exercised.
#[derive(Debug)]
pub struct SyntheticCursorSource {
    cfg: CursorCaptureConfig,
    step: u64,
    arrow_px: Vec<u8>,
    ibeam_px: Vec<u8>,
}

impl SyntheticCursorSource {
    /// Creates a new deterministic cursor capture source bound to `cfg`.
    pub fn new(cfg: CursorCaptureConfig) -> Self {
        let mut arrow_px = vec![0u8; 16 * 16 * 4];
        for y in 0..16usize {
            for x in 0..=y.min(11) {
                let idx = (y * 16 + x) * 4;
                let border = x == 0 || x == y.min(11) || y == 15;
                if border {
                    arrow_px[idx..idx + 4].copy_from_slice(&[0x18, 0x18, 0x18, 0xFF]);
                } else {
                    arrow_px[idx..idx + 4].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
                }
            }
        }
        let mut ibeam_px = vec![0u8; 16 * 16 * 4];
        for y in 1..15usize {
            for x in 7..9usize {
                let idx = (y * 16 + x) * 4;
                ibeam_px[idx..idx + 4].copy_from_slice(&[0xF5, 0x4E, 0x28, 0xFF]);
            }
        }
        for x in 4..12usize {
            for y in [1usize, 14] {
                let idx = (y * 16 + x) * 4;
                ibeam_px[idx..idx + 4].copy_from_slice(&[0xF5, 0x4E, 0x28, 0xFF]);
            }
        }
        Self {
            cfg,
            step: 0,
            arrow_px,
            ibeam_px,
        }
    }
}

impl CursorCaptureSource for SyntheticCursorSource {
    fn capture(&mut self, last_shape_id: u64) -> Option<CursorSnapshot> {
        let idx = self.step;
        self.step = self.step.wrapping_add(1);
        let w = self.cfg.stream_width.clamp(64, i32::MAX as u32).cast_signed();
        let h = self.cfg.stream_height.clamp(64, i32::MAX as u32).cast_signed();
        let x = 24 + (((idx * 17) as i32) % (w - 48).max(1));
        let y = 24 + (((idx * 11) as i32) % (h - 48).max(1));
        let is_ibeam = (idx / 8) % 2 == 1;
        let (shape_id, hx, hy, px) = if is_ibeam {
            (0x5359_4E54_4849_424Du64, 8u16, 8u16, &self.ibeam_px)
        } else {
            (0x5359_4E54_4841_5252u64, 0u16, 0u16, &self.arrow_px)
        };
        Some(CursorSnapshot {
            x,
            y,
            visible: true,
            shape_id,
            width: 16,
            height: 16,
            hotspot_x: hx,
            hotspot_y: hy,
            bgra_pixels: (shape_id != last_shape_id).then(|| px.clone()),
        })
    }
}

/// Deterministic 48 kHz stereo 5 ms audio capture source generating a clean 440 Hz test tone.
#[derive(Debug)]
pub struct SyntheticAudioCaptureSource {
    running: bool,
    last_emit: Option<Instant>,
    sample_cursor: u64,
}

impl Default for SyntheticAudioCaptureSource {
    fn default() -> Self {
        Self::new()
    }
}

impl SyntheticAudioCaptureSource {
    /// Creates a new deterministic 48 kHz stereo audio generator.
    pub const fn new() -> Self {
        Self {
            running: false,
            last_emit: None,
            sample_cursor: 0,
        }
    }
}

impl AudioCaptureSource for SyntheticAudioCaptureSource {
    fn start(&mut self) -> HwResult<()> {
        self.running = true;
        self.last_emit = Instant::now().checked_sub(Duration::from_millis(5));
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.running = false;
        self.last_emit = None;
        Ok(())
    }

    fn drain_pcm(&mut self, out_pcm_i16: &mut Vec<i16>) -> HwResult<Option<AudioChunkMeta>> {
        if !self.running {
            return Ok(None);
        }
        let now = Instant::now();
        let last = self.last_emit.get_or_insert(now);
        let elapsed_ms = now.saturating_duration_since(*last).as_millis() as usize;
        let chunks = (elapsed_ms / 5).min(4);
        if chunks == 0 {
            return Ok(None);
        }
        *last += Duration::from_millis((chunks * 5) as u64);
        let total_frames = chunks * 240;
        out_pcm_i16.reserve(total_frames * 2);
        for _ in 0..total_frames {
            let t = (self.sample_cursor as f32) / 48_000.0;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 6_000.0) as i16;
            out_pcm_i16.push(s);
            out_pcm_i16.push(s);
            self.sample_cursor = self.sample_cursor.wrapping_add(1);
        }
        Ok(Some(AudioChunkMeta {
            sample_rate_hz: 48_000,
            channels: 2,
            frame_samples: total_frames as u16,
            capture_ts_us: monotonic_now_us(),
        }))
    }
}

/// Headless audio render sink that tracks received PCM frames and mute state for tests and CI.
#[derive(Debug, Clone)]
pub struct NullAudioRenderSink {
    muted: Arc<AtomicBool>,
    frames_written: Arc<AtomicU64>,
    samples_written: Arc<AtomicU64>,
}

impl Default for NullAudioRenderSink {
    fn default() -> Self {
        Self::new()
    }
}

impl NullAudioRenderSink {
    /// Creates a new headless audio sink.
    pub fn new() -> Self {
        Self {
            muted: Arc::new(AtomicBool::new(false)),
            frames_written: Arc::new(AtomicU64::new(0)),
            samples_written: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Number of unmuted PCM packets received.
    pub fn frames_written(&self) -> u64 {
        self.frames_written.load(Ordering::Acquire)
    }

    /// Number of unmuted interleaved `i16` samples received.
    pub fn samples_written(&self) -> u64 {
        self.samples_written.load(Ordering::Acquire)
    }

    /// Whether output is currently muted.
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }
}

impl AudioRenderSink for NullAudioRenderSink {
    fn start(&mut self) -> HwResult<()> {
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        Ok(())
    }

    fn write_pcm(&mut self, pcm_i16: &[i16], _channels: u8, _sample_rate_hz: u32) -> HwResult<()> {
        if !self.muted.load(Ordering::Acquire) && !pcm_i16.is_empty() {
            self.frames_written.fetch_add(1, Ordering::AcqRel);
            self.samples_written
                .fetch_add(pcm_i16.len() as u64, Ordering::AcqRel);
        }
        Ok(())
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }
}
