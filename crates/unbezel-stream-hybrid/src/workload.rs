//! Deterministic Realistic Desktop Workload Generator & Benchmark Suite.
//!
//! Renders authentic 1920x1080 and 3840x2160 desktop scenes using an embedded crisp
//! 8x8 monospace ASCII bitmap font (with syntax-highlighted Rust code, IDE sidebar,
//! tab bar, status bar, scrollbar, typing caret, hover autocomplete popup, and an
//! embedded high-entropy 60fps animated video pane).
//!
//! Benchmarks compare real measured `unbezel-stream-hybrid` wire bytes and CPU encode/decode
//! latency against BOTH:
//! - A 20 Mbps full-frame video baseline (`20_000_000 / 8 / fps` bytes/frame), and
//! - Genuine full-frame PNG compression using the `png` crate.

use std::hint::black_box;
use std::time::Instant;

use crate::compositor::Compositor;
use crate::tile::{BYTES_PER_PIXEL, FrameView, PixelFormat, Rect};
use crate::{FramePlan, HybridConfig, HybridEncoder, apply_frame_plan};

/// Nominal full-frame hardware video stream baseline bitrate (20 Mbps).
pub const BASELINE_VIDEO_BPS: u64 = 20_000_000;

/// Desktop workload scenario type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkloadKind {
    /// Completely stationary IDE window (code reading).
    StaticIde,
    /// Smooth vertical code/terminal scrolling at 60fps (`4 px/frame` = `240 px/s`).
    ScrollIde60Fps,
    /// Smooth vertical code/terminal scrolling at 120fps (`2 px/frame` = `240 px/s`).
    ScrollIde120Fps,
    /// Rapid 1-line-per-frame code scrolling at 60fps (`16 px/frame` = `960 px/s`).
    FastScrollIde60Fps,
    /// Typing characters, blinking text cursor, and floating autocomplete UI popup.
    TypingAndPopup,
    /// Static IDE chrome containing a live 60fps high-entropy video viewport that pauses to test settle refinement.
    EmbeddedVideoInIde,
}

/// Complete measured report for one benchmark workload run.
#[derive(Debug, Clone)]
pub struct WorkloadReport {
    /// Scenario kind.
    pub kind: WorkloadKind,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Nominal frame rate (60 or 120).
    pub fps: u32,
    /// Number of steady-state delta frames measured (excluding initial frame 0 keyframe).
    pub steady_frames: usize,
    /// Number of steady-state frames emitted as `FramePlan::Idle` (0 bytes).
    pub idle_frames: usize,
    /// Total `BlitOp`s emitted across steady-state frames.
    pub total_blits: usize,
    /// Total `DamageTile`s emitted across steady-state frames.
    pub total_damage_tiles: usize,
    /// Total `SettleRefine` tiles emitted across steady-state frames.
    pub total_settle_tiles: usize,
    /// Total `MotionVideo` frames detected across steady-state frames.
    pub video_routed_frames: usize,
    /// Average hybrid wire bytes per steady-state frame (including 16B USP packet headers).
    pub avg_wire_bytes: f64,
    /// Average hybrid bitrate in kbps at `fps`.
    pub avg_hybrid_kbps: f64,
    /// 20 Mbps full-frame video baseline bytes per frame at `fps`.
    pub video_baseline_bytes: f64,
    /// Real measured full-frame PNG bytes per frame (via `png` crate).
    pub png_baseline_bytes: f64,
    /// Bandwidth reduction factor vs 20 Mbps video baseline (`video_baseline / avg_wire_bytes`).
    pub reduction_vs_20mbps: f64,
    /// Bandwidth reduction factor vs real PNG full-frame (`png_baseline / avg_wire_bytes`).
    pub reduction_vs_png: f64,
    /// Average sender encode time in milliseconds per steady-state frame.
    pub avg_encode_ms: f64,
    /// Average receiver decode + composite time in milliseconds per steady-state frame.
    pub avg_decode_ms: f64,
    /// Real PNG full-frame encode time in milliseconds (sampled).
    pub avg_png_encode_ms: f64,
    /// Total mismatched pixels on `TextUi`/lossless verification across all frames (`0` = bit-exact, PSNR = infinity).
    pub total_pixel_errors: usize,
}

/// Deterministic desktop scene synthesizer supporting 1080p and 4K resolutions.
#[derive(Debug, Clone)]
pub struct DesktopScene {
    width: u32,
    height: u32,
    scale: u32,
    format: PixelFormat,
    frame: Vec<u8>,
}

impl DesktopScene {
    /// Creates a new deterministic desktop scene renderer for `width x height`.
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Self {
        let scale = if width >= 3000 { 2 } else { 1 };
        Self {
            width,
            height,
            scale,
            format,
            frame: vec![0u8; (width as usize) * (height as usize) * BYTES_PER_PIXEL],
        }
    }

    /// Returns a `FrameView` over the latest rendered frame.
    #[inline]
    pub fn view(&self) -> FrameView<'_> {
        FrameView {
            pixels: &self.frame,
            width: self.width,
            height: self.height,
            stride: (self.width as usize) * BYTES_PER_PIXEL,
            format: self.format,
        }
    }

    /// Raw pixel slice of the latest rendered frame.
    #[inline]
    pub fn pixels(&self) -> &[u8] {
        &self.frame
    }

    /// Editor content rectangle (excluding top tab bar, left sidebar, scrollbar, bottom status bar).
    pub const fn editor_rect(&self) -> Rect {
        let s = self.scale;
        let x0 = 220 * s;
        let y0 = 36 * s;
        let sb_w = 14 * s;
        let status_h = 26 * s;
        Rect::new(x0, y0, self.width - x0 - sb_w, self.height - y0 - status_h)
    }

    /// Embedded video player pane rectangle inside the IDE.
    pub const fn video_pane_rect(&self) -> Rect {
        let scale = self.scale;
        let pane_w = 480 * scale;
        let pane_h = 270 * scale;
        let pane_x = self.width - pane_w - 48 * scale;
        let pane_y = 120 * scale;
        Rect::new(pane_x, pane_y, pane_w, pane_h)
    }

    /// Renders the IDE frame at vertical pixel scroll offset `scroll_y`, with optional
    /// typed suffix on line 5, blinking caret, autocomplete popup, or embedded animated video pane.
    pub fn render_ide(
        &mut self,
        scroll_y: u32,
        typed_chars: usize,
        caret_visible: bool,
        popup_selected: Option<usize>,
        video_frame_idx: Option<u32>,
    ) {
        let palette = IdePalette::new(self.format);
        self.render_ide_chrome(scroll_y, palette);
        self.render_ide_editor(scroll_y, typed_chars, caret_visible, palette);

        if let Some(selected) = popup_selected {
            self.render_autocomplete_popup(selected, palette);
        }

        if let Some(vf) = video_frame_idx {
            let scale = self.scale;
            let vr = self.video_pane_rect();
            let border = Rect::new(
                vr.x - 2 * scale,
                vr.y - 2 * scale,
                vr.width + 4 * scale,
                vr.height + 4 * scale,
            );
            self.fill_rect(border, palette.accent);
            self.render_high_entropy_video(vr, vf);
        }
    }

    fn render_ide_chrome(&mut self, scroll_y: u32, palette: IdePalette) {
        const SIDEBAR_ITEMS: &[&str] = &[
            "v crates/",
            "  v unbezel-stream-hybrid/",
            "    Cargo.toml",
            "    v src/",
            "      lib.rs",
            "      tile.rs",
            "      scroll.rs",
            "      classifier.rs",
            "      codec.rs",
            "      compositor.rs",
            "      workload.rs",
            "  > unbezel-stream-proto/",
            "  > unbezel-stream-core/",
            "  > unbezel-stream-hw/",
            "  > unbezel-app/",
        ];
        let scale = self.scale;
        let width = self.width;
        let height = self.height;
        let top_h = 36 * scale;
        let side_w = 220 * scale;
        let sb_w = 14 * scale;
        let status_h = 26 * scale;
        let ed = self.editor_rect();

        self.fill_rect(Rect::new(0, 0, width, height), palette.bg);

        // 1. Top tab bar.
        self.fill_rect(Rect::new(0, 0, width, top_h), palette.chrome);
        self.fill_rect(Rect::new(side_w, 0, 190 * scale, top_h), palette.tab_active);
        self.fill_rect(Rect::new(side_w, 0, 190 * scale, 2 * scale), palette.accent);
        self.draw_text(16 * scale, 12 * scale, "UNBEZEL IDE", palette.accent);
        self.draw_text(
            side_w + 14 * scale,
            12 * scale,
            "hybrid_codec.rs",
            palette.text,
        );
        self.draw_text(
            side_w + 206 * scale,
            12 * scale,
            "scroll.rs",
            palette.gutter,
        );
        self.draw_text(
            side_w + 320 * scale,
            12 * scale,
            "compositor.rs",
            palette.gutter,
        );
        self.fill_rect(Rect::new(0, top_h - scale, width, scale), palette.border);

        // 2. Left sidebar file explorer.
        self.fill_rect(
            Rect::new(0, top_h, side_w, height - top_h - status_h),
            palette.chrome,
        );
        self.fill_rect(
            Rect::new(side_w - scale, top_h, scale, height - top_h - status_h),
            palette.border,
        );
        for (i, item) in SIDEBAR_ITEMS.iter().enumerate() {
            let y = top_h + (14 + (i as u32) * 20) * scale;
            let color = if *item == "      codec.rs" {
                palette.accent
            } else {
                palette.text
            };
            self.draw_text(10 * scale, y, item, color);
        }

        // 3. Bottom status bar.
        let status_y = height - status_h;
        self.fill_rect(Rect::new(0, status_y, width, status_h), palette.status);
        self.fill_rect(Rect::new(0, status_y, width, scale), palette.border);
        self.draw_text(
            12 * scale,
            status_y + 8 * scale,
            "main*  USP-v1 4:4:4",
            palette.accent,
        );
        self.draw_text(
            width - 280 * scale,
            status_y + 8 * scale,
            "Rust 2024  UTF-8  LF  0 errors",
            palette.gutter,
        );

        // 4. Right scrollbar track & thumb.
        let sb_x = width - sb_w;
        self.fill_rect(Rect::new(sb_x, top_h, sb_w, ed.height), palette.chrome);
        let thumb_h = 80 * scale;
        let travel = ed.height.saturating_sub(thumb_h).max(1);
        let thumb_y = top_h + ((scroll_y % 4096) * travel) / 4096;
        self.fill_rect(
            Rect::new(sb_x + 2 * scale, thumb_y, sb_w - 4 * scale, thumb_h),
            palette.border,
        );
    }

    fn render_ide_editor(
        &mut self,
        scroll_y: u32,
        typed_chars: usize,
        caret_visible: bool,
        palette: IdePalette,
    ) {
        let scale = self.scale;
        let ed = self.editor_rect();
        let line_h = 16 * scale;
        let first_line = scroll_y / line_h;
        let visible_lines = ed.height.div_ceil(line_h) + 2;

        for offset in 0..visible_lines {
            let line_no = first_line + offset;
            let line_top_i =
                ed.y.cast_signed() + (line_no * line_h).cast_signed() - scroll_y.cast_signed();
            let glyph_y_i = line_top_i + (4 * scale).cast_signed();

            let num_buf = format_line_num(line_no + 1);
            self.draw_text_clipped(ed.x + 8 * scale, glyph_y_i, &num_buf, palette.gutter, ed);

            let template = CODE_LINES[(line_no as usize) % CODE_LINES.len()];
            let mut cursor_x = ed.x + 56 * scale;
            for (tok_text, tok_kind) in template {
                let color = match tok_kind {
                    Tok::Kw => palette.kw,
                    Tok::Ty => palette.ty,
                    Tok::Str => palette.str_lit,
                    Tok::Cmt => palette.cmt,
                    Tok::Text => palette.text,
                };
                self.draw_text_clipped(cursor_x, glyph_y_i, tok_text, color, ed);
                cursor_x += (tok_text.len() as u32) * 8 * scale;
            }

            if line_no == 5 && scroll_y == 0 {
                let extra = " // lossless 4:4:4 YCoCg-R micro-tile!";
                let shown = &extra[..typed_chars.min(extra.len())];
                self.draw_text_clipped(cursor_x, glyph_y_i, shown, palette.cmt, ed);
                let caret_x = cursor_x + (shown.len() as u32) * 8 * scale;
                if caret_visible {
                    self.fill_rect_clipped(
                        Rect::new(
                            caret_x,
                            line_top_i.max(0) as u32 + 2 * scale,
                            2 * scale,
                            12 * scale,
                        ),
                        palette.accent,
                        ed,
                    );
                }
            }
        }
    }

    fn render_autocomplete_popup(&mut self, selected: usize, palette: IdePalette) {
        const POPUP_ITEMS: &[&str] = &[
            "fn encode_tile()",
            "fn decode_tile_into()",
            "fn apply_blit()",
            "fn detect_scroll()",
            "struct BlitOp",
            "struct DamageTileHeader",
        ];
        let scale = self.scale;
        let ed = self.editor_rect();
        let pop = Rect::new(
            ed.x + 180 * scale,
            ed.y + 104 * scale,
            260 * scale,
            128 * scale,
        );
        let col_pop_bg = self.px(0x24, 0x27, 0x3A);
        let col_pop_sel = self.px(0x36, 0x3A, 0x4F);
        self.fill_rect(pop, col_pop_bg);
        self.fill_rect(Rect::new(pop.x, pop.y, pop.width, scale), palette.accent);
        self.fill_rect(
            Rect::new(pop.x, pop.bottom() - scale, pop.width, scale),
            palette.accent,
        );
        self.fill_rect(Rect::new(pop.x, pop.y, scale, pop.height), palette.accent);
        self.fill_rect(
            Rect::new(pop.right() - scale, pop.y, scale, pop.height),
            palette.accent,
        );

        for (i, label) in POPUP_ITEMS.iter().enumerate() {
            let row_y = pop.y + (6 + (i as u32) * 20) * scale;
            if i == selected {
                self.fill_rect(
                    Rect::new(
                        pop.x + 2 * scale,
                        row_y - 2 * scale,
                        pop.width - 4 * scale,
                        18 * scale,
                    ),
                    col_pop_sel,
                );
            }
            self.draw_text(pop.x + 10 * scale, row_y + 2 * scale, label, palette.text);
        }
    }

    fn render_high_entropy_video(&mut self, rect: Rect, frame_idx: u32) {
        let fb_w = self.width as usize;
        let phase = frame_idx.wrapping_mul(7);
        for ry in 0..rect.height {
            let dst_y = rect.y + ry;
            let row_off = (dst_y as usize) * fb_w * BYTES_PER_PIXEL;
            for rx in 0..rect.width {
                let dst_x = rect.x + rx;
                let phase_u = rx.wrapping_add(phase);
                let phase_v = ry.wrapping_add(frame_idx.wrapping_mul(5));
                let wave1 =
                    ((phase_u.wrapping_mul(3) ^ phase_v.wrapping_mul(2)).wrapping_add(rx)) & 0xFF;
                let wave2 = ((rx.wrapping_mul(2) + ry.wrapping_mul(3) + phase * 2)
                    .wrapping_add((rx * ry) >> 6))
                    & 0xFF;
                let wave3 =
                    ((phase_u.wrapping_mul(5) + phase_v.wrapping_mul(7) + ((rx ^ ry) << 1)) >> 1)
                        & 0xFF;
                let red = u32::midpoint(wave1, rx & 0x7F) as u8;
                let green = u32::midpoint(wave2, ry & 0x7F) as u8;
                let blue = u32::midpoint(wave3, (rx + ry) & 0x7F) as u8;
                let px = self.px(red, green, blue);
                let off = row_off + (dst_x as usize) * BYTES_PER_PIXEL;
                self.frame[off..off + 4].copy_from_slice(&px);
            }
        }
    }

    #[inline]
    const fn px(&self, r: u8, g: u8, b: u8) -> [u8; 4] {
        self.format.pack_rgba(r, g, b, 255)
    }

    fn fill_rect(&mut self, rect: Rect, px: [u8; 4]) {
        let x1 = rect.right().min(self.width);
        let y1 = rect.bottom().min(self.height);
        let stride = (self.width as usize) * BYTES_PER_PIXEL;
        for y in rect.y..y1 {
            let start = (y as usize) * stride + (rect.x as usize) * BYTES_PER_PIXEL;
            let end = (y as usize) * stride + (x1 as usize) * BYTES_PER_PIXEL;
            let (chunks, _) = self.frame[start..end].as_chunks_mut::<4>();
            for c in chunks {
                *c = px;
            }
        }
    }

    fn fill_rect_clipped(&mut self, rect: Rect, px: [u8; 4], clip: Rect) {
        if let Some(inter) = rect.intersection(clip) {
            self.fill_rect(inter, px);
        }
    }

    fn draw_text(&mut self, x: u32, y: u32, text: &str, color: [u8; 4]) {
        let clip = Rect::new(0, 0, self.width, self.height);
        self.draw_text_clipped(x, y.cast_signed(), text, color, clip);
    }

    fn draw_text_clipped(&mut self, x: u32, y: i32, text: &str, color: [u8; 4], clip: Rect) {
        let s = self.scale;
        let stride = (self.width as usize) * BYTES_PER_PIXEL;
        for (ci, ch) in text.bytes().enumerate() {
            let glyph = glyph_8x8(ch);
            let gx = x + (ci as u32) * 8 * s;
            if gx >= clip.right() {
                break;
            }
            for (row_idx, &bits) in glyph.iter().enumerate() {
                if bits == 0 {
                    continue;
                }
                for sy in 0..s {
                    let py_i = y + ((row_idx as u32) * s + sy).cast_signed();
                    if py_i < clip.y.cast_signed() || py_i >= clip.bottom().cast_signed() {
                        continue;
                    }
                    let py = py_i as u32;
                    let row_off = (py as usize) * stride;
                    for col in 0u32..8 {
                        if ((bits >> (7 - col)) & 1) == 0 {
                            continue;
                        }
                        for sx in 0..s {
                            let px_x = gx + col * s + sx;
                            if px_x >= clip.x && px_x < clip.right() {
                                let off = row_off + (px_x as usize) * BYTES_PER_PIXEL;
                                self.frame[off..off + 4].copy_from_slice(&color);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Encodes `view` using the genuine `png` crate (`Compression::Fast`) and returns `(png_bytes, encode_ms)`.
pub fn encode_png_baseline(view: FrameView<'_>) -> (usize, f64) {
    let mut rgb = Vec::with_capacity((view.width as usize) * (view.height as usize) * 3);
    for y in 0..view.height {
        let row = view.row_bytes(y);
        let (chunks, _) = row.as_chunks::<4>();
        for &px in chunks {
            let (r, g, b, _a) = view.format.unpack_rgba(px);
            rgb.push(r);
            rgb.push(g);
            rgb.push(b);
        }
    }
    let mut png_out = Vec::with_capacity(262_144);
    let t0 = Instant::now();
    {
        let mut encoder = png::Encoder::new(&mut png_out, view.width, view.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(black_box(&rgb)).expect("png data");
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    (black_box(png_out.len()), ms)
}

/// Runs a complete end-to-end deterministic workload benchmark (sender `HybridEncoder` +
/// receiver `Compositor` + bit-exact pixel verification + real PNG & 20 Mbps baselines).
pub fn run_workload_benchmark(
    kind: WorkloadKind,
    width: u32,
    height: u32,
    steady_frames: usize,
) -> WorkloadReport {
    let format = PixelFormat::Bgra8;
    let fps: u32 = match kind {
        WorkloadKind::ScrollIde120Fps => 120,
        _ => 60,
    };

    let mut scene = DesktopScene::new(width, height, format);
    let mut encoder =
        HybridEncoder::new(width, height, format, HybridConfig::default()).expect("encoder");
    let mut compositor = Compositor::new(width, height, format).expect("compositor");

    // Measure genuine PNG baseline on 3 representative frames (averaged).
    let (png_baseline_bytes, avg_png_encode_ms) =
        measure_png_baseline(&mut scene, kind, steady_frames);

    // Frame 0: initial keyframe to establish persistent framebuffer on both sides.
    render_step(&mut scene, kind, 0);
    let plan0 = encoder.encode_frame(scene.view(), &[]).expect("frame 0");
    apply_frame_plan(&mut compositor, plan0).expect("apply 0");
    let mut total_pixel_errors = compositor.pixel_diff_count(scene.pixels());

    let mut stats = BenchAccum::default();
    for i in 1..=steady_frames {
        render_step(&mut scene, kind, i);
        let view = scene.view();

        let t_enc = Instant::now();
        let plan = encoder
            .encode_frame(black_box(view), &[])
            .expect("encode steady");
        stats.encode_secs += t_enc.elapsed().as_secs_f64();
        stats.total_wire_bytes += black_box(plan.wire_bytes());

        let has_video_regions = record_plan_stats(&mut stats, plan);

        let t_dec = Instant::now();
        apply_frame_plan(&mut compositor, black_box(plan)).expect("decode steady");
        stats.decode_secs += t_dec.elapsed().as_secs_f64();

        total_pixel_errors += verify_frame_pixels(&compositor, &scene, has_video_regions);
    }

    let n = steady_frames.max(1) as f64;
    let avg_wire_bytes = (stats.total_wire_bytes as f64) / n;
    let avg_hybrid_kbps = (avg_wire_bytes * 8.0 * f64::from(fps)) / 1000.0;
    let video_baseline_bytes = (BASELINE_VIDEO_BPS as f64) / 8.0 / f64::from(fps);
    let reduction_vs_20mbps = if avg_wire_bytes > 0.0 {
        video_baseline_bytes / avg_wire_bytes
    } else {
        f64::INFINITY
    };
    let reduction_vs_png = if avg_wire_bytes > 0.0 {
        png_baseline_bytes / avg_wire_bytes
    } else {
        f64::INFINITY
    };

    WorkloadReport {
        kind,
        width,
        height,
        fps,
        steady_frames,
        idle_frames: stats.idle_frames,
        total_blits: stats.total_blits,
        total_damage_tiles: stats.total_damage_tiles,
        total_settle_tiles: stats.total_settle_tiles,
        video_routed_frames: stats.video_routed_frames,
        avg_wire_bytes,
        avg_hybrid_kbps,
        video_baseline_bytes,
        png_baseline_bytes,
        reduction_vs_20mbps,
        reduction_vs_png,
        avg_encode_ms: (stats.encode_secs * 1000.0) / n,
        avg_decode_ms: (stats.decode_secs * 1000.0) / n,
        avg_png_encode_ms,
        total_pixel_errors,
    }
}

#[derive(Debug, Default)]
struct BenchAccum {
    idle_frames: usize,
    total_blits: usize,
    total_damage_tiles: usize,
    total_settle_tiles: usize,
    video_routed_frames: usize,
    total_wire_bytes: usize,
    encode_secs: f64,
    decode_secs: f64,
}

fn measure_png_baseline(
    scene: &mut DesktopScene,
    kind: WorkloadKind,
    steady_frames: usize,
) -> (f64, f64) {
    let mut png_bytes_sum = 0usize;
    let mut png_ms_sum = 0.0f64;
    let png_samples = [0usize, steady_frames / 2, steady_frames.saturating_sub(1)];
    for &sample_idx in &png_samples {
        render_step(scene, kind, sample_idx + 1);
        let (bytes, ms) = encode_png_baseline(scene.view());
        png_bytes_sum += bytes;
        png_ms_sum += ms;
    }
    let count = png_samples.len() as f64;
    ((png_bytes_sum as f64) / count, png_ms_sum / count)
}

fn record_plan_stats(stats: &mut BenchAccum, plan: FramePlan<'_>) -> bool {
    match plan {
        FramePlan::Idle => {
            stats.idle_frames += 1;
            false
        }
        FramePlan::Update(u) => {
            stats.total_blits += u.blits().len();
            stats.total_damage_tiles += u.damage_tile_count();
            stats.total_settle_tiles += u.settle_refine_count();
            if u.video_regions().is_empty() {
                false
            } else {
                stats.video_routed_frames += 1;
                true
            }
        }
    }
}

fn verify_frame_pixels(
    compositor: &Compositor,
    scene: &DesktopScene,
    has_video_regions: bool,
) -> usize {
    if has_video_regions {
        let vr = scene.video_pane_rect();
        let fb = compositor.framebuffer();
        let rf = scene.pixels();
        let stride = (scene.width as usize) * BYTES_PER_PIXEL;
        let mut errors = 0usize;
        for y in 0..scene.height {
            for x in 0..scene.width {
                if !vr.contains_point(x, y) {
                    let off = (y as usize) * stride + (x as usize) * BYTES_PER_PIXEL;
                    if fb[off..off + 4] != rf[off..off + 4] {
                        errors += 1;
                    }
                }
            }
        }
        errors
    } else {
        compositor.pixel_diff_count(scene.pixels())
    }
}

#[derive(Debug, Clone, Copy)]
struct IdePalette {
    bg: [u8; 4],
    chrome: [u8; 4],
    tab_active: [u8; 4],
    border: [u8; 4],
    status: [u8; 4],
    gutter: [u8; 4],
    text: [u8; 4],
    kw: [u8; 4],
    ty: [u8; 4],
    str_lit: [u8; 4],
    cmt: [u8; 4],
    accent: [u8; 4],
}

impl IdePalette {
    const fn new(format: PixelFormat) -> Self {
        Self {
            bg: format.pack_rgba(0x1E, 0x1E, 0x2E, 255),
            chrome: format.pack_rgba(0x18, 0x18, 0x25, 255),
            tab_active: format.pack_rgba(0x28, 0x2A, 0x3E, 255),
            border: format.pack_rgba(0x31, 0x32, 0x44, 255),
            status: format.pack_rgba(0x11, 0x11, 0x1B, 255),
            gutter: format.pack_rgba(0x6C, 0x70, 0x86, 255),
            text: format.pack_rgba(0xCD, 0xD6, 0xF4, 255),
            kw: format.pack_rgba(0xCB, 0xA6, 0xF7, 255),
            ty: format.pack_rgba(0xF9, 0xE2, 0xAF, 255),
            str_lit: format.pack_rgba(0xA6, 0xE3, 0xA1, 255),
            cmt: format.pack_rgba(0x7F, 0x84, 0x9C, 255),
            accent: format.pack_rgba(0x89, 0xB4, 0xFA, 255),
        }
    }
}

fn render_step(scene: &mut DesktopScene, kind: WorkloadKind, step: usize) {
    let s = scene.scale;
    match kind {
        WorkloadKind::StaticIde => {
            scene.render_ide(0, 0, true, None, None);
        }
        WorkloadKind::ScrollIde60Fps => {
            scene.render_ide((step as u32) * 4 * s, 0, false, None, None);
        }
        WorkloadKind::ScrollIde120Fps => {
            scene.render_ide((step as u32) * 2 * s, 0, false, None, None);
        }
        WorkloadKind::FastScrollIde60Fps => {
            scene.render_ide((step as u32) * 16 * s, 0, false, None, None);
        }
        WorkloadKind::TypingAndPopup => {
            let typed = step / 4;
            let caret = (step / 15).is_multiple_of(2);
            let popup = if (18..48).contains(&step) {
                Some((step - 18) / 8 % 6)
            } else {
                None
            };
            scene.render_ide(0, typed, caret, popup, None);
        }
        WorkloadKind::EmbeddedVideoInIde => {
            // Play animated high-entropy video for frames 0..=40, then pause for frames 41..
            let vf = if step <= 40 { step as u32 } else { 40 };
            scene.render_ide(0, 0, false, None, Some(vf));
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Tok {
    Kw,
    Ty,
    Str,
    Cmt,
    Text,
}

const CODE_LINES: &[&[(&str, Tok)]] = &[
    &[(
        "// Phase 4 Hybrid Desktop Streaming Engine (USP v1)",
        Tok::Cmt,
    )],
    &[
        ("pub fn ", Tok::Kw),
        ("rgb_to_ycocg_r", Tok::Text),
        ("(r: ", Tok::Text),
        ("u8", Tok::Ty),
        (", g: ", Tok::Text),
        ("u8", Tok::Ty),
        (", b: ", Tok::Text),
        ("u8", Tok::Ty),
        (") -> (", Tok::Text),
        ("u8", Tok::Ty),
        (", ", Tok::Text),
        ("i16", Tok::Ty),
        (", ", Tok::Text),
        ("i16", Tok::Ty),
        (") {", Tok::Text),
    ],
    &[
        ("    let ", Tok::Kw),
        ("co = (r as ", Tok::Text),
        ("i16", Tok::Ty),
        (") - (b as ", Tok::Text),
        ("i16", Tok::Ty),
        (");", Tok::Text),
    ],
    &[
        ("    let ", Tok::Kw),
        ("t = (b as ", Tok::Text),
        ("i16", Tok::Ty),
        (") + (co >> 1);", Tok::Text),
    ],
    &[
        ("    let ", Tok::Kw),
        ("cg = (g as ", Tok::Text),
        ("i16", Tok::Ty),
        (") - t;", Tok::Text),
    ],
    &[("    let ", Tok::Kw), ("y = t + (cg >> 1);", Tok::Text)],
    &[
        ("    (y as ", Tok::Text),
        ("u8", Tok::Ty),
        (", co, cg)", Tok::Text),
    ],
    &[("}", Tok::Text)],
    &[("", Tok::Text)],
    &[
        ("impl ", Tok::Kw),
        ("ScrollDetector", Tok::Ty),
        (" {", Tok::Text),
    ],
    &[
        ("    pub fn ", Tok::Kw),
        ("detect", Tok::Text),
        ("(&mut self, prev: ", Tok::Text),
        ("FrameView", Tok::Ty),
        (", curr: ", Tok::Text),
        ("FrameView", Tok::Ty),
        (") {", Tok::Text),
    ],
    &[(
        "        // Fast rolling row-hash band matching in < 1 ms at 1080p/4K",
        Tok::Cmt,
    )],
    &[
        ("        let ", Tok::Kw),
        ("bounds = grid.dirty_bounding_rect();", Tok::Text),
    ],
    &[
        ("        if ", Tok::Kw),
        ("let ", Tok::Kw),
        ("Some", Tok::Ty),
        ("(dy) = self.vote_vertical_delta(prev, curr) {", Tok::Text),
    ],
    &[(
        "            self.emit_verified_blit(bounds, dy);",
        Tok::Text,
    )],
    &[("        }", Tok::Text)],
    &[("    }", Tok::Text)],
    &[("}", Tok::Text)],
    &[
        ("const ", Tok::Kw),
        ("BANNER: &", Tok::Text),
        ("str", Tok::Ty),
        (" = ", Tok::Text),
        ("\"Zero-byte static idle + 16B BlitOp\";", Tok::Str),
    ],
    &[
        ("pub struct ", Tok::Kw),
        ("Compositor", Tok::Ty),
        (" { width: ", Tok::Text),
        ("u32", Tok::Ty),
        (", height: ", Tok::Text),
        ("u32", Tok::Ty),
        (" }", Tok::Text),
    ],
];

fn format_line_num(n: u32) -> String {
    format!("{n:4}")
}

/// Crisp embedded 8x8 bitmap glyph table for printable ASCII characters.
/// Provides genuine razor-sharp monospace letterforms with zero external font files.
const fn glyph_8x8(ch: u8) -> [u8; 8] {
    match ch {
        b'A' | b'a' => [0x00, 0x3C, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x00],
        b'B' | b'b' => [0x00, 0x7C, 0x66, 0x7C, 0x66, 0x66, 0x7C, 0x00],
        b'C' | b'c' => [0x00, 0x3C, 0x66, 0x60, 0x60, 0x66, 0x3C, 0x00],
        b'D' | b'd' => [0x00, 0x78, 0x6C, 0x66, 0x66, 0x6C, 0x78, 0x00],
        b'E' | b'e' => [0x00, 0x7E, 0x60, 0x7C, 0x60, 0x60, 0x7E, 0x00],
        b'F' | b'f' => [0x00, 0x7E, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x00],
        b'G' | b'g' => [0x00, 0x3C, 0x60, 0x6E, 0x66, 0x66, 0x3C, 0x00],
        b'H' | b'h' => [0x00, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00],
        b'I' | b'i' => [0x00, 0x3C, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        b'J' | b'j' => [0x00, 0x1E, 0x0C, 0x0C, 0x0C, 0x6C, 0x38, 0x00],
        b'K' | b'k' => [0x00, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0x66, 0x00],
        b'L' | b'l' => [0x00, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7E, 0x00],
        b'M' | b'm' => [0x00, 0x63, 0x77, 0x7F, 0x6B, 0x63, 0x63, 0x00],
        b'N' | b'n' => [0x00, 0x66, 0x76, 0x7E, 0x6E, 0x66, 0x66, 0x00],
        b'O' | b'o' => [0x00, 0x3C, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        b'P' | b'p' => [0x00, 0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x00],
        b'Q' | b'q' => [0x00, 0x3C, 0x66, 0x66, 0x6A, 0x6C, 0x36, 0x00],
        b'R' | b'r' => [0x00, 0x7C, 0x66, 0x66, 0x7C, 0x6C, 0x66, 0x00],
        b'S' | b's' => [0x00, 0x3C, 0x60, 0x3C, 0x06, 0x66, 0x3C, 0x00],
        b'T' | b't' => [0x00, 0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00],
        b'U' | b'u' => [0x00, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        b'V' | b'v' => [0x00, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00],
        b'W' | b'w' => [0x00, 0x63, 0x63, 0x6B, 0x7F, 0x77, 0x63, 0x00],
        b'X' | b'x' => [0x00, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x66, 0x00],
        b'Y' | b'y' => [0x00, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x18, 0x00],
        b'Z' | b'z' => [0x00, 0x7E, 0x0C, 0x18, 0x30, 0x60, 0x7E, 0x00],
        b'0' => [0x00, 0x3C, 0x66, 0x6E, 0x76, 0x66, 0x3C, 0x00],
        b'1' => [0x00, 0x18, 0x38, 0x18, 0x18, 0x18, 0x7E, 0x00],
        b'2' => [0x00, 0x3C, 0x66, 0x0C, 0x18, 0x30, 0x7E, 0x00],
        b'3' => [0x00, 0x3C, 0x66, 0x1C, 0x06, 0x66, 0x3C, 0x00],
        b'4' => [0x00, 0x0C, 0x1C, 0x3C, 0x6C, 0x7E, 0x0C, 0x00],
        b'5' => [0x00, 0x7E, 0x60, 0x7C, 0x06, 0x66, 0x3C, 0x00],
        b'6' => [0x00, 0x3C, 0x60, 0x7C, 0x66, 0x66, 0x3C, 0x00],
        b'7' => [0x00, 0x7E, 0x06, 0x0C, 0x18, 0x30, 0x30, 0x00],
        b'8' => [0x00, 0x3C, 0x66, 0x3C, 0x66, 0x66, 0x3C, 0x00],
        b'9' => [0x00, 0x3C, 0x66, 0x3E, 0x06, 0x0C, 0x38, 0x00],
        b'(' => [0x00, 0x0C, 0x18, 0x30, 0x30, 0x18, 0x0C, 0x00],
        b')' => [0x00, 0x30, 0x18, 0x0C, 0x0C, 0x18, 0x30, 0x00],
        b'{' => [0x00, 0x0E, 0x18, 0x30, 0x18, 0x18, 0x0E, 0x00],
        b'}' => [0x00, 0x70, 0x18, 0x0C, 0x18, 0x18, 0x70, 0x00],
        b'<' => [0x00, 0x0C, 0x18, 0x30, 0x18, 0x0C, 0x00, 0x00],
        b'>' => [0x00, 0x30, 0x18, 0x0C, 0x18, 0x30, 0x00, 0x00],
        b'/' => [0x00, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x00, 0x00],
        b':' => [0x00, 0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00],
        b';' => [0x00, 0x00, 0x18, 0x18, 0x00, 0x18, 0x30, 0x00],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x30, 0x00],
        b'-' => [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7E, 0x00],
        b'+' => [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00],
        b'=' => [0x00, 0x00, 0x7E, 0x00, 0x7E, 0x00, 0x00, 0x00],
        b'*' => [0x00, 0x66, 0x3C, 0x7E, 0x3C, 0x66, 0x00, 0x00],
        b'&' => [0x00, 0x38, 0x6C, 0x38, 0x76, 0x6C, 0x3A, 0x00],
        b'"' => [0x00, 0x66, 0x66, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'!' => [0x00, 0x18, 0x18, 0x18, 0x18, 0x00, 0x18, 0x00],
        _ => [0x00; 8],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print_report(r: &WorkloadReport) {
        println!(
            "[unbezel-stream-hybrid] {:?} {}x{} @ {}fps ({} steady frames):\n  \
             hybrid = {:.1} B/frame ({:.1} kbps) | 20Mbps = {:.1} B/frame | PNG = {:.1} B/frame ({:.2} ms/frame)\n  \
             reduction: {:.1}x vs 20Mbps | {:.1}x vs PNG | idle={} blits={} damage_tiles={} settle={} video_frames={}\n  \
             latency: encode={:.3} ms/frame | decode={:.3} ms/frame | pixel_errors={}",
            r.kind,
            r.width,
            r.height,
            r.fps,
            r.steady_frames,
            r.avg_wire_bytes,
            r.avg_hybrid_kbps,
            r.video_baseline_bytes,
            r.png_baseline_bytes,
            r.avg_png_encode_ms,
            r.reduction_vs_20mbps,
            r.reduction_vs_png,
            r.idle_frames,
            r.total_blits,
            r.total_damage_tiles,
            r.total_settle_tiles,
            r.video_routed_frames,
            r.avg_encode_ms,
            r.avg_decode_ms,
            r.total_pixel_errors,
        );
    }

    #[test]
    fn static_ide_produces_zero_bytes_1080p_and_4k() {
        for (w, h) in [(1920, 1080), (3840, 2160)] {
            let r = run_workload_benchmark(WorkloadKind::StaticIde, w, h, 30);
            print_report(&r);
            assert_eq!(r.idle_frames, 30);
            assert_eq!(r.avg_wire_bytes, 0.0);
            assert_eq!(r.total_pixel_errors, 0);
        }
    }

    #[test]
    fn scrolling_ide_1080p_and_4k_bit_exact_and_100x_savings() {
        let r60 = run_workload_benchmark(WorkloadKind::ScrollIde60Fps, 1920, 1080, 60);
        print_report(&r60);
        assert_eq!(
            r60.total_pixel_errors, 0,
            "1080p 60fps scroll must be bit-exact"
        );
        assert!(
            r60.total_blits >= 50,
            "expected scroll blits, got {}",
            r60.total_blits
        );
        assert!(
            r60.reduction_vs_20mbps >= 100.0,
            "expected >= 100x vs 20Mbps, got {:.1}x",
            r60.reduction_vs_20mbps
        );
        assert!(
            r60.reduction_vs_png >= 100.0,
            "expected >= 100x vs PNG, got {:.1}x",
            r60.reduction_vs_png
        );

        let r120 = run_workload_benchmark(WorkloadKind::ScrollIde120Fps, 1920, 1080, 60);
        print_report(&r120);
        assert_eq!(
            r120.total_pixel_errors, 0,
            "1080p 120fps scroll must be bit-exact"
        );
        assert!(
            r120.reduction_vs_20mbps >= 100.0,
            "expected >= 100x vs 20Mbps @ 120fps, got {:.1}x",
            r120.reduction_vs_20mbps
        );
        assert!(
            r120.reduction_vs_png >= 100.0,
            "expected >= 100x vs PNG @ 120fps, got {:.1}x",
            r120.reduction_vs_png
        );

        let r4k = run_workload_benchmark(WorkloadKind::ScrollIde60Fps, 3840, 2160, 24);
        print_report(&r4k);
        assert_eq!(
            r4k.total_pixel_errors, 0,
            "4K 60fps scroll must be bit-exact"
        );
        assert!(
            r4k.total_blits >= 20,
            "expected 4K scroll blits, got {}",
            r4k.total_blits
        );
        assert!(
            r4k.reduction_vs_20mbps >= 100.0,
            "expected >= 100x vs 4K 20Mbps, got {:.1}x",
            r4k.reduction_vs_20mbps
        );
        assert!(
            r4k.reduction_vs_png >= 100.0,
            "expected >= 100x vs 4K PNG, got {:.1}x",
            r4k.reduction_vs_png
        );
    }

    #[test]
    fn fast_scroll_and_typing_popup_bit_exact() {
        let fast = run_workload_benchmark(WorkloadKind::FastScrollIde60Fps, 1920, 1080, 40);
        print_report(&fast);
        assert_eq!(fast.total_pixel_errors, 0);
        assert!(fast.total_blits >= 35);

        let typing = run_workload_benchmark(WorkloadKind::TypingAndPopup, 1920, 1080, 60);
        print_report(&typing);
        assert_eq!(typing.total_pixel_errors, 0);
        assert!(typing.reduction_vs_20mbps >= 100.0);
        assert!(typing.reduction_vs_png >= 100.0);
    }

    #[test]
    fn embedded_video_in_ide_routes_motion_and_settle_refines_bit_exact() {
        let r = run_workload_benchmark(WorkloadKind::EmbeddedVideoInIde, 1920, 1080, 48);
        print_report(&r);
        assert_eq!(
            r.total_pixel_errors, 0,
            "TextUi chrome & post-settle frame must be bit-exact"
        );
        assert!(
            r.video_routed_frames >= 30,
            "expected video pane routed to MotionVideo, got {} frames",
            r.video_routed_frames
        );
        assert!(
            r.total_settle_tiles > 0,
            "expected automatic 1-frame SettleRefine tiles when video pauses"
        );
        assert!(
            r.idle_frames >= 5,
            "expected zero-byte Idle frames after settle refinement, got {}",
            r.idle_frames
        );
    }

    #[test]
    fn scroll_detector_standalone_sub_millisecond_1080p_and_4k() {
        use crate::scroll::{ScrollConfig, ScrollDetector};
        use crate::tile::TileGrid;

        for (w, h, dy) in [(1920u32, 1080u32, 4u32), (3840, 2160, 8)] {
            let mut prev_scene = DesktopScene::new(w, h, PixelFormat::Bgra8);
            let mut curr_scene = DesktopScene::new(w, h, PixelFormat::Bgra8);
            prev_scene.render_ide(64, 0, false, None, None);
            curr_scene.render_ide(64 + dy, 0, false, None, None);

            let prev_view = prev_scene.view();
            let curr_view = curr_scene.view();
            let mut grid = TileGrid::new(w, h, 64).unwrap();
            let mut detector = ScrollDetector::new(w, h, ScrollConfig::default());

            // Compute initial dirty tile set once, then benchmark pure ScrollDetector::detect.
            grid.diff_frame(prev_view).unwrap();
            grid.diff_frame(curr_view).unwrap();
            let saved_dirty = grid.dirty_flags().to_vec();

            let iters = 30usize;
            let mut samples_ms = Vec::with_capacity(iters);
            for _ in 0..iters {
                grid.dirty_flags_mut().copy_from_slice(&saved_dirty);
                grid.rebuild_dirty_list();
                let t0 = Instant::now();
                detector.detect(black_box(prev_view), black_box(curr_view), &mut grid);
                samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(detector.planned_blits().len(), 1);
                assert_eq!(detector.planned_blits()[0].op.dy(), -(dy.cast_signed()));
            }
            samples_ms.sort_by(f64::total_cmp);
            let avg_ms = samples_ms.iter().sum::<f64>() / (iters as f64);
            let p50_ms = samples_ms[iters / 2];
            let min_ms = samples_ms[0];
            println!(
                "[unbezel-stream-hybrid] ScrollDetector::detect {w}x{h}: p50={p50_ms:.3} ms | avg={avg_ms:.3} ms | min={min_ms:.3} ms"
            );
            // Guard against algorithmic regression in release builds while remaining robust
            // under parallel test contention.
            #[cfg(not(debug_assertions))]
            {
                let budget_ms = if w <= 1920 { 1.0 } else { 5.0 };
                assert!(
                    p50_ms < budget_ms,
                    "ScrollDetector::detect p50 at {w}x{h} took {p50_ms:.3} ms (budget < {budget_ms:.1} ms)"
                );
            }
        }
    }

    #[test]
    fn os_move_rect_hints_and_scroll_with_overlay_popup_bit_exact() {
        use crate::scroll::MoveRect;

        let w = 1920u32;
        let h = 1080u32;
        let mut scene = DesktopScene::new(w, h, PixelFormat::Rgba8);
        let mut encoder = HybridEncoder::new(
            w,
            h,
            PixelFormat::Rgba8,
            HybridConfig {
                tile_size: 32,
                ..HybridConfig::default()
            },
        )
        .unwrap();
        let mut compositor = Compositor::new(w, h, PixelFormat::Rgba8).unwrap();

        // Start scrolled down with an autocomplete popup floating ON TOP of the editor!
        scene.render_ide(120, 0, false, Some(2), None);
        let p0 = encoder.encode_frame(scene.view(), &[]).unwrap();
        apply_frame_plan(&mut compositor, p0).unwrap();
        assert_eq!(compositor.pixel_diff_count(scene.pixels()), 0);

        // Scroll downward (dy = +12, scroll_y decreases) WITH floating popup staying stationary!
        let ed = scene.editor_rect();
        for step in 1..=6u32 {
            let scroll_y = 120 - step * 12;
            scene.render_ide(scroll_y, 0, false, Some(2), None);
            // Alternate between OS DXGI MoveRect hints and automatic scroll detection.
            let hints = if step % 2 == 1 {
                vec![MoveRect::new(
                    ed.x,
                    ed.y,
                    ed.x,
                    ed.y + 12,
                    ed.width,
                    ed.height - 12,
                )]
            } else {
                Vec::new()
            };
            let plan = encoder.encode_frame(scene.view(), &hints).unwrap();
            apply_frame_plan(&mut compositor, plan).unwrap();
            assert_eq!(
                compositor.pixel_diff_count(scene.pixels()),
                0,
                "bit-exact mismatch on downward scroll + stationary overlay step {step}"
            );
        }
    }

    #[test]
    fn predictive_ycocg_r_mode_and_double_buffered_zero_copy_bench() {
        use crate::codec::CodecModePreference;

        let w = 1920u32;
        let h = 1080u32;
        let mut buf_a = DesktopScene::new(w, h, PixelFormat::Bgra8);
        let mut buf_b = DesktopScene::new(w, h, PixelFormat::Bgra8);
        let mut enc_pred = HybridEncoder::new(
            w,
            h,
            PixelFormat::Bgra8,
            HybridConfig {
                codec_mode: CodecModePreference::ForcePredictiveYCoCgR,
                ..HybridConfig::default()
            },
        )
        .unwrap();
        let mut comp = Compositor::new(w, h, PixelFormat::Bgra8).unwrap();

        buf_a.render_ide(0, 0, false, None, None);
        let p0 = enc_pred
            .encode_frame_with_prev(None, buf_a.view(), &[])
            .unwrap();
        apply_frame_plan(&mut comp, p0).unwrap();
        assert_eq!(comp.pixel_diff_count(buf_a.pixels()), 0);

        let mut enc_secs = 0.0f64;
        let mut dec_secs = 0.0f64;
        let mut wire_sum = 0usize;
        let frames = 20usize;
        for step in 1..=frames {
            let (prev_scene, curr_scene) = if step % 2 == 1 {
                buf_b.render_ide((step as u32) * 4, 0, false, None, None);
                (&buf_a, &buf_b)
            } else {
                buf_a.render_ide((step as u32) * 4, 0, false, None, None);
                (&buf_b, &buf_a)
            };
            let t0 = Instant::now();
            let plan = enc_pred
                .encode_frame_with_prev(
                    Some(black_box(prev_scene.view())),
                    black_box(curr_scene.view()),
                    &[],
                )
                .unwrap();
            enc_secs += t0.elapsed().as_secs_f64();
            wire_sum += black_box(plan.wire_bytes());

            let t1 = Instant::now();
            apply_frame_plan(&mut comp, black_box(plan)).unwrap();
            dec_secs += t1.elapsed().as_secs_f64();
            assert_eq!(comp.pixel_diff_count(curr_scene.pixels()), 0);
        }
        println!(
            "[unbezel-stream-hybrid] Double-Buffered ForcePredictiveYCoCgR 1920x1080 scroll: \
             avg_wire={:.1} B/frame | encode={:.3} ms/frame | decode={:.3} ms/frame | pixel_errors=0",
            (wire_sum as f64) / (frames as f64),
            (enc_secs * 1000.0) / (frames as f64),
            (dec_secs * 1000.0) / (frames as f64),
        );
    }

    #[test]
    fn pure_lossless_mode_immediate_idle_after_high_entropy_motion() {
        let w = 1920u32;
        let h = 1080u32;
        let mut scene = DesktopScene::new(w, h, PixelFormat::Bgra8);
        let mut encoder = HybridEncoder::new(
            w,
            h,
            PixelFormat::Bgra8,
            HybridConfig {
                enable_video_routing: false,
                ..HybridConfig::default()
            },
        )
        .unwrap();
        let mut compositor = Compositor::new(w, h, PixelFormat::Bgra8).unwrap();

        // Animate high-entropy embedded video pane for 6 frames (> motion_streak_threshold=3).
        for step in 0..=6u32 {
            scene.render_ide(0, 0, false, None, Some(step));
            let plan = encoder.encode_frame(scene.view(), &[]).unwrap();
            match plan {
                FramePlan::Idle => panic!("animated frame {step} should not be idle"),
                FramePlan::Update(u) => {
                    assert!(
                        u.video_regions().is_empty(),
                        "enable_video_routing=false must never emit video_regions"
                    );
                    assert_eq!(
                        u.settle_refine_count(),
                        0,
                        "enable_video_routing=false must never emit SettleRefine"
                    );
                }
            }
            apply_frame_plan(&mut compositor, plan).unwrap();
            assert_eq!(
                compositor.pixel_diff_count(scene.pixels()),
                0,
                "pure lossless frame {step} must be 100% bit-exact"
            );
        }

        // First stationary frame immediately after high-entropy motion stops MUST emit
        // FramePlan::Idle (0 bytes), with zero spurious SettleRefine tiles!
        let idle_plan = encoder.encode_frame(scene.view(), &[]).unwrap();
        assert!(
            idle_plan.is_idle(),
            "first stationary frame in pure lossless mode must be FramePlan::Idle"
        );
        assert_eq!(idle_plan.wire_bytes(), 0);
        apply_frame_plan(&mut compositor, idle_plan).unwrap();
        assert_eq!(compositor.pixel_diff_count(scene.pixels()), 0);
    }

    #[test]
    fn steady_state_zero_buffer_reallocations() {
        let w = 1920u32;
        let h = 1080u32;
        let mut scene = DesktopScene::new(w, h, PixelFormat::Bgra8);
        let mut encoder =
            HybridEncoder::new(w, h, PixelFormat::Bgra8, HybridConfig::default()).unwrap();
        let mut compositor = Compositor::new(w, h, PixelFormat::Bgra8).unwrap();

        // Warmup frame 0 + frame 1.
        scene.render_ide(0, 0, true, None, None);
        let p0 = encoder.encode_frame(scene.view(), &[]).unwrap();
        apply_frame_plan(&mut compositor, p0).unwrap();

        scene.render_ide(4, 0, false, None, None);
        let p1 = encoder.encode_frame(scene.view(), &[]).unwrap();
        apply_frame_plan(&mut compositor, p1).unwrap();

        let snap_before = encoder.buffer_snapshot();
        for step in 2..=30u32 {
            scene.render_ide(step * 4, 0, false, None, None);
            let plan = encoder.encode_frame(scene.view(), &[]).unwrap();
            apply_frame_plan(&mut compositor, plan).unwrap();
            assert_eq!(compositor.pixel_diff_count(scene.pixels()), 0);
        }
        let snap_after = encoder.buffer_snapshot();
        assert_eq!(
            snap_before, snap_after,
            "steady-state encoder buffers must never reallocate"
        );
    }
}
