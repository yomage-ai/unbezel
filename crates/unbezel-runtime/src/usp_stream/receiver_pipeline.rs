//! Modular USP receiver pipeline (`ReceiverPipeline`), warm hardware decoder cache, zero-copy
//! GPU surface presentation, and off-UI-thread pooled RGBA8 scaling (`RgbaScaleScratch`,
//! `RgbaFramePool`).
//!
//! `ReceiverPipeline` reads its presentation mode exclusively via a session-scoped
//! [`ViewerPresentationReader`] without touching process-global statics directly, and decomposes
//! packet reception, desktop/video surface preparation, audio/cursor routing, stall detection,
//! and telemetry reporting into focused functions.

use std::{
    sync::{
        Arc, Condvar,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use tokio::sync::mpsc;
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::{DeviceId, DisplaySpec};
use unbezel_stream::{
    BitDepth, ChromaFormat, CodecMode, LinkProfile, ReceivedFrame, ReceiverConfig, StreamError,
    StreamMode, UspReceiver, wire_to_bit_depth, wire_to_chroma, wire_to_video_codec,
};
use unbezel_stream_hw::{
    AudioRenderSink, CpuFrameSurface, DecodeConfig, HardwareCursorOverlay, HardwareVideoDecoder,
    HwResult, HybridOverlayInput, NullAudioRenderSink, PixelFormat, create_hardware_audio_renderer,
    create_hardware_decoder, monotonic_now_us,
};
use unbezel_stream_transport::TransportKind;

use crate::{
    hub::HubNotification,
    log_store::UnbezelLogStore,
    telemetry::{TraceEventKind, UspDiagnosticsRegistry, UspSecondSample},
};

use super::{
    presentation::{
        UspViewerPresentation, ViewerPresentationReader, remove_usp_viewer_presentation_slot,
        resolve_viewer_scale_target,
    },
    types::{
        FinishFlagGuard, MAX_CONSECUTIVE_STREAM_ERRORS, RECEIVER_DECODER_CACHE_TTL,
        StreamTelemetrySnapshot, TELEMETRY_INTERVAL, UspCaptureMode, UspCursorShapeRgba,
        UspCursorUpdate, UspDecodedFrame, WAN_RELAY_FEC_MAX_OVERHEAD_RATIO,
        WAN_RELAY_FEC_MAX_PARITY_M, WAN_RELAY_INITIAL_BITRATE_BPS, WAN_RELAY_MAX_BITRATE_BPS,
        WAN_RELAY_MIN_BITRATE_BPS, WAN_RELAY_REORDER_WINDOW, WorkerCountGuard,
        compute_external_encoded_dimensions, is_fatal_stream_error, local_viewer_usp_capabilities,
        stream_mode_label,
    },
    worker_stop::WorkerStop,
};

/// Pixel threshold above which background CPU scaling parallelizes across persistent workers.
const PARALLEL_SCALE_MIN_PIXELS: usize = 512 * 1024;
/// Maximum background worker threads spawned by [`RgbaScaleScratch`]'s persistent pool
/// (`cap = 6` total threads minus the calling thread).
pub(super) const MAX_SCALE_WORKERS: usize = 5;
/// Maximum flushed receiver hardware decoders retained warm for instant reopen across concurrent
/// heterogeneous monitors (e.g. Phone Drawer on Monitor A + `FullDisplay` on Monitor B).
pub(super) const MAX_CACHED_RECEIVER_DECODERS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DecoderCacheKey {
    pub(super) mode: StreamMode,
    pub(super) codec: CodecMode,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) chroma: ChromaFormat,
    pub(super) bit_depth: BitDepth,
    pub(super) hdr: bool,
}

pub(super) struct CachedReceiverDecoder {
    key: DecoderCacheKey,
    decoder: Box<dyn HardwareVideoDecoder>,
    cached_at: Instant,
}

pub(super) type ReceiverDecoderCache = Arc<OrderedMutex<Vec<CachedReceiverDecoder>>>;

pub(super) struct PrebuiltReceiverDecoder {
    pub(super) key: DecoderCacheKey,
    pub(super) handle: JoinHandle<Result<Option<Box<dyn HardwareVideoDecoder>>, String>>,
}

pub(super) type AcquiredReceiverDecoder = (Option<Box<dyn HardwareVideoDecoder>>, &'static str);

/// Decides whether a receiver inter-frame interval represents a real stutter (`rx_frame_stall`)
/// rather than an intentional `Video -> Desktop/SettleRefine` stationary debounce window
/// (`WAN_RELAY_SETTLE_DELAY_FRAMES = 6` / `PRODUCTION_SETTLE_DELAY_FRAMES = 10`, ~100–220 ms).
pub(super) const fn should_trigger_rx_frame_stall(
    frame_interval_us: u64,
    recent_active_rx_frames: u32,
    last_visual_from_desktop: bool,
    visual_from_desktop: bool,
) -> bool {
    if recent_active_rx_frames < 5 || frame_interval_us >= 2_000_000 {
        return false;
    }
    let is_video_to_settle_transition = !last_visual_from_desktop && visual_from_desktop;
    if is_video_to_settle_transition {
        frame_interval_us >= 300_000
    } else {
        frame_interval_us >= 120_000
    }
}

/// Tunes receiver congestion detector and reordering tolerance for relayed/WAN circuits so
/// normal 10–40 ms public-internet jitter and multi-frame proxy reordering do not trigger
/// false `CONGESTION_WARNING` feedback or inflated loss rates.
pub(super) fn configure_wan_relay_receiver(cfg: &mut ReceiverConfig) {
    cfg.cc.profile = LinkProfile::WanRelay;
    cfg.cc.initial_bitrate_bps = WAN_RELAY_INITIAL_BITRATE_BPS;
    cfg.cc.min_bitrate_bps = WAN_RELAY_MIN_BITRATE_BPS;
    cfg.cc.max_bitrate_bps = WAN_RELAY_MAX_BITRATE_BPS;
    cfg.cc.control_interval_us = 100_000;
    cfg.cc.loss_tracker.reorder_window = WAN_RELAY_REORDER_WINDOW;
    cfg.cc.loss_tracker.max_overhead_ratio = WAN_RELAY_FEC_MAX_OVERHEAD_RATIO;
    cfg.cc.loss_tracker.max_parity_m = WAN_RELAY_FEC_MAX_PARITY_M;
}

pub(super) fn build_audio_render_sink(
    mode: UspCaptureMode,
    enable_audio: bool,
) -> Option<Box<dyn AudioRenderSink>> {
    if !enable_audio {
        return None;
    }
    let mut sink: Box<dyn AudioRenderSink> = match mode {
        UspCaptureMode::Synthetic => Box::new(NullAudioRenderSink::new()),
        UspCaptureMode::Native | UspCaptureMode::PlatformScreenCapture => {
            create_hardware_audio_renderer()
                .unwrap_or_else(|_| Box::new(NullAudioRenderSink::new()))
        }
    };
    if sink.start().is_ok() {
        Some(sink)
    } else {
        let mut fallback = NullAudioRenderSink::new();
        let _ = fallback.start();
        Some(Box::new(fallback))
    }
}

pub(super) fn build_receiver_decoder(
    mode: StreamMode,
    selected_codec: CodecMode,
    width: u32,
    height: u32,
    chroma: ChromaFormat,
    bit_depth: BitDepth,
    hdr: bool,
) -> Result<Option<Box<dyn HardwareVideoDecoder>>, String> {
    if mode == StreamMode::SharpDesktop || selected_codec == CodecMode::YCoCgRLossless {
        return Ok(None);
    }
    let Some(codec) = wire_to_video_codec(selected_codec) else {
        return Ok(None);
    };
    let mut cfg = DecodeConfig::low_latency(width, height, codec);
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
    {
        cfg.output_format = if bit_depth == BitDepth::Bit10 || hdr {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        cfg.output_format = PixelFormat::Bgra8;
    }
    cfg.chroma_format = wire_to_chroma(chroma);
    cfg.bit_depth = wire_to_bit_depth(bit_depth);
    cfg.hdr = hdr;
    create_hardware_decoder(cfg)
        .map(Some)
        .map_err(|e| format!("hardware video decoder unavailable for {codec:?}: {e}"))
}

pub(super) fn predict_receiver_decoder_key(
    mode: StreamMode,
    selected_display: DisplaySpec,
    offered_w: u32,
    offered_h: u32,
    target_is_phone: bool,
) -> Option<DecoderCacheKey> {
    if mode == StreamMode::SharpDesktop {
        return None;
    }
    if target_is_phone {
        let offer_max_dim = offered_w.max(offered_h);
        let (pred_w, pred_h, _, _) =
            compute_external_encoded_dimensions(selected_display, offer_max_dim);
        return Some(DecoderCacheKey {
            mode: StreamMode::UltraLowLatencyVideo,
            codec: CodecMode::H264,
            width: pred_w,
            height: pred_h,
            chroma: ChromaFormat::Yuv420,
            bit_depth: BitDepth::Bit8,
            hdr: false,
        });
    }
    let viewer_caps = local_viewer_usp_capabilities();
    let preferred_codec = viewer_caps
        .supported_codecs
        .into_iter()
        .find(|c| wire_to_video_codec(*c).is_some())?;
    let predicted_chroma = if preferred_codec == CodecMode::Hevc {
        viewer_caps
            .supported_chroma_formats
            .first()
            .copied()
            .unwrap_or(ChromaFormat::Yuv420)
    } else {
        ChromaFormat::Yuv420
    };
    Some(DecoderCacheKey {
        mode,
        codec: preferred_codec,
        width: offered_w,
        height: offered_h,
        chroma: predicted_chroma,
        bit_depth: BitDepth::Bit8,
        hdr: false,
    })
}

pub(super) fn has_cached_decoder(cache: &ReceiverDecoderCache, key: DecoderCacheKey) -> bool {
    let Ok(guard) = cache.lock() else {
        return false;
    };
    guard
        .iter()
        .any(|entry| entry.key == key && entry.cached_at.elapsed() < RECEIVER_DECODER_CACHE_TTL)
}

fn take_cached_decoder(
    cache: &ReceiverDecoderCache,
    key: DecoderCacheKey,
) -> Option<Box<dyn HardwareVideoDecoder>> {
    let mut expired = Vec::new();
    let found = {
        let mut guard = cache.lock().ok()?;
        let mut idx = 0;
        while idx < guard.len() {
            if guard[idx].cached_at.elapsed() >= RECEIVER_DECODER_CACHE_TTL {
                expired.push(guard.swap_remove(idx));
            } else {
                idx += 1;
            }
        }
        guard
            .iter()
            .position(|entry| entry.key == key)
            .map(|pos| guard.remove(pos).decoder)
    };
    drop(expired);
    found
}

fn store_cached_decoder(
    cache: &ReceiverDecoderCache,
    key: DecoderCacheKey,
    decoder: Box<dyn HardwareVideoDecoder>,
) {
    let mut evicted = Vec::new();
    if let Ok(mut guard) = cache.lock() {
        let mut idx = 0;
        while idx < guard.len() {
            if guard[idx].cached_at.elapsed() >= RECEIVER_DECODER_CACHE_TTL || guard[idx].key == key
            {
                evicted.push(guard.swap_remove(idx));
            } else {
                idx += 1;
            }
        }
        while guard.len() >= MAX_CACHED_RECEIVER_DECODERS {
            evicted.push(guard.remove(0));
        }
        guard.push(CachedReceiverDecoder {
            key,
            decoder,
            cached_at: Instant::now(),
        });
    }
    drop(evicted);
}

pub(super) fn spawn_decoder_prebuild(key: DecoderCacheKey) -> Option<PrebuiltReceiverDecoder> {
    let handle = std::thread::Builder::new()
        .name("unbezel-usp-dec-prebuild".to_owned())
        .spawn(move || {
            build_receiver_decoder(
                key.mode,
                key.codec,
                key.width,
                key.height,
                key.chroma,
                key.bit_depth,
                key.hdr,
            )
        })
        .ok()?;
    Some(PrebuiltReceiverDecoder { key, handle })
}

pub(super) fn recycle_prebuilt_in_background(
    prebuilt: PrebuiltReceiverDecoder,
    cache: ReceiverDecoderCache,
) {
    let _ = std::thread::Builder::new()
        .name("unbezel-usp-dec-recycle".to_owned())
        .spawn(move || {
            if let Ok(Ok(Some(dec))) = prebuilt.handle.join() {
                store_cached_decoder(&cache, prebuilt.key, dec);
            }
        });
}

pub(super) fn acquire_receiver_decoder(
    key: DecoderCacheKey,
    prebuilt: Option<PrebuiltReceiverDecoder>,
    cache: &ReceiverDecoderCache,
) -> Result<AcquiredReceiverDecoder, String> {
    if key.mode == StreamMode::SharpDesktop || wire_to_video_codec(key.codec).is_none() {
        if let Some(pb) = prebuilt {
            recycle_prebuilt_in_background(pb, Arc::clone(cache));
        }
        return Ok((None, "none"));
    }
    if let Some(pb) = prebuilt {
        if pb.key == key {
            match pb.handle.join() {
                Ok(Ok(dec)) => return Ok((dec, "prebuilt")),
                Ok(Err(err)) => return Err(err),
                Err(_) => {}
            }
        } else {
            recycle_prebuilt_in_background(pb, Arc::clone(cache));
        }
    }
    if let Some(cached) = take_cached_decoder(cache, key) {
        return Ok((Some(cached), "cache_hit"));
    }
    let dec = build_receiver_decoder(
        key.mode,
        key.codec,
        key.width,
        key.height,
        key.chroma,
        key.bit_depth,
        key.hdr,
    )?;
    Ok((dec, "cold_build"))
}

fn bgra_to_rgba_alpha_arc(bgra: &[u8]) -> Arc<[u8]> {
    let usable_bytes = bgra.len() & !3;
    let mut arc: Arc<[u8]> = std::iter::repeat_n(0u8, usable_bytes).collect();
    if let Some(dst) = Arc::get_mut(&mut arc) {
        let (src_px, _) = bgra[..usable_bytes].as_chunks::<4>();
        let (dst_px, _) = dst.as_chunks_mut::<4>();
        for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
    arc
}

#[inline]
fn bgra_to_rgba_opaque_chunk(src: &[u8], dst: &mut [u8]) {
    let (src_px, _) = src.as_chunks::<4>();
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
        let px = u32::from_le_bytes(*s);
        let rgba = (px & 0x0000_FF00)
            | ((px & 0x00FF_0000) >> 16)
            | ((px & 0x0000_00FF) << 16)
            | 0xFF00_0000;
        *d = rgba.to_le_bytes();
    }
}

#[inline]
fn bgra_to_rgba_opaque_in_place_chunk(buf: &mut [u8]) {
    let (pxs, _) = buf.as_chunks_mut::<4>();
    for px in pxs {
        let v = u32::from_le_bytes(*px);
        let rgba =
            (v & 0x0000_FF00) | ((v & 0x00FF_0000) >> 16) | ((v & 0x0000_00FF) << 16) | 0xFF00_0000;
        *px = rgba.to_le_bytes();
    }
}

/// Copies bit-exact sharp 4:4:4 RGBA tiles (`mask[ty * cols + tx] == 0`) from `sharp_rgba`
/// onto `video_rgba` in-place so static UI/text outside active hardware video ROI regions stays
/// razor-sharp on CPU / non-Metal render paths.
#[allow(clippy::too_many_arguments)]
fn overlay_sharp_tiles_into_rgba(
    video_rgba: &mut [u8],
    sharp_rgba: &[u8],
    width: u32,
    height: u32,
    mask: &[u8],
    cols: u32,
    rows: u32,
    tile_size: u32,
) {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if video_rgba.len() < expected
        || sharp_rgba.len() < expected
        || tile_size == 0
        || mask.len() < (cols as usize).saturating_mul(rows as usize)
    {
        return;
    }
    let stride = (width as usize) * 4;
    for ty in 0..rows {
        let y0 = ty * tile_size;
        let y1 = y0.saturating_add(tile_size).min(height);
        for tx in 0..cols {
            let idx = (ty as usize) * (cols as usize) + (tx as usize);
            if mask[idx] != 0 {
                continue;
            }
            let x0 = tx * tile_size;
            let x1 = x0.saturating_add(tile_size).min(width);
            let row_bytes = ((x1 - x0) as usize) * 4;
            if row_bytes == 0 {
                continue;
            }
            let x_byte = (x0 as usize) * 4;
            for y in y0..y1 {
                let off = (y as usize) * stride + x_byte;
                video_rgba[off..off + row_bytes].copy_from_slice(&sharp_rgba[off..off + row_bytes]);
            }
        }
    }
}

/// Converts tightly packed BGRA8 pixels into opaque RGBA8 directly into `dst` in a single
/// auto-vectorizable pass without spawning per-frame OS threads.
pub fn bgra_to_rgba_opaque_into(src: &[u8], dst: &mut [u8]) {
    let usable_bytes = src.len().min(dst.len()) & !3;
    if usable_bytes == 0 {
        return;
    }
    bgra_to_rgba_opaque_chunk(&src[..usable_bytes], &mut dst[..usable_bytes]);
}

/// Converts tightly packed BGRA8 pixels to opaque RGBA8 in-place inside `buf` in a single
/// auto-vectorizable pass without spawning per-frame OS threads.
pub fn bgra_to_rgba_opaque_in_place(buf: &mut [u8]) {
    let usable_bytes = buf.len() & !3;
    if usable_bytes == 0 {
        return;
    }
    bgra_to_rgba_opaque_in_place_chunk(&mut buf[..usable_bytes]);
}

#[inline]
fn force_rgba_opaque_in_place(buf: &mut [u8]) {
    let (pxs, _) = buf.as_chunks_mut::<4>();
    for px in pxs {
        px[3] = 0xFF;
    }
}

/// Allocates a single `Arc<[u8]>` (no intermediate `Vec<u8>` copy) and converts BGRA8 into
/// opaque RGBA8 in one pass.
pub fn convert_bgra_to_rgba_opaque_arc(bgra: &[u8]) -> Arc<[u8]> {
    let usable_bytes = bgra.len() & !3;
    let mut arc: Arc<[u8]> = std::iter::repeat_n(0u8, usable_bytes).collect();
    if let Some(dst) = Arc::get_mut(&mut arc) {
        bgra_to_rgba_opaque_into(&bgra[..usable_bytes], dst);
    }
    arc
}

fn scale_stripe_threads(work_pixels: usize, dst_rows: usize) -> usize {
    if work_pixels < PARALLEL_SCALE_MIN_PIXELS || dst_rows < 64 {
        return 1;
    }
    let avail = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    let cap = if work_pixels >= 2560 * 1440 { 6 } else { 4 };
    avail.clamp(1, cap).min(dst_rows / 32).max(1)
}

#[derive(Debug, Clone, Copy)]
struct BilinearTap {
    i0: usize,
    i1: usize,
    w1: u16,
}

fn build_bilinear_taps(src_len: u32, dst_len: u32, out: &mut Vec<BilinearTap>) {
    out.clear();
    out.reserve(dst_len as usize);
    let src_u64 = u64::from(src_len);
    let dst_u64 = u64::from(dst_len);
    let max_fp = u64::from(src_len - 1) << 16;
    let denom = 2 * dst_u64;
    for d in 0..dst_u64 {
        let center = ((2 * d + 1) * src_u64 * 65_536) / denom;
        let sx_fp = center.saturating_sub(32_768).min(max_fp);
        let i0 = (sx_fp >> 16) as usize;
        let i1 = (i0 + 1).min((src_len - 1) as usize);
        let frac16 = (sx_fp & 0xFFFF) as u32;
        let w1 = ((frac16 + 128) >> 8) as u16;
        out.push(BilinearTap { i0, i1, w1 });
    }
}

fn box_downscale_2x2_stripe(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_stripe: &mut [u8],
    y_start: usize,
) {
    let dst_w = src_w / 2;
    let dst_h = src_h / 2;
    let odd_w = (src_w & 1) == 1;
    let odd_h = (src_h & 1) == 1;
    let even_cols = if odd_w { dst_w - 1 } else { dst_w };
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;

    for (local_y, dst_row) in dst_stripe.chunks_exact_mut(dst_stride).enumerate() {
        let dy = y_start + local_y;
        let sy = dy * 2;
        let last_odd_row = odd_h && dy + 1 == dst_h;
        let row0 = &src[sy * src_stride..(sy + 1) * src_stride];
        let row1 = &src[(sy + 1) * src_stride..(sy + 2) * src_stride];

        if last_odd_row {
            let row2 = &src[(sy + 2) * src_stride..(sy + 3) * src_stride];
            box_downscale_2x2_odd_row(row0, row1, row2, dst_row, even_cols, odd_w);
        } else {
            box_downscale_2x2_even_row(row0, row1, dst_row, even_cols, odd_w);
        }
    }
}

fn box_downscale_2x2_even_row(
    row0: &[u8],
    row1: &[u8],
    dst_row: &mut [u8],
    even_cols: usize,
    odd_w: bool,
) {
    let (r0_pairs, _) = row0[..even_cols * 8].as_chunks::<8>();
    let (r1_pairs, _) = row1[..even_cols * 8].as_chunks::<8>();
    let (out_px, _) = dst_row[..even_cols * 4].as_chunks_mut::<4>();
    for ((a, b), d) in r0_pairs.iter().zip(r1_pairs.iter()).zip(out_px.iter_mut()) {
        d[0] = ((u16::from(a[0]) + u16::from(a[4]) + u16::from(b[0]) + u16::from(b[4]) + 2) >> 2)
            as u8;
        d[1] = ((u16::from(a[1]) + u16::from(a[5]) + u16::from(b[1]) + u16::from(b[5]) + 2) >> 2)
            as u8;
        d[2] = ((u16::from(a[2]) + u16::from(a[6]) + u16::from(b[2]) + u16::from(b[6]) + 2) >> 2)
            as u8;
        d[3] = 0xFF;
    }
    if odd_w {
        let sx = even_cols * 8;
        let d = &mut dst_row[even_cols * 4..even_cols * 4 + 4];
        for ch in 0..3 {
            let sum = u16::from(row0[sx + ch])
                + u16::from(row0[sx + 4 + ch])
                + u16::from(row0[sx + 8 + ch])
                + u16::from(row1[sx + ch])
                + u16::from(row1[sx + 4 + ch])
                + u16::from(row1[sx + 8 + ch]);
            d[ch] = ((sum + 3) / 6) as u8;
        }
        d[3] = 0xFF;
    }
}

fn box_downscale_2x2_odd_row(
    row0: &[u8],
    row1: &[u8],
    row2: &[u8],
    dst_row: &mut [u8],
    even_cols: usize,
    odd_w: bool,
) {
    let (r0_pairs, _) = row0[..even_cols * 8].as_chunks::<8>();
    let (r1_pairs, _) = row1[..even_cols * 8].as_chunks::<8>();
    let (r2_pairs, _) = row2[..even_cols * 8].as_chunks::<8>();
    let (out_px, _) = dst_row[..even_cols * 4].as_chunks_mut::<4>();
    for (((a, b), c), d) in r0_pairs
        .iter()
        .zip(r1_pairs.iter())
        .zip(r2_pairs.iter())
        .zip(out_px.iter_mut())
    {
        for ch in 0..3 {
            let sum = u16::from(a[ch])
                + u16::from(a[4 + ch])
                + u16::from(b[ch])
                + u16::from(b[4 + ch])
                + u16::from(c[ch])
                + u16::from(c[4 + ch]);
            d[ch] = ((sum + 3) / 6) as u8;
        }
        d[3] = 0xFF;
    }
    if odd_w {
        let sx = even_cols * 8;
        let d = &mut dst_row[even_cols * 4..even_cols * 4 + 4];
        for ch in 0..3 {
            let sum = u16::from(row0[sx + ch])
                + u16::from(row0[sx + 4 + ch])
                + u16::from(row0[sx + 8 + ch])
                + u16::from(row1[sx + ch])
                + u16::from(row1[sx + 4 + ch])
                + u16::from(row1[sx + 8 + ch])
                + u16::from(row2[sx + ch])
                + u16::from(row2[sx + 4 + ch])
                + u16::from(row2[sx + 8 + ch]);
            d[ch] = ((sum + 4) / 9) as u8;
        }
        d[3] = 0xFF;
    }
}

fn box_downscale_2x2_rgba_single(src: &[u8], src_w: u32, src_h: u32, dst: &mut [u8]) {
    let src_w_us = src_w as usize;
    let src_h_us = src_h as usize;
    let dst_w_us = src_w_us / 2;
    let dst_h_us = src_h_us / 2;
    let dst_len = dst_h_us * dst_w_us * 4;
    box_downscale_2x2_stripe(src, src_w_us, src_h_us, &mut dst[..dst_len], 0);
}

fn box_downscale_2x1_rgba(src: &[u8], src_w: u32, src_h: u32, dst: &mut [u8]) {
    let src_w_us = src_w as usize;
    let src_h_us = src_h as usize;
    let dst_w_us = src_w_us / 2;
    let odd_w = (src_w_us & 1) == 1;
    let even_cols = if odd_w { dst_w_us - 1 } else { dst_w_us };
    let src_stride = src_w_us * 4;
    let dst_stride = dst_w_us * 4;
    let dst = &mut dst[..src_h_us * dst_stride];

    for (src_row, dst_row) in src
        .chunks_exact(src_stride)
        .zip(dst.chunks_exact_mut(dst_stride))
    {
        let (pairs, _) = src_row[..even_cols * 8].as_chunks::<8>();
        let (out_px, _) = dst_row[..even_cols * 4].as_chunks_mut::<4>();
        for (pair, d) in pairs.iter().zip(out_px.iter_mut()) {
            d[0] = ((u16::from(pair[0]) + u16::from(pair[4]) + 1) >> 1) as u8;
            d[1] = ((u16::from(pair[1]) + u16::from(pair[5]) + 1) >> 1) as u8;
            d[2] = ((u16::from(pair[2]) + u16::from(pair[6]) + 1) >> 1) as u8;
            d[3] = 0xFF;
        }
        if odd_w {
            let sx = even_cols * 8;
            let d = &mut dst_row[even_cols * 4..even_cols * 4 + 4];
            for ch in 0..3 {
                let sum = u16::from(src_row[sx + ch])
                    + u16::from(src_row[sx + 4 + ch])
                    + u16::from(src_row[sx + 8 + ch]);
                d[ch] = ((sum + 1) / 3) as u8;
            }
            d[3] = 0xFF;
        }
    }
}

fn box_downscale_1x2_rgba(src: &[u8], src_w: u32, src_h: u32, dst: &mut [u8]) {
    let src_w_us = src_w as usize;
    let src_h_us = src_h as usize;
    let dst_h_us = src_h_us / 2;
    let odd_h = (src_h_us & 1) == 1;
    let stride = src_w_us * 4;
    let dst = &mut dst[..dst_h_us * stride];

    for (dy, dst_row) in dst.chunks_exact_mut(stride).enumerate() {
        let sy = dy * 2;
        let row0 = &src[sy * stride..(sy + 1) * stride];
        let row1 = &src[(sy + 1) * stride..(sy + 2) * stride];
        let (r0_px, _) = row0.as_chunks::<4>();
        let (r1_px, _) = row1.as_chunks::<4>();
        let (out_px, _) = dst_row.as_chunks_mut::<4>();
        if odd_h && dy + 1 == dst_h_us {
            let row2 = &src[(sy + 2) * stride..(sy + 3) * stride];
            let (r2_px, _) = row2.as_chunks::<4>();
            for (((a, b), c), d) in r0_px
                .iter()
                .zip(r1_px.iter())
                .zip(r2_px.iter())
                .zip(out_px.iter_mut())
            {
                for ch in 0..3 {
                    let sum = u16::from(a[ch]) + u16::from(b[ch]) + u16::from(c[ch]);
                    d[ch] = ((sum + 1) / 3) as u8;
                }
                d[3] = 0xFF;
            }
        } else {
            for ((a, b), d) in r0_px.iter().zip(r1_px.iter()).zip(out_px.iter_mut()) {
                d[0] = ((u16::from(a[0]) + u16::from(b[0]) + 1) >> 1) as u8;
                d[1] = ((u16::from(a[1]) + u16::from(b[1]) + 1) >> 1) as u8;
                d[2] = ((u16::from(a[2]) + u16::from(b[2]) + 1) >> 1) as u8;
                d[3] = 0xFF;
            }
        }
    }
}

#[inline]
fn horiz_interp_row(src_row: &[u8], x_taps: &[BilinearTap], out: &mut [u16]) {
    let (src_px, _) = src_row.as_chunks::<4>();
    let (out_rgb, _) = out.as_chunks_mut::<3>();
    for (tap, d) in x_taps.iter().zip(out_rgb.iter_mut()) {
        let p0 = src_px[tap.i0];
        let p1 = src_px[tap.i1];
        let w1 = tap.w1;
        let w0 = 256 - w1;
        d[0] = u16::from(p0[0]) * w0 + u16::from(p1[0]) * w1;
        d[1] = u16::from(p0[1]) * w0 + u16::from(p1[1]) * w1;
        d[2] = u16::from(p0[2]) * w0 + u16::from(p1[2]) * w1;
    }
}

fn bilinear_scale_rgba_stripe(
    src: &[u8],
    src_w: usize,
    x_taps: &[BilinearTap],
    y_taps: &[BilinearTap],
    dst_stripe: &mut [u8],
    row_bufs: &mut [u16],
) {
    let dst_w = x_taps.len();
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;
    let (buf0, buf1) = row_bufs.split_at_mut(dst_w * 3);
    let mut cached_y0 = usize::MAX;
    let mut cached_y1 = usize::MAX;
    let mut swapped = false;

    for (ytap, dst_row) in y_taps.iter().zip(dst_stripe.chunks_exact_mut(dst_stride)) {
        if ytap.i0 == cached_y1 && ytap.i0 != cached_y0 {
            std::mem::swap(&mut cached_y0, &mut cached_y1);
            swapped = !swapped;
        }
        let (cur0, cur1): (&mut [u16], &mut [u16]) = if swapped {
            (&mut *buf1, &mut *buf0)
        } else {
            (&mut *buf0, &mut *buf1)
        };
        if cached_y0 != ytap.i0 {
            horiz_interp_row(
                &src[ytap.i0 * src_stride..(ytap.i0 + 1) * src_stride],
                x_taps,
                cur0,
            );
            cached_y0 = ytap.i0;
        }
        if ytap.i1 == ytap.i0 || ytap.w1 == 0 {
            let (r0_rgb, _) = cur0.as_chunks::<3>();
            let (dst_px, _) = dst_row.as_chunks_mut::<4>();
            for (s, d) in r0_rgb.iter().zip(dst_px.iter_mut()) {
                d[0] = ((u32::from(s[0]) + 128) >> 8) as u8;
                d[1] = ((u32::from(s[1]) + 128) >> 8) as u8;
                d[2] = ((u32::from(s[2]) + 128) >> 8) as u8;
                d[3] = 0xFF;
            }
        } else {
            if cached_y1 != ytap.i1 {
                horiz_interp_row(
                    &src[ytap.i1 * src_stride..(ytap.i1 + 1) * src_stride],
                    x_taps,
                    cur1,
                );
                cached_y1 = ytap.i1;
            }
            let wy1 = u32::from(ytap.w1);
            let wy0 = 256 - wy1;
            let (r0_rgb, _) = cur0.as_chunks::<3>();
            let (r1_rgb, _) = cur1.as_chunks::<3>();
            let (dst_px, _) = dst_row.as_chunks_mut::<4>();
            for ((a, b), d) in r0_rgb.iter().zip(r1_rgb.iter()).zip(dst_px.iter_mut()) {
                d[0] = ((u32::from(a[0]) * wy0 + u32::from(b[0]) * wy1 + 32_768) >> 16) as u8;
                d[1] = ((u32::from(a[1]) * wy0 + u32::from(b[1]) * wy1 + 32_768) >> 16) as u8;
                d[2] = ((u32::from(a[2]) * wy0 + u32::from(b[2]) * wy1 + 32_768) >> 16) as u8;
                d[3] = 0xFF;
            }
        }
    }
}

enum ScaleStripeTask {
    Box2x2 {
        src: Arc<Vec<u8>>,
        src_w: usize,
        src_h: usize,
        y_start: usize,
        y_count: usize,
    },
    Bilinear {
        src: Arc<Vec<u8>>,
        src_w: usize,
        x_taps: Arc<Vec<BilinearTap>>,
        y_taps: Arc<Vec<BilinearTap>>,
        y_start: usize,
        y_count: usize,
    },
}

struct ScaleWorkerSlot {
    generation: u64,
    task: Option<ScaleStripeTask>,
    output: Vec<u8>,
}

struct ScalePoolState {
    shutdown: bool,
    slots: Vec<ScaleWorkerSlot>,
    pending: usize,
}

struct ScalePoolShared {
    state: OrderedMutex<ScalePoolState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

struct ScaleWorkerPool {
    shared: Arc<ScalePoolShared>,
    workers: Vec<JoinHandle<()>>,
    spawn_count: usize,
}

impl std::fmt::Debug for ScaleWorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScaleWorkerPool")
            .field("workers", &self.workers.len())
            .field("spawn_count", &self.spawn_count)
            .finish_non_exhaustive()
    }
}

impl ScaleWorkerPool {
    fn new(worker_count: usize) -> Self {
        let slots = (0..worker_count)
            .map(|_| ScaleWorkerSlot {
                generation: 0,
                task: None,
                output: Vec::new(),
            })
            .collect();
        let shared = Arc::new(ScalePoolShared {
            state: OrderedMutex::new(
                ScalePoolState {
                    shutdown: false,
                    slots,
                    pending: 0,
                },
                LockRank::LEAF,
                "RgbaScaleWorkerPool::state",
            ),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let shared_ref = Arc::clone(&shared);
            let spawned = std::thread::Builder::new()
                .name(format!("unbezel-rgba-scale-{idx}"))
                .spawn(move || Self::worker_loop(idx, &shared_ref));
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(_) => break,
            }
        }
        let spawn_count = workers.len();
        Self {
            shared,
            workers,
            spawn_count,
        }
    }

    fn worker_loop(idx: usize, shared: &ScalePoolShared) {
        let mut row_buf: Vec<u16> = Vec::new();
        let mut last_gen = 0u64;
        loop {
            let (task, mut out_buf) = {
                let Ok(mut state) = shared.state.lock() else {
                    return;
                };
                while !state.shutdown
                    && (state.slots[idx].generation == last_gen || state.slots[idx].task.is_none())
                {
                    match state.wait_condvar(&shared.work_cv) {
                        Ok(next) => state = next,
                        Err(_) => return,
                    }
                }
                if state.shutdown {
                    return;
                }
                last_gen = state.slots[idx].generation;
                let Some(task) = state.slots[idx].task.take() else {
                    continue;
                };
                let out_buf = std::mem::take(&mut state.slots[idx].output);
                (task, out_buf)
            };

            Self::execute_task(&task, &mut out_buf, &mut row_buf);
            drop(task);

            let Ok(mut state) = shared.state.lock() else {
                return;
            };
            state.slots[idx].output = out_buf;
            state.pending = state.pending.saturating_sub(1);
            let done = state.pending == 0;
            drop(state);
            if done {
                shared.done_cv.notify_one();
            }
        }
    }

    fn execute_task(task: &ScaleStripeTask, out_buf: &mut Vec<u8>, row_buf: &mut Vec<u16>) {
        match task {
            ScaleStripeTask::Box2x2 {
                src,
                src_w,
                src_h,
                y_start,
                y_count,
            } => {
                let needed = (*y_count) * (*src_w / 2) * 4;
                if out_buf.len() != needed {
                    out_buf.resize(needed, 0);
                }
                box_downscale_2x2_stripe(src, *src_w, *src_h, out_buf, *y_start);
            }
            ScaleStripeTask::Bilinear {
                src,
                src_w,
                x_taps,
                y_taps,
                y_start,
                y_count,
            } => {
                let dst_w = x_taps.len();
                let needed = (*y_count) * dst_w * 4;
                if out_buf.len() != needed {
                    out_buf.resize(needed, 0);
                }
                let row_needed = dst_w * 6;
                if row_buf.len() < row_needed {
                    row_buf.resize(row_needed, 0);
                }
                bilinear_scale_rgba_stripe(
                    src,
                    *src_w,
                    x_taps,
                    &y_taps[*y_start..(*y_start + *y_count)],
                    out_buf,
                    &mut row_buf[..row_needed],
                );
            }
        }
    }

    fn run_batch(
        &self,
        worker_tasks: &mut [Option<(usize, usize, ScaleStripeTask)>; MAX_SCALE_WORKERS],
        active: usize,
        dst: &mut [u8],
        run_local: impl FnOnce(&mut [u8]),
    ) {
        if active == 0 {
            run_local(dst);
            return;
        }
        let mut ranges = [(0usize, 0usize); MAX_SCALE_WORKERS];
        let mut queued = 0usize;
        {
            let Ok(mut state) = self.shared.state.lock() else {
                for slot in worker_tasks.iter_mut().take(active) {
                    let _ = slot.take();
                }
                run_local(dst);
                return;
            };
            for slot in worker_tasks.iter_mut().take(active) {
                if let Some((byte_start, byte_len, task)) = slot.take() {
                    ranges[queued] = (byte_start, byte_len);
                    state.slots[queued].task = Some(task);
                    state.slots[queued].generation = state.slots[queued].generation.wrapping_add(1);
                    queued += 1;
                }
            }
            state.pending = queued;
            drop(state);
            if queued > 0 {
                self.shared.work_cv.notify_all();
            }
        }

        run_local(dst);
        if queued == 0 {
            return;
        }

        let Ok(mut state) = self.shared.state.lock() else {
            return;
        };
        while state.pending > 0 && !state.shutdown {
            match state.wait_condvar(&self.shared.done_cv) {
                Ok(next) => state = next,
                Err(_) => return,
            }
        }
        for (idx, &(byte_start, byte_len)) in ranges.iter().take(queued).enumerate() {
            let out = &state.slots[idx].output;
            if out.len() >= byte_len && byte_start + byte_len <= dst.len() {
                dst[byte_start..byte_start + byte_len].copy_from_slice(&out[..byte_len]);
            }
        }
    }
}

impl Drop for ScaleWorkerPool {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.shutdown = true;
            drop(state);
            self.shared.work_cv.notify_all();
            self.shared.done_cv.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Reusable scratch buffers and persistent worker pool for zero-steady-state-allocation RGBA8
/// scaling on the USP receiver worker thread (or lazy CPU fallback).
#[derive(Debug)]
pub struct RgbaScaleScratch {
    src_scratch: Arc<Vec<u8>>,
    half_a: Arc<Vec<u8>>,
    half_b: Arc<Vec<u8>>,
    x_taps: Arc<Vec<BilinearTap>>,
    y_taps: Arc<Vec<BilinearTap>>,
    cached_dims: (u32, u32, u32, u32),
    row_scratch: Vec<u16>,
    pool: Option<ScaleWorkerPool>,
    use_worker_pool: bool,
}

impl Default for RgbaScaleScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl RgbaScaleScratch {
    /// Creates reusable scaler scratch with a lazily initialized persistent worker pool.
    pub fn new() -> Self {
        Self {
            src_scratch: Arc::new(Vec::new()),
            half_a: Arc::new(Vec::new()),
            half_b: Arc::new(Vec::new()),
            x_taps: Arc::new(Vec::new()),
            y_taps: Arc::new(Vec::new()),
            cached_dims: (0, 0, 0, 0),
            row_scratch: Vec::new(),
            pool: None,
            use_worker_pool: true,
        }
    }

    pub(super) fn single_threaded() -> Self {
        Self {
            use_worker_pool: false,
            ..Self::new()
        }
    }

    #[cfg(test)]
    pub(super) fn worker_spawn_count(&self) -> usize {
        self.pool.as_ref().map_or(0, |p| p.spawn_count)
    }

    #[cfg(test)]
    pub(super) fn scratch_buffer_fingerprint(&self) -> Vec<(usize, usize)> {
        let mut out = vec![
            (self.half_a.as_ptr() as usize, self.half_a.capacity()),
            (self.half_b.as_ptr() as usize, self.half_b.capacity()),
            (self.x_taps.as_ptr() as usize, self.x_taps.capacity()),
            (self.y_taps.as_ptr() as usize, self.y_taps.capacity()),
            (
                self.row_scratch.as_ptr() as usize,
                self.row_scratch.capacity(),
            ),
        ];
        if let Some(ref pool) = self.pool
            && let Ok(state) = pool.shared.state.lock()
        {
            for slot in &state.slots {
                out.push((slot.output.as_ptr() as usize, slot.output.capacity()));
            }
        }
        out
    }

    fn ensure_pool_threads(&mut self, desired_threads: usize) -> usize {
        if !self.use_worker_pool || desired_threads <= 1 {
            return 1;
        }
        let max_workers = std::thread::available_parallelism()
            .map_or(2, std::num::NonZeroUsize::get)
            .clamp(1, MAX_SCALE_WORKERS + 1)
            .saturating_sub(1);
        if max_workers == 0 {
            return 1;
        }
        let pool = self
            .pool
            .get_or_insert_with(|| ScaleWorkerPool::new(max_workers));
        (pool.workers.len() + 1).min(desired_threads)
    }

    fn run_box_2x2_arc(&mut self, src: &Arc<Vec<u8>>, src_w: u32, src_h: u32, dst: &mut [u8]) {
        let src_w_us = src_w as usize;
        let src_h_us = src_h as usize;
        let dst_w_us = src_w_us / 2;
        let dst_h_us = src_h_us / 2;
        let dst_stride = dst_w_us * 4;
        let dst_len = dst_h_us * dst_stride;
        let dst = &mut dst[..dst_len];
        let desired = scale_stripe_threads(src_w_us * src_h_us, dst_h_us);
        let threads = self.ensure_pool_threads(desired);
        let Some(pool) = (threads > 1).then_some(self.pool.as_ref()).flatten() else {
            box_downscale_2x2_rgba_single(src, src_w, src_h, dst);
            return;
        };
        let rows_per_stripe = dst_h_us.div_ceil(threads);
        let first_rows = rows_per_stripe.min(dst_h_us);
        let max_tasks = pool.workers.len().min(MAX_SCALE_WORKERS);
        let mut tasks: [Option<(usize, usize, ScaleStripeTask)>; MAX_SCALE_WORKERS] =
            [const { None }; MAX_SCALE_WORKERS];
        let mut task_count = 0usize;
        let mut y_start = first_rows;
        while y_start < dst_h_us && task_count < max_tasks {
            let y_count = (dst_h_us - y_start).min(rows_per_stripe);
            tasks[task_count] = Some((
                y_start * dst_stride,
                y_count * dst_stride,
                ScaleStripeTask::Box2x2 {
                    src: Arc::clone(src),
                    src_w: src_w_us,
                    src_h: src_h_us,
                    y_start,
                    y_count,
                },
            ));
            task_count += 1;
            y_start += y_count;
        }
        let first_bytes = first_rows * dst_stride;
        pool.run_batch(&mut tasks, task_count, dst, |dst_all| {
            box_downscale_2x2_stripe(src, src_w_us, src_h_us, &mut dst_all[..first_bytes], 0);
        });
    }

    fn box_prefilter_rgba_arc(
        &mut self,
        src: &Arc<Vec<u8>>,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> (u32, u32, u8) {
        let mut cur_w = src_w;
        let mut cur_h = src_h;
        let mut active_buf: u8 = 0;

        while cur_w > dst_w.saturating_mul(2) || cur_h > dst_h.saturating_mul(2) {
            let halve_w = cur_w > dst_w.saturating_mul(2);
            let halve_h = cur_h > dst_h.saturating_mul(2);
            let next_w = if halve_w { cur_w / 2 } else { cur_w };
            let next_h = if halve_h { cur_h / 2 } else { cur_h };
            let next_len = (next_w as usize) * (next_h as usize) * 4;
            let src_len_cur = (cur_w as usize) * (cur_h as usize) * 4;

            let next_buf = if active_buf == 1 { 2u8 } else { 1u8 };
            if halve_w && halve_h {
                let src_arc = match active_buf {
                    0 => Arc::clone(src),
                    1 => Arc::clone(&self.half_a),
                    _ => Arc::clone(&self.half_b),
                };
                let mut dst_vec = if next_buf == 1 {
                    std::mem::take(Arc::make_mut(&mut self.half_a))
                } else {
                    std::mem::take(Arc::make_mut(&mut self.half_b))
                };
                if dst_vec.len() < next_len {
                    dst_vec.resize(next_len, 0);
                }
                self.run_box_2x2_arc(&src_arc, cur_w, cur_h, &mut dst_vec[..next_len]);
                drop(src_arc);
                if next_buf == 1 {
                    *Arc::make_mut(&mut self.half_a) = dst_vec;
                } else {
                    *Arc::make_mut(&mut self.half_b) = dst_vec;
                }
            } else {
                self.run_box_1d_step(
                    active_buf,
                    src,
                    src_len_cur,
                    next_len,
                    cur_w,
                    cur_h,
                    halve_w,
                );
            }
            cur_w = next_w;
            cur_h = next_h;
            active_buf = next_buf;
        }
        (cur_w, cur_h, active_buf)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_box_1d_step(
        &mut self,
        active_buf: u8,
        src: &Arc<Vec<u8>>,
        src_len_cur: usize,
        next_len: usize,
        cur_w: u32,
        cur_h: u32,
        halve_w: bool,
    ) {
        let (src_slice, dst_slice): (&[u8], &mut [u8]) = match active_buf {
            0 => {
                let a = Arc::make_mut(&mut self.half_a);
                if a.len() < next_len {
                    a.resize(next_len, 0);
                }
                (&src[..src_len_cur], &mut a[..next_len])
            }
            1 => {
                let b = Arc::make_mut(&mut self.half_b);
                if b.len() < next_len {
                    b.resize(next_len, 0);
                }
                (&self.half_a[..src_len_cur], &mut b[..next_len])
            }
            _ => {
                let a = Arc::make_mut(&mut self.half_a);
                if a.len() < next_len {
                    a.resize(next_len, 0);
                }
                (&self.half_b[..src_len_cur], &mut a[..next_len])
            }
        };
        if halve_w {
            box_downscale_2x1_rgba(src_slice, cur_w, cur_h, dst_slice);
        } else {
            box_downscale_1x2_rgba(src_slice, cur_w, cur_h, dst_slice);
        }
    }

    /// Scales tightly packed RGBA8 pixels stored in an `Arc<Vec<u8>>` into `dst` at `(dst_w, dst_h)`
    /// with opaque alpha (`0xFF`), zero source-buffer copies on parallel stripes, and zero
    /// steady-state heap allocations or OS thread creation.
    pub fn scale_rgba_opaque_arc_into(
        &mut self,
        src: &Arc<Vec<u8>>,
        src_w: u32,
        src_h: u32,
        dst: &mut [u8],
        dst_w: u32,
        dst_h: u32,
    ) {
        let Some((src_len, dst_len)) = checked_rgba_lens(src_w, src_h, dst_w, dst_h) else {
            return;
        };
        if src_len == 0 || dst_len == 0 || src.len() < src_len || dst.len() < dst_len {
            return;
        }
        let dst = &mut dst[..dst_len];
        if src_w == dst_w && src_h == dst_h {
            dst.copy_from_slice(&src[..src_len]);
            force_rgba_opaque_in_place(dst);
            return;
        }
        if src_w == dst_w.saturating_mul(2) && src_h == dst_h.saturating_mul(2) {
            self.run_box_2x2_arc(src, src_w, src_h, dst);
            return;
        }

        let (cur_w, cur_h, active_buf) =
            self.box_prefilter_rgba_arc(src, src_w, src_h, dst_w, dst_h);
        let cur_len = (cur_w as usize) * (cur_h as usize) * 4;
        let cur_arc = match active_buf {
            0 => Arc::clone(src),
            1 => Arc::clone(&self.half_a),
            _ => Arc::clone(&self.half_b),
        };
        if cur_w == dst_w && cur_h == dst_h {
            dst.copy_from_slice(&cur_arc[..cur_len]);
            force_rgba_opaque_in_place(dst);
            return;
        }
        if cur_w == dst_w.saturating_mul(2) && cur_h == dst_h.saturating_mul(2) {
            self.run_box_2x2_arc(&cur_arc, cur_w, cur_h, dst);
            return;
        }
        self.run_bilinear_stage(&cur_arc, cur_len, cur_w, cur_h, dst, dst_w, dst_h);
    }

    #[allow(clippy::too_many_arguments)]
    fn run_bilinear_stage(
        &mut self,
        cur_arc: &Arc<Vec<u8>>,
        cur_len: usize,
        cur_w: u32,
        cur_h: u32,
        dst: &mut [u8],
        dst_w: u32,
        dst_h: u32,
    ) {
        if self.cached_dims != (cur_w, cur_h, dst_w, dst_h) {
            build_bilinear_taps(cur_w, dst_w, Arc::make_mut(&mut self.x_taps));
            build_bilinear_taps(cur_h, dst_h, Arc::make_mut(&mut self.y_taps));
            self.cached_dims = (cur_w, cur_h, dst_w, dst_h);
        }
        let dst_w_us = dst_w as usize;
        let dst_h_us = dst_h as usize;
        let cur_w_us = cur_w as usize;
        let work_pixels = (cur_w_us * cur_h as usize).max(dst_w_us * dst_h_us);
        let desired = scale_stripe_threads(work_pixels, dst_h_us);
        let threads = self.ensure_pool_threads(desired);
        let row_buf_len = dst_w_us * 6;
        if self.row_scratch.len() < row_buf_len {
            self.row_scratch.resize(row_buf_len, 0);
        }

        if threads <= 1 || self.pool.is_none() {
            bilinear_scale_rgba_stripe(
                &cur_arc[..cur_len],
                cur_w_us,
                &self.x_taps,
                &self.y_taps,
                dst,
                &mut self.row_scratch[..row_buf_len],
            );
            return;
        }
        let pool = self.pool.as_ref().expect("checked pool");
        let dst_stride = dst_w_us * 4;
        let rows_per_stripe = dst_h_us.div_ceil(threads);
        let first_rows = rows_per_stripe.min(dst_h_us);
        let max_tasks = pool.workers.len().min(MAX_SCALE_WORKERS);
        let mut tasks: [Option<(usize, usize, ScaleStripeTask)>; MAX_SCALE_WORKERS] =
            [const { None }; MAX_SCALE_WORKERS];
        let mut task_count = 0usize;
        let mut y_start = first_rows;
        while y_start < dst_h_us && task_count < max_tasks {
            let y_count = (dst_h_us - y_start).min(rows_per_stripe);
            tasks[task_count] = Some((
                y_start * dst_stride,
                y_count * dst_stride,
                ScaleStripeTask::Bilinear {
                    src: Arc::clone(cur_arc),
                    src_w: cur_w_us,
                    x_taps: Arc::clone(&self.x_taps),
                    y_taps: Arc::clone(&self.y_taps),
                    y_start,
                    y_count,
                },
            ));
            task_count += 1;
            y_start += y_count;
        }
        let first_bytes = first_rows * dst_stride;
        let x_taps = &self.x_taps;
        let y_taps = &self.y_taps;
        let local_row_buf = &mut self.row_scratch[..row_buf_len];
        pool.run_batch(&mut tasks, task_count, dst, |dst_all| {
            bilinear_scale_rgba_stripe(
                &cur_arc[..cur_len],
                cur_w_us,
                x_taps,
                &y_taps[..first_rows],
                &mut dst_all[..first_bytes],
                local_row_buf,
            );
        });
    }

    /// Scales tightly packed RGBA8 pixels from `(src_w, src_h)` into `dst` at `(dst_w, dst_h)`
    /// with opaque alpha (`0xFF`), using iterated 2x box halving for `>2x` downscales and
    /// row-cached 16-bit fixed-point separable bilinear filtering for mild downscales & upscales.
    pub fn scale_rgba_opaque_into(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        dst: &mut [u8],
        dst_w: u32,
        dst_h: u32,
    ) {
        let Some((src_len, dst_len)) = checked_rgba_lens(src_w, src_h, dst_w, dst_h) else {
            return;
        };
        if src_len == 0 || dst_len == 0 || src.len() < src_len || dst.len() < dst_len {
            return;
        }
        if src_w == dst_w && src_h == dst_h {
            let dst = &mut dst[..dst_len];
            dst.copy_from_slice(&src[..src_len]);
            force_rgba_opaque_in_place(dst);
            return;
        }
        let buf = Arc::make_mut(&mut self.src_scratch);
        if buf.len() != src_len {
            buf.resize(src_len, 0);
        }
        buf.copy_from_slice(&src[..src_len]);
        let src_arc = Arc::clone(&self.src_scratch);
        self.scale_rgba_opaque_arc_into(&src_arc, src_w, src_h, dst, dst_w, dst_h);
    }
}

fn checked_rgba_lens(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Option<(usize, usize)> {
    let src_len = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|p| p.checked_mul(4))?;
    let dst_len = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|p| p.checked_mul(4))?;
    Some((src_len, dst_len))
}

/// Convenience wrapper scaling RGBA8 pixels from `(src_w, src_h)` into opaque RGBA8 `dst` at
/// `(dst_w, dst_h)` without persisting a scratch struct across calls.
pub fn scale_rgba_opaque_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
) {
    let mut scratch = RgbaScaleScratch::single_threaded();
    scratch.scale_rgba_opaque_into(src, src_w, src_h, dst, dst_w, dst_h);
}

/// Bounded ring of reusable `Arc<[u8]>` RGBA8 frame buffers on the USP receiver worker thread.
///
/// Once downstream consumers (backend + CPUI `Bitmap`) advance to a newer frame and drop their
/// reference, `Arc::get_mut` reclaims the slot with zero heap allocations and zero OS page faults.
pub(super) struct RgbaFramePool {
    slots: Vec<Arc<[u8]>>,
    next_evict: usize,
    byte_len: usize,
}

impl RgbaFramePool {
    const MAX_SLOTS: usize = 4;

    pub(super) const fn new() -> Self {
        Self {
            slots: Vec::new(),
            next_evict: 0,
            byte_len: 0,
        }
    }

    pub(super) fn fill_frame<E>(
        &mut self,
        byte_len: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
    ) -> Result<Arc<[u8]>, E> {
        if self.byte_len != byte_len {
            self.slots.clear();
            self.next_evict = 0;
            self.byte_len = byte_len;
        }
        for slot in &mut self.slots {
            if let Some(dst) = Arc::get_mut(slot) {
                fill(dst)?;
                return Ok(Arc::clone(slot));
            }
        }
        let mut fresh: Arc<[u8]> = std::iter::repeat_n(0u8, byte_len).collect();
        let dst = Arc::get_mut(&mut fresh).expect("fresh Arc<[u8]> must be uniquely owned");
        fill(dst)?;
        let out = Arc::clone(&fresh);
        if self.slots.len() < Self::MAX_SLOTS {
            self.slots.push(fresh);
        } else {
            let idx = self.next_evict % Self::MAX_SLOTS;
            self.slots[idx] = fresh;
            self.next_evict = (idx + 1) % Self::MAX_SLOTS;
        }
        Ok(out)
    }
}

/// Output produced by preparing a single video/desktop surface for viewer presentation.
struct SurfacePresentOutput {
    rgba: Option<Arc<[u8]>>,
    gpu_surface: Option<Arc<dyn unbezel_stream_hw::FrameSurface>>,
    rgba_width: u32,
    rgba_height: u32,
    used_cas: bool,
}

struct PreparedVisualFrame {
    frame_id: u32,
    width: u32,
    height: u32,
    rgba_width: u32,
    rgba_height: u32,
    decode_us: u64,
    rgba: Option<Arc<[u8]>>,
    gpu_surface: Option<Arc<dyn unbezel_stream_hw::FrameSurface>>,
}

/// Retain only the shared pixel buffer / GPU surface and its identity for idle DPI/resize changes.
pub(super) struct PresentedPixels {
    pub(super) revision: u64,
    pub(super) frame_id: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rgba_width: u32,
    pub(super) rgba_height: u32,
    pub(super) rgba: Arc<[u8]>,
    pub(super) gpu_surface: Option<Arc<dyn unbezel_stream_hw::FrameSurface>>,
    pub(super) from_desktop_compositor: bool,
}

/// Lazily refreshes `compositor_rgba_scratch` from `comp_bgra` and rescales `p` during static
/// desktop idle periods — including transitions from macOS GPU desktop `IOSurface` presentation
/// to `CpuScaled` and any subsequent CPU window resizes (`Presentation.tla::Visible`, `Current`).
#[allow(clippy::too_many_arguments)]
pub(super) fn refresh_idle_presented_pixels(
    p: &mut PresentedPixels,
    pres_now: Option<UspViewerPresentation>,
    target_px_now: Option<(u32, u32)>,
    comp_bgra: Option<&[u8]>,
    compositor_rgba_scratch: &mut Arc<Vec<u8>>,
    compositor_rgba_dims: &mut (u32, u32),
    rgba_pool: &mut RgbaFramePool,
    video_src_rgba_scratch: &mut Arc<Vec<u8>>,
    scale_scratch: &mut RgbaScaleScratch,
    last_gpu_zero_copy: &mut bool,
    last_gpu_cas_active: &mut bool,
) -> bool {
    let expected = (p.width as usize)
        .saturating_mul(p.height as usize)
        .saturating_mul(4);
    if p.from_desktop_compositor {
        let transitioning_gpu_to_cpu = p.gpu_surface.is_some()
            && matches!(pres_now, Some(UspViewerPresentation::CpuScaled { .. }));
        if p.gpu_surface.is_none() || transitioning_gpu_to_cpu {
            if (*compositor_rgba_dims != (p.width, p.height)
                || compositor_rgba_scratch.len() != expected)
                && expected > 0
                && let Some(fb) = comp_bgra
                && fb.len() == expected
            {
                let scratch = Arc::make_mut(compositor_rgba_scratch);
                if scratch.len() != expected {
                    scratch.resize(expected, 0);
                }
                bgra_to_rgba_opaque_into(fb, scratch);
                *compositor_rgba_dims = (p.width, p.height);
            }
            if *compositor_rgba_dims == (p.width, p.height)
                && compositor_rgba_scratch.len() == expected
                && expected > 0
            {
                let desired = resolve_viewer_scale_target(p.width, p.height, target_px_now)
                    .unwrap_or((p.width, p.height));
                if transitioning_gpu_to_cpu || desired != (p.rgba_width, p.rgba_height) {
                    let dst_len = (desired.0 as usize)
                        .saturating_mul(desired.1 as usize)
                        .saturating_mul(4);
                    let rescaled = if desired == (p.width, p.height) {
                        rgba_pool
                            .fill_frame(dst_len, |dst| -> Result<(), ()> {
                                dst.copy_from_slice(compositor_rgba_scratch);
                                Ok(())
                            })
                            .ok()
                    } else {
                        rgba_pool
                            .fill_frame(dst_len, |dst| -> Result<(), ()> {
                                scale_scratch.scale_rgba_opaque_arc_into(
                                    compositor_rgba_scratch,
                                    p.width,
                                    p.height,
                                    dst,
                                    desired.0,
                                    desired.1,
                                );
                                Ok(())
                            })
                            .ok()
                    };
                    if let Some(new_rgba) = rescaled {
                        p.rgba = new_rgba;
                        p.rgba_width = desired.0;
                        p.rgba_height = desired.1;
                        p.gpu_surface = None;
                        *last_gpu_zero_copy = false;
                        *last_gpu_cas_active = false;
                        return true;
                    }
                }
                return false;
            }
        }
    }

    if let Some(surf) = p.gpu_surface.as_ref()
        && matches!(pres_now, Some(UspViewerPresentation::CpuScaled { .. }))
    {
        let scale_target = resolve_viewer_scale_target(p.width, p.height, target_px_now);
        let (buf_opt, rw, rh) = read_surface_rgba_for_viewer(
            &**surf,
            p.width,
            p.height,
            scale_target,
            None,
            None,
            rgba_pool,
            video_src_rgba_scratch,
            scale_scratch,
        );
        if let Some(new_rgba) = buf_opt {
            p.rgba = new_rgba;
            p.rgba_width = rw;
            p.rgba_height = rh;
            p.gpu_surface = None;
            *last_gpu_zero_copy = false;
            *last_gpu_cas_active = false;
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_surface_rgba_for_viewer(
    surface: &dyn unbezel_stream_hw::FrameSurface,
    src_w: u32,
    src_h: u32,
    scale_target: Option<(u32, u32)>,
    sharp_overlay: Option<&[u8]>,
    roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    rgba_pool: &mut RgbaFramePool,
    src_scratch: &mut Arc<Vec<u8>>,
    scale_scratch: &mut RgbaScaleScratch,
) -> (Option<Arc<[u8]>>, u32, u32) {
    let src_expected = (src_w as usize)
        .saturating_mul(src_h as usize)
        .saturating_mul(4);
    if src_expected == 0 {
        return (None, 0, 0);
    }
    if let Some((dst_w, dst_h)) = scale_target {
        let dst_len = (dst_w as usize)
            .saturating_mul(dst_h as usize)
            .saturating_mul(4);
        if dst_len > 0 {
            let buf = rgba_pool
                .fill_frame(dst_len, |dst| -> HwResult<()> {
                    if roi_mask_info.is_none()
                        && matches!(surface.read_rgba_scaled_into(dst_w, dst_h, dst), Ok(true))
                    {
                        if !surface.read_rgba_scaled_guarantees_opaque() {
                            force_rgba_opaque_in_place(dst);
                        }
                        return Ok(());
                    }
                    {
                        let scratch = Arc::make_mut(src_scratch);
                        if scratch.len() != src_expected {
                            scratch.resize(src_expected, 0);
                        }
                        surface.read_rgba_into(scratch)?;
                        if let (Some(sharp), Some((mask, cols, rows, ts))) =
                            (sharp_overlay, roi_mask_info)
                        {
                            overlay_sharp_tiles_into_rgba(
                                scratch, sharp, src_w, src_h, mask, cols, rows, ts,
                            );
                        }
                    }
                    scale_scratch.scale_rgba_opaque_arc_into(
                        src_scratch,
                        src_w,
                        src_h,
                        dst,
                        dst_w,
                        dst_h,
                    );
                    Ok(())
                })
                .ok();
            return (buf, dst_w, dst_h);
        }
    }
    let buf = rgba_pool
        .fill_frame(src_expected, |dst| -> HwResult<()> {
            surface.read_rgba_into(dst)?;
            if let (Some(sharp), Some((mask, cols, rows, ts))) = (sharp_overlay, roi_mask_info) {
                overlay_sharp_tiles_into_rgba(dst, sharp, src_w, src_h, mask, cols, rows, ts);
            }
            Ok(())
        })
        .ok();
    (buf, src_w, src_h)
}

pub(super) struct ReceiverWorkerArgs {
    pub(super) request_id: u64,
    pub(super) session_id: u64,
    pub(super) target: Option<DeviceId>,
    pub(super) mode: StreamMode,
    pub(super) codec_label: String,
    pub(super) chroma: ChromaFormat,
    pub(super) transport_kind: TransportKind,
    pub(super) logical_width: u32,
    pub(super) logical_height: u32,
    pub(super) display_index: u32,
    pub(super) logical_origin_x: f32,
    pub(super) logical_origin_y: f32,
    pub(super) target_fps: u32,
    pub(super) audio_enabled: bool,
    pub(super) audio_muted: Arc<AtomicBool>,
    pub(super) audio_sink: Option<Box<dyn AudioRenderSink>>,
    pub(super) receiver: UspReceiver,
    pub(super) rtt_us: Arc<AtomicU64>,
    pub(super) offer_started_at: Instant,
    pub(super) accept_received_at: Instant,
    pub(super) offer_to_accept_ms: u64,
    pub(super) receiver_decoder_setup_ms: u64,
    pub(super) decoder_cache_slot: Option<(DecoderCacheKey, ReceiverDecoderCache)>,
    /// Optional session-scoped presentation reader (when `None`, falls back to `target_px_override`
    /// or `ViewerPresentationReader::for_session(session_id)`).
    pub(super) presentation_reader: Option<ViewerPresentationReader>,
    /// Optional per-worker packed viewer target pixel override (used in isolated unit tests).
    pub(super) target_px_override: Option<Arc<AtomicU64>>,
    pub(super) first_frame_received: Arc<AtomicBool>,
    pub(super) finished: Arc<AtomicBool>,
    pub(super) diag: Arc<UspDiagnosticsRegistry>,
    pub(super) log_store: Option<Arc<UnbezelLogStore>>,
    pub(super) stop: Arc<WorkerStop>,
    pub(super) active_workers: Arc<AtomicUsize>,
    pub(super) notify_tx: mpsc::UnboundedSender<HubNotification>,
}

struct ReceiverTelemetryTracker {
    session_id: u64,
    peer_label: String,
    mode_label: String,
    codec_label: String,
    relay_active: bool,
    quic_fallback: bool,
    audio_enabled: bool,
    target_fps: f32,
    rtt_us: Arc<AtomicU64>,
    offer_started_at: Instant,
    accept_received_at: Instant,
    offer_to_accept_ms: u64,
    receiver_decoder_setup_ms: u64,
    chroma: ChromaFormat,
    window_start: Instant,
    window_frames: u32,
    last_rx_bytes: u64,
    last_telemetry_at: Instant,
    last_history_at: Instant,
    last_visual_frame_at: Option<Instant>,
    smoothed_fps: f32,
    smoothed_kbps: u32,
    last_frame_prep_us: u64,
    visual_keyframes: u64,
    visual_frames: u64,
    last_decode_us: u64,
    last_frame_interval_us: u64,
    startup_first_frame_ms: u64,
    first_frame_logged: bool,
    last_gpu_zero_copy: bool,
    last_gpu_cas_active: bool,
    audio_frames_rx: u64,
    audio_plc_frames: u64,
    recent_active_rx_frames: u32,
    last_visual_from_desktop: bool,
    consec_slow_prep: u32,
    consec_slow_decode: u32,
}

impl ReceiverTelemetryTracker {
    fn from_args(args: &ReceiverWorkerArgs) -> Self {
        let now = Instant::now();
        Self {
            session_id: args.session_id,
            peer_label: args
                .target
                .as_ref()
                .map_or_else(|| "local-loopback".to_owned(), |d| d.as_str().to_owned()),
            mode_label: stream_mode_label(args.mode).to_owned(),
            codec_label: args.codec_label.clone(),
            relay_active: args.transport_kind == TransportKind::EncryptedRelay,
            quic_fallback: args.transport_kind == TransportKind::QuicDatagram,
            audio_enabled: args.audio_enabled,
            target_fps: f32::from(args.target_fps.clamp(1, 240) as u16),
            rtt_us: Arc::clone(&args.rtt_us),
            offer_started_at: args.offer_started_at,
            accept_received_at: args.accept_received_at,
            offer_to_accept_ms: args.offer_to_accept_ms,
            receiver_decoder_setup_ms: args.receiver_decoder_setup_ms,
            chroma: args.chroma,
            window_start: now,
            window_frames: 0,
            last_rx_bytes: 0,
            last_telemetry_at: now,
            last_history_at: now,
            last_visual_frame_at: None,
            smoothed_fps: 0.0,
            smoothed_kbps: 0,
            last_frame_prep_us: 0,
            visual_keyframes: 0,
            visual_frames: 0,
            last_decode_us: 0,
            last_frame_interval_us: 0,
            startup_first_frame_ms: 0,
            first_frame_logged: false,
            last_gpu_zero_copy: false,
            last_gpu_cas_active: false,
            audio_frames_rx: 0,
            audio_plc_frames: 0,
            recent_active_rx_frames: 0,
            last_visual_from_desktop: false,
            consec_slow_prep: 0,
            consec_slow_decode: 0,
        }
    }

    fn build_snapshot(&self, rx: &UspReceiver, frame_prep_us: u64) -> StreamTelemetrySnapshot {
        let stats = rx.stats();
        let rtt_us = if stats.transport.rtt.sample_count > 0 {
            u64::from(stats.transport.rtt.p50_us)
        } else {
            self.rtt_us.load(Ordering::Relaxed)
        };
        let rtt_p99_us = if stats.transport.rtt.sample_count > 0 {
            u64::from(stats.transport.rtt.p99_us)
        } else {
            rtt_us
        };
        let loss_pct = ((stats.cc.loss_rate * 100.0) as f32).clamp(0.0, 100.0);
        let idle_ratio =
            (1.0 - (self.smoothed_fps / self.target_fps).clamp(0.0, 1.0)).clamp(0.0, 1.0);
        StreamTelemetrySnapshot {
            session_id: self.session_id,
            fps: self.smoothed_fps,
            bitrate_kbps: self.smoothed_kbps,
            rtt_us,
            loss_pct,
            fec_recovered: stats.reassembler.frames_fec_recovered,
            idle_ratio,
            mode_label: self.mode_label.clone(),
            frame_prep_us,
            quic_fallback: self.quic_fallback,
            audio_active: self.audio_enabled,
            audio_frames_rx: self.audio_frames_rx,
            audio_plc_frames: self.audio_plc_frames,
            relay_active: self.relay_active,
            gpu_zero_copy: self.last_gpu_zero_copy,
            gpu_cas_active: self.last_gpu_cas_active,
            decode_us: self.last_decode_us,
            frame_interval_us: self.last_frame_interval_us,
            rtt_p99_us,
            visual_events: self.visual_frames,
            visual_keyframes: self.visual_keyframes,
            frames_completed: stats.frames_completed,
            frames_dropped: stats.reassembler.frames_evicted_incomplete,
            codec_label: self.codec_label.clone(),
            startup_offer_to_accept_ms: self.offer_to_accept_ms,
            startup_first_frame_ms: self.startup_first_frame_ms,
            presented_width: 0,
            presented_height: 0,
            rx_bytes: stats.transport.rx_bytes,
            tx_bytes: stats.transport.tx_bytes,
        }
    }

    fn update_rate_window(&mut self, rx: &UspReceiver, reset_when_zero: bool) {
        let dt = self.window_start.elapsed();
        if dt >= Duration::from_millis(250) {
            let secs = dt.as_secs_f32().max(0.001);
            let inst_fps = (self.window_frames as f32) / secs;
            self.smoothed_fps =
                if (reset_when_zero && self.window_frames == 0) || self.smoothed_fps <= 0.1 {
                    inst_fps
                } else {
                    self.smoothed_fps * 0.5 + inst_fps * 0.5
                };
            let cur_bytes = rx.stats().transport.rx_bytes;
            let delta_bytes = cur_bytes.saturating_sub(self.last_rx_bytes);
            self.last_rx_bytes = cur_bytes;
            self.smoothed_kbps =
                (((delta_bytes as f64) * 8.0) / (f64::from(secs) * 1000.0)).round() as u32;
            self.window_frames = 0;
            self.window_start = Instant::now();
        } else if !reset_when_zero && self.smoothed_fps <= 0.1 {
            self.smoothed_fps = (self.window_frames as f32) / dt.as_secs_f32().max(0.016);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_first_frame_if_needed(
        &mut self,
        diag: &UspDiagnosticsRegistry,
        log_store: Option<&UnbezelLogStore>,
        frame_id: u32,
        width: u32,
        height: u32,
        decode_us: u64,
        frame_prep_us: u64,
    ) {
        if self.first_frame_logged {
            return;
        }
        self.first_frame_logged = true;
        let accept_to_first_ms =
            u64::try_from(self.accept_received_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.startup_first_frame_ms =
            u64::try_from(self.offer_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        diag.update_startup_timing("receiver", self.session_id, |s| {
            s.offer_to_accept_ms = self.offer_to_accept_ms;
            s.receiver_decoder_setup_ms = self.receiver_decoder_setup_ms;
            s.accept_to_first_frame_ms = accept_to_first_ms;
            s.offer_to_first_frame_ms = self.startup_first_frame_ms;
        });
        if let Some(store) = log_store {
            store.record(
                "info",
                "usp",
                format!(
                    "rx first frame peer={} sid={} {}x{} chroma={:?} total={}ms (offer_to_accept={}ms, dec_setup={}ms, accept_to_first={}ms, decode={}us, prep={}us)",
                    self.peer_label,
                    self.session_id,
                    width,
                    height,
                    self.chroma,
                    self.startup_first_frame_ms,
                    self.offer_to_accept_ms,
                    self.receiver_decoder_setup_ms,
                    accept_to_first_ms,
                    decode_us,
                    frame_prep_us
                ),
            );
        }
        diag.trace().record_fast(
            TraceEventKind::StreamEvent,
            self.session_id,
            Some(&self.peer_label),
            frame_id,
            0,
            false,
            self.offer_to_accept_ms.saturating_mul(1_000),
            accept_to_first_ms.saturating_mul(1_000),
            self.startup_first_frame_ms.saturating_mul(1_000),
            0,
            Some("rx_first_frame".to_owned()),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn detect_anomalies(
        &mut self,
        diag: &UspDiagnosticsRegistry,
        frame_id: u32,
        width: u32,
        height: u32,
        rgba_width: u32,
        rgba_height: u32,
        decode_us: u64,
        frame_prep_us: u64,
        frame_interval_us: u64,
        visual_from_desktop: bool,
        telemetry: &StreamTelemetrySnapshot,
    ) {
        if frame_interval_us > 0 {
            if should_trigger_rx_frame_stall(
                frame_interval_us,
                self.recent_active_rx_frames,
                self.last_visual_from_desktop,
                visual_from_desktop,
            ) {
                let _ = diag.trace().trigger_anomaly(
                    "rx_frame_stall",
                    format!(
                        "peer={} sid={} frame={frame_id} gap={}ms decode={}us prep={}us rtt={}ms loss={:.1}%",
                        self.peer_label,
                        self.session_id,
                        frame_interval_us / 1_000,
                        decode_us,
                        frame_prep_us,
                        telemetry.rtt_us / 1_000,
                        telemetry.loss_pct,
                    ),
                    false,
                );
                self.recent_active_rx_frames = 0;
            } else if !self.last_visual_from_desktop && visual_from_desktop {
                self.recent_active_rx_frames = 0;
            } else if frame_interval_us <= 80_000 {
                self.recent_active_rx_frames = self.recent_active_rx_frames.saturating_add(1);
            } else if frame_interval_us > 500_000 {
                self.recent_active_rx_frames = 0;
            }
        }
        self.last_visual_from_desktop = visual_from_desktop;

        if frame_prep_us >= 20_000 {
            self.consec_slow_prep = self.consec_slow_prep.saturating_add(1);
            if self.consec_slow_prep == 3 {
                let _ = diag.trace().trigger_anomaly(
                    "rx_slow_prep",
                    format!(
                        "peer={} sid={} frame={frame_id} prep={}ms decode={}us {}x{}->{}x{}",
                        self.peer_label,
                        self.session_id,
                        frame_prep_us / 1_000,
                        decode_us,
                        width,
                        height,
                        rgba_width,
                        rgba_height,
                    ),
                    false,
                );
            }
        } else {
            self.consec_slow_prep = 0;
        }

        if decode_us >= 30_000 {
            self.consec_slow_decode = self.consec_slow_decode.saturating_add(1);
            if self.consec_slow_decode == 3 {
                let _ = diag.trace().trigger_anomaly(
                    "rx_slow_decode",
                    format!(
                        "peer={} sid={} frame={frame_id} decode={}ms prep={}us codec={}",
                        self.peer_label,
                        self.session_id,
                        decode_us / 1_000,
                        frame_prep_us,
                        self.codec_label,
                    ),
                    false,
                );
            }
        } else {
            self.consec_slow_decode = 0;
        }
    }

    fn record_diag_sample(
        &mut self,
        diag: &UspDiagnosticsRegistry,
        telemetry: &StreamTelemetrySnapshot,
    ) {
        let push_hist = self.last_history_at.elapsed() >= Duration::from_secs(1);
        if push_hist {
            self.last_history_at = Instant::now();
        }
        diag.update_stream_sample(
            "receiver",
            self.session_id,
            UspSecondSample {
                ts_ms: 0,
                fps: telemetry.fps,
                bitrate_kbps: telemetry.bitrate_kbps,
                rtt_us: telemetry.rtt_us,
                rtt_p99_us: telemetry.rtt_p99_us,
                loss_pct: telemetry.loss_pct,
                fec_recovered: telemetry.fec_recovered,
                frames_dropped: telemetry.frames_dropped,
                decode_us: telemetry.decode_us,
                frame_prep_us: telemetry.frame_prep_us,
                frame_interval_us: telemetry.frame_interval_us,
                encode_wait_us: 0,
                send_us: 0,
                keyframes: self.visual_keyframes,
            },
            self.visual_frames,
            telemetry.frames_dropped,
            self.visual_keyframes,
            telemetry.rx_bytes,
            telemetry.tx_bytes,
            push_hist,
        );
    }
}

/// Focused USP receiver pipeline running on the dedicated receiver worker thread.
pub(super) struct ReceiverPipeline {
    request_id: u64,
    session_id: u64,
    target: Option<DeviceId>,
    logical_width: u32,
    logical_height: u32,
    display_index: u32,
    logical_origin_x: f32,
    logical_origin_y: f32,
    audio_muted: Arc<AtomicBool>,
    audio_sink: Option<Box<dyn AudioRenderSink>>,
    receiver: UspReceiver,
    decoder_cache_slot: Option<(DecoderCacheKey, ReceiverDecoderCache)>,
    presentation: ViewerPresentationReader,
    diag: Arc<UspDiagnosticsRegistry>,
    log_store: Option<Arc<UnbezelLogStore>>,
    stop: Arc<WorkerStop>,
    first_frame_received: Arc<AtomicBool>,
    notify_tx: mpsc::UnboundedSender<HubNotification>,
    telemetry: ReceiverTelemetryTracker,
    rgba_pool: RgbaFramePool,
    compositor_rgba_scratch: Arc<Vec<u8>>,
    compositor_rgba_dims: (u32, u32),
    compositor_rgba_gen: u64,
    mobile_dirty_rects_scratch: Vec<unbezel_stream_hw::DirtyRect>,
    mobile_gpu_dims: (u32, u32),
    mobile_gpu_desktop_gen: Option<u64>,
    mobile_gpu_lossless_gen: Option<u64>,
    mobile_last_cursor_shape_id: u64,
    video_src_rgba_scratch: Arc<Vec<u8>>,
    scale_scratch: RgbaScaleScratch,
    last_pixels: Option<PresentedPixels>,
    last_muted: bool,
    consecutive_recv_errors: u32,
    stop_reason: Option<String>,
    #[cfg(target_os = "macos")]
    metal_presenter: Option<unbezel_stream_hw::MacMetalSurfacePresenter>,
    #[cfg(target_os = "macos")]
    metal_init_attempted: bool,
    #[cfg(target_os = "macos")]
    display_link_vblank: Option<unbezel_stream_hw::MacDisplayLinkVblank>,
    #[cfg(target_os = "windows")]
    win_composer: Option<unbezel_stream_hw::WinD3D11HybridCasComposer>,
    #[cfg(target_os = "windows")]
    win_composer_init_attempted: bool,
    #[cfg(feature = "verify-stream")]
    observer: Option<std::cell::RefCell<crate::verify_stream::Observer>>,
}

impl ReceiverPipeline {
    fn new(args: ReceiverWorkerArgs, presentation: ViewerPresentationReader) -> Self {
        let telemetry = ReceiverTelemetryTracker::from_args(&args);
        #[cfg(target_os = "macos")]
        let display_link_vblank = if telemetry.relay_active {
            None
        } else {
            unbezel_stream_hw::MacDisplayLinkVblank::new().ok()
        };
        let initial_muted = args.audio_muted.load(Ordering::Acquire);
        if initial_muted && let Some(ref sink) = args.audio_sink {
            sink.set_muted(true);
        }
        Self {
            request_id: args.request_id,
            session_id: args.session_id,
            target: args.target,
            logical_width: args.logical_width,
            logical_height: args.logical_height,
            display_index: args.display_index,
            logical_origin_x: args.logical_origin_x,
            logical_origin_y: args.logical_origin_y,
            audio_muted: args.audio_muted,
            audio_sink: args.audio_sink,
            receiver: args.receiver,
            decoder_cache_slot: args.decoder_cache_slot,
            presentation,
            diag: args.diag,
            log_store: args.log_store,
            stop: args.stop,
            first_frame_received: args.first_frame_received,
            notify_tx: args.notify_tx,
            telemetry,
            rgba_pool: RgbaFramePool::new(),
            compositor_rgba_scratch: Arc::new(Vec::new()),
            compositor_rgba_dims: (0, 0),
            compositor_rgba_gen: u64::MAX,
            mobile_dirty_rects_scratch: Vec::with_capacity(64),
            mobile_gpu_dims: (0, 0),
            mobile_gpu_desktop_gen: None,
            mobile_gpu_lossless_gen: None,
            mobile_last_cursor_shape_id: 0,
            video_src_rgba_scratch: Arc::new(Vec::new()),
            scale_scratch: RgbaScaleScratch::new(),
            last_pixels: None,
            last_muted: initial_muted,
            consecutive_recv_errors: 0,
            stop_reason: None,
            #[cfg(target_os = "macos")]
            metal_presenter: None,
            #[cfg(target_os = "macos")]
            metal_init_attempted: false,
            #[cfg(target_os = "macos")]
            display_link_vblank,
            #[cfg(target_os = "windows")]
            win_composer: None,
            #[cfg(target_os = "windows")]
            win_composer_init_attempted: false,
            #[cfg(feature = "verify-stream")]
            observer: crate::verify_stream::enabled()
                .then(|| std::cell::RefCell::new(crate::verify_stream::Observer::default())),
        }
    }

    fn run(mut self) {
        while !self.stop.stopped() {
            match self.receiver.poll_frame(Duration::from_millis(15)) {
                Ok(Some(received)) => {
                    self.consecutive_recv_errors = 0;
                    if self.stop.stopped() || !self.handle_received_frame(received) {
                        break;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if self.handle_recv_error(&e) {
                        break;
                    }
                }
            }
            if !self.sync_audio_mute_and_idle_refresh() {
                break;
            }
        }
        self.finish();
    }

    fn handle_received_frame(&mut self, received: ReceivedFrame) -> bool {
        let prep_start = Instant::now();
        let is_keyframe = matches!(
            &received,
            ReceivedFrame::Desktop {
                is_keyframe: true,
                ..
            } | ReceivedFrame::Video {
                is_keyframe: true,
                ..
            }
        );
        match received {
            ReceivedFrame::Desktop { frame_id, .. } => {
                let prepared = self.prepare_desktop_frame(frame_id);
                self.publish_visual_frame(prepared, is_keyframe, true, prep_start)
            }
            ReceivedFrame::Video {
                frame_id, decoded, ..
            } => {
                let prepared = self.prepare_video_frame(frame_id, &decoded);
                self.publish_visual_frame(prepared, is_keyframe, false, prep_start)
            }
            ReceivedFrame::Audio {
                channels,
                sample_rate_hz,
                is_plc,
                pcm,
                ..
            } => {
                self.handle_audio_frame(channels, sample_rate_hz, is_plc, &pcm);
                true
            }
            ReceivedFrame::Cursor {
                x,
                y,
                visible,
                shape_id,
                shape,
                ..
            } => {
                self.handle_cursor_frame(x, y, visible, shape_id, shape);
                true
            }
        }
    }

    fn prepare_desktop_frame(&mut self, frame_id: u32) -> PreparedVisualFrame {
        let (cur_w, cur_h) = self.receiver.resolution();
        if self.try_present_mobile_gpu_desktop(cur_w, cur_h) {
            self.telemetry.last_gpu_zero_copy = true;
            self.telemetry.last_gpu_cas_active = false;
            self.report_vblank_if_available(monotonic_now_us());
            return PreparedVisualFrame {
                frame_id,
                width: cur_w,
                height: cur_h,
                rgba_width: 0,
                rgba_height: 0,
                decode_us: 0,
                rgba: Some(Arc::from([])),
                gpu_surface: None,
            };
        }
        let (_, want_gpu_surface, scale_target) = self.presentation.resolve(cur_w, cur_h);
        let desktop_gpu_surface =
            self.try_present_desktop_gpu_surface(want_gpu_surface, cur_w, cur_h);
        self.telemetry.last_gpu_zero_copy = desktop_gpu_surface.is_some();
        self.telemetry.last_gpu_cas_active = false;
        let (rgba, rgba_w, rgba_h) = if desktop_gpu_surface.is_some() {
            (Some(Arc::from([])), 0, 0)
        } else {
            self.prepare_desktop_cpu_rgba(cur_w, cur_h, scale_target)
        };
        PreparedVisualFrame {
            frame_id,
            width: cur_w,
            height: cur_h,
            rgba_width: rgba_w,
            rgba_height: rgba_h,
            decode_us: 0,
            rgba,
            gpu_surface: desktop_gpu_surface,
        }
    }

    fn try_present_mobile_gpu_desktop(&mut self, cur_w: u32, cur_h: u32) -> bool {
        let Some((attached_flag, presenter_slot)) =
            ViewerPresentationReader::active_mobile_gpu_presenter()
        else {
            return false;
        };
        if !attached_flag.load(Ordering::Acquire) {
            return false;
        }
        let comp_gen = self.receiver.compositor_generation();
        let incremental = self.mobile_gpu_dims == (cur_w, cur_h)
            && self
                .mobile_gpu_desktop_gen
                .is_some_and(|prev| comp_gen == prev.wrapping_add(1));
        self.mobile_dirty_rects_scratch.clear();
        {
            let Some(c) = self.receiver.compositor() else {
                return false;
            };
            let fb = c.framebuffer();
            let expected = (cur_w as usize)
                .saturating_mul(cur_h as usize)
                .saturating_mul(4);
            if fb.len() != expected || expected == 0 {
                return false;
            }
            if incremental {
                self.mobile_dirty_rects_scratch.extend(
                    c.last_committed_dirty_rects()
                        .iter()
                        .map(|r| unbezel_stream_hw::DirtyRect::new(r.x, r.y, r.width, r.height)),
                );
            }
            let scratch = Arc::make_mut(&mut self.compositor_rgba_scratch);
            if scratch.len() != expected {
                scratch.resize(expected, 0);
            }
            bgra_to_rgba_opaque_into(fb, scratch);
        }
        self.compositor_rgba_dims = (cur_w, cur_h);
        self.compositor_rgba_gen = comp_gen;
        let Ok(mut guard) = presenter_slot.lock() else {
            return false;
        };
        if !attached_flag.load(Ordering::Acquire) || !guard.is_attached() {
            return false;
        }
        let presented = guard
            .present_rgba_dirty(
                &self.compositor_rgba_scratch,
                cur_w,
                cur_h,
                &self.mobile_dirty_rects_scratch,
            )
            .is_ok();
        if presented {
            self.mobile_gpu_dims = (cur_w, cur_h);
            self.mobile_gpu_desktop_gen = Some(comp_gen);
        }
        presented
    }

    #[allow(clippy::too_many_arguments)]
    fn try_present_mobile_gpu_video(
        &mut self,
        surface: &dyn unbezel_stream_hw::FrameSurface,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> Option<SurfacePresentOutput> {
        let (attached_flag, presenter_slot) =
            ViewerPresentationReader::active_mobile_gpu_presenter()?;
        if !attached_flag.load(Ordering::Acquire) {
            return None;
        }
        let w = surface.width();
        let h = surface.height();
        let comp_gen = self.receiver.compositor_generation();
        self.mobile_dirty_rects_scratch.clear();
        if has_roi
            && self.mobile_gpu_dims == (w, h)
            && self
                .mobile_gpu_lossless_gen
                .is_some_and(|prev| comp_gen == prev.wrapping_add(1))
            && let Some(c) = self.receiver.compositor()
        {
            self.mobile_dirty_rects_scratch.extend(
                c.last_committed_dirty_rects()
                    .iter()
                    .map(|r| unbezel_stream_hw::DirtyRect::new(r.x, r.y, r.width, r.height)),
            );
        }
        let cas_sharpness = if self.telemetry.chroma == ChromaFormat::Yuv444 {
            0.0
        } else {
            0.18
        };
        let overlay = if has_roi {
            roi_mask_info.map(
                |(mask, mask_cols, mask_rows, tile_size)| HybridOverlayInput {
                    lossless_rgba: self.compositor_rgba_scratch.as_slice(),
                    tile_mask_r8: mask,
                    mask_cols,
                    mask_rows,
                    tile_size,
                },
            )
        } else {
            None
        };
        let Ok(mut guard) = presenter_slot.lock() else {
            return None;
        };
        if !attached_flag.load(Ordering::Acquire) || !guard.is_attached() {
            return None;
        }
        let timing = guard
            .present_hybrid(
                surface,
                overlay,
                &self.mobile_dirty_rects_scratch,
                cas_sharpness,
            )
            .ok()?;
        self.mobile_gpu_dims = (w, h);
        self.mobile_gpu_desktop_gen = None;
        if has_roi {
            self.mobile_gpu_lossless_gen = Some(comp_gen);
        }
        self.telemetry.last_gpu_zero_copy = timing.zero_copy || surface.is_zero_copy_gpu();
        Some(SurfacePresentOutput {
            rgba: Some(Arc::from([])),
            gpu_surface: None,
            rgba_width: 0,
            rgba_height: 0,
            used_cas: timing.cas_applied,
        })
    }

    #[cfg(target_os = "macos")]
    fn try_present_desktop_gpu_surface(
        &mut self,
        want_gpu_surface: bool,
        cur_w: u32,
        cur_h: u32,
    ) -> Option<Arc<dyn unbezel_stream_hw::FrameSurface>> {
        if !want_gpu_surface {
            return None;
        }
        if !self.metal_init_attempted {
            self.metal_init_attempted = true;
            self.metal_presenter = unbezel_stream_hw::MacMetalSurfacePresenter::new().ok();
        }
        let presenter = self.metal_presenter.as_ref()?;
        let c = self.receiver.compositor()?;
        let fb = c.framebuffer();
        let expected = (cur_w as usize)
            .saturating_mul(cur_h as usize)
            .saturating_mul(4);
        if fb.len() == expected
            && expected > 0
            && let Ok(out_surf) = presenter.present_bgra_to_surface(fb, cur_w, cur_h)
        {
            self.compositor_rgba_dims = (0, 0);
            self.compositor_rgba_gen = u64::MAX;
            return Some(Arc::new(out_surf));
        }
        None
    }

    #[cfg(not(target_os = "macos"))]
    #[allow(clippy::unused_self)]
    fn try_present_desktop_gpu_surface(
        &mut self,
        _want_gpu_surface: bool,
        _cur_w: u32,
        _cur_h: u32,
    ) -> Option<Arc<dyn unbezel_stream_hw::FrameSurface>> {
        None
    }

    fn prepare_desktop_cpu_rgba(
        &mut self,
        cur_w: u32,
        cur_h: u32,
        scale_target: Option<(u32, u32)>,
    ) -> (Option<Arc<[u8]>>, u32, u32) {
        let Some(c) = self.receiver.compositor() else {
            return (None, cur_w, cur_h);
        };
        let fb = c.framebuffer();
        let expected = (cur_w as usize)
            .saturating_mul(cur_h as usize)
            .saturating_mul(4);
        if fb.len() != expected || expected == 0 {
            return (None, cur_w, cur_h);
        }
        {
            let scratch = Arc::make_mut(&mut self.compositor_rgba_scratch);
            if scratch.len() != expected {
                scratch.resize(expected, 0);
            }
            bgra_to_rgba_opaque_into(fb, scratch);
        }
        self.compositor_rgba_dims = (cur_w, cur_h);
        self.compositor_rgba_gen = self.receiver.compositor_generation();
        if let Some((dst_w, dst_h)) = scale_target {
            let dst_len = (dst_w as usize)
                .saturating_mul(dst_h as usize)
                .saturating_mul(4);
            let buf = self
                .rgba_pool
                .fill_frame(dst_len, |dst| -> Result<(), ()> {
                    self.scale_scratch.scale_rgba_opaque_arc_into(
                        &self.compositor_rgba_scratch,
                        cur_w,
                        cur_h,
                        dst,
                        dst_w,
                        dst_h,
                    );
                    Ok(())
                })
                .ok();
            (buf, dst_w, dst_h)
        } else {
            let buf = self
                .rgba_pool
                .fill_frame(expected, |dst| -> Result<(), ()> {
                    dst.copy_from_slice(&self.compositor_rgba_scratch);
                    Ok(())
                })
                .ok();
            (buf, cur_w, cur_h)
        }
    }

    fn prepare_video_frame(
        &mut self,
        frame_id: u32,
        decoded: &unbezel_stream_hw::DecodedFrame,
    ) -> PreparedVisualFrame {
        let w = decoded.width;
        let h = decoded.height;
        let decode_latency_us = decoded.decode_latency_us;
        let decode_done_ts_us = if decoded.decode_done_ts_us > 0 {
            decoded.decode_done_ts_us
        } else {
            monotonic_now_us()
        };
        let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        let (_, want_gpu_surface, scale_target) = self.presentation.resolve(w, h);

        let has_roi = self.refresh_hybrid_roi_scratch_if_needed(w, h, expected);
        let roi_mask_info = has_roi
            .then(|| self.receiver.hybrid_roi_mask())
            .flatten()
            .map(|(mask, cols, rows, ts)| (mask.to_vec(), cols, rows, ts));
        let roi_ref = roi_mask_info
            .as_ref()
            .map(|(m, c, r, t)| (m.as_slice(), *c, *r, *t));

        let out = if expected == 0 {
            SurfacePresentOutput {
                rgba: None,
                gpu_surface: None,
                rgba_width: 0,
                rgba_height: 0,
                used_cas: false,
            }
        } else if let Some(cpu) = decoded.surface.as_any().downcast_ref::<CpuFrameSurface>() {
            self.prepare_cpu_video_surface(cpu, w, h, expected, scale_target, has_roi, roi_ref)
        } else {
            self.prepare_hw_video_surface(
                &decoded.surface,
                w,
                h,
                expected,
                want_gpu_surface,
                scale_target,
                has_roi,
                roi_ref,
            )
        };

        self.report_vblank_if_available(decode_done_ts_us);
        PreparedVisualFrame {
            frame_id,
            width: w,
            height: h,
            rgba_width: out.rgba_width,
            rgba_height: out.rgba_height,
            decode_us: decode_latency_us,
            rgba: out.rgba,
            gpu_surface: out.gpu_surface,
        }
    }

    fn refresh_hybrid_roi_scratch_if_needed(&mut self, w: u32, h: u32, expected: usize) -> bool {
        let valid_roi = self.receiver.hybrid_roi_mask().is_some()
            && self.receiver.resolution() == (w, h)
            && self
                .receiver
                .compositor()
                .is_some_and(|c| c.framebuffer().len() == expected && expected > 0);
        if !valid_roi {
            return false;
        }
        let comp_gen = self.receiver.compositor_generation();
        if (self.compositor_rgba_dims != (w, h) || self.compositor_rgba_gen != comp_gen)
            && let Some(c) = self.receiver.compositor()
        {
            let scratch = Arc::make_mut(&mut self.compositor_rgba_scratch);
            if scratch.len() != expected {
                scratch.resize(expected, 0);
            }
            bgra_to_rgba_opaque_into(c.framebuffer(), scratch);
            self.compositor_rgba_dims = (w, h);
            self.compositor_rgba_gen = comp_gen;
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_cpu_video_surface(
        &mut self,
        cpu: &CpuFrameSurface,
        w: u32,
        h: u32,
        expected: usize,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> SurfacePresentOutput {
        if let Some(presented) = self.try_present_mobile_gpu_video(cpu, has_roi, roi_mask_info) {
            self.telemetry.last_gpu_cas_active = presented.used_cas;
            return presented;
        }
        let src = cpu.bgra_pixels();
        if src.len() != expected {
            return SurfacePresentOutput {
                rgba: None,
                gpu_surface: None,
                rgba_width: 0,
                rgba_height: 0,
                used_cas: false,
            };
        }
        let sharp_overlay = has_roi.then_some(self.compositor_rgba_scratch.as_slice());
        if let Some((dst_w, dst_h)) = scale_target {
            {
                let scratch = Arc::make_mut(&mut self.video_src_rgba_scratch);
                if scratch.len() != expected {
                    scratch.resize(expected, 0);
                }
                bgra_to_rgba_opaque_into(src, scratch);
                if let (Some(sharp), Some((mask, cols, rows, ts))) = (sharp_overlay, roi_mask_info)
                {
                    overlay_sharp_tiles_into_rgba(scratch, sharp, w, h, mask, cols, rows, ts);
                }
            }
            let dst_len = (dst_w as usize)
                .saturating_mul(dst_h as usize)
                .saturating_mul(4);
            let buf = self
                .rgba_pool
                .fill_frame(dst_len, |dst| -> Result<(), ()> {
                    self.scale_scratch.scale_rgba_opaque_arc_into(
                        &self.video_src_rgba_scratch,
                        w,
                        h,
                        dst,
                        dst_w,
                        dst_h,
                    );
                    Ok(())
                })
                .ok();
            SurfacePresentOutput {
                rgba: buf,
                gpu_surface: None,
                rgba_width: dst_w,
                rgba_height: dst_h,
                used_cas: false,
            }
        } else {
            let buf = self
                .rgba_pool
                .fill_frame(expected, |dst| -> Result<(), ()> {
                    bgra_to_rgba_opaque_into(src, dst);
                    if let (Some(sharp), Some((mask, cols, rows, ts))) =
                        (sharp_overlay, roi_mask_info)
                    {
                        overlay_sharp_tiles_into_rgba(dst, sharp, w, h, mask, cols, rows, ts);
                    }
                    Ok(())
                })
                .ok();
            SurfacePresentOutput {
                rgba: buf,
                gpu_surface: None,
                rgba_width: w,
                rgba_height: h,
                used_cas: false,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_hw_video_surface(
        &mut self,
        surface: &Arc<dyn unbezel_stream_hw::FrameSurface>,
        w: u32,
        h: u32,
        expected: usize,
        want_gpu_surface: bool,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> SurfacePresentOutput {
        let is_gpu = surface.is_zero_copy_gpu();
        self.telemetry.last_gpu_zero_copy = is_gpu;

        if let Some(presented) =
            self.try_present_mobile_gpu_video(&**surface, has_roi, roi_mask_info)
        {
            self.telemetry.last_gpu_cas_active = presented.used_cas;
            return presented;
        }

        #[cfg(target_os = "macos")]
        let presented = self.present_macos_hw_video_surface(
            &**surface,
            is_gpu,
            w,
            h,
            expected,
            want_gpu_surface,
            scale_target,
            has_roi,
            roi_mask_info,
        );

        #[cfg(target_os = "windows")]
        let presented = self.present_windows_hw_video_surface(
            surface,
            is_gpu,
            w,
            h,
            expected,
            want_gpu_surface,
            scale_target,
            has_roi,
            roi_mask_info,
        );

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let presented = {
            let _ = (expected, want_gpu_surface);
            self.present_cpu_readback_hw_video_surface(
                &**surface,
                w,
                h,
                scale_target,
                has_roi,
                roi_mask_info,
            )
        };

        self.telemetry.last_gpu_cas_active = presented.used_cas;
        presented
    }

    #[allow(clippy::too_many_arguments)]
    fn present_cpu_readback_hw_video_surface(
        &mut self,
        surface: &dyn unbezel_stream_hw::FrameSurface,
        w: u32,
        h: u32,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> SurfacePresentOutput {
        let sharp_overlay = has_roi.then_some(self.compositor_rgba_scratch.as_slice());
        let (buf_opt, rw, rh) = read_surface_rgba_for_viewer(
            surface,
            w,
            h,
            scale_target,
            sharp_overlay,
            roi_mask_info,
            &mut self.rgba_pool,
            &mut self.video_src_rgba_scratch,
            &mut self.scale_scratch,
        );
        SurfacePresentOutput {
            rgba: buf_opt,
            gpu_surface: None,
            rgba_width: rw,
            rgba_height: rh,
            used_cas: false,
        }
    }

    #[cfg(target_os = "windows")]
    #[allow(clippy::too_many_arguments)]
    fn present_windows_hw_video_surface(
        &mut self,
        surface: &Arc<dyn unbezel_stream_hw::FrameSurface>,
        is_gpu: bool,
        w: u32,
        h: u32,
        expected: usize,
        want_gpu_surface: bool,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> SurfacePresentOutput {
        if is_gpu && !self.win_composer_init_attempted {
            self.win_composer_init_attempted = true;
            self.win_composer = unbezel_stream_hw::WinD3D11HybridCasComposer::new().ok();
        }
        if is_gpu
            && let Some(presented) = self.try_present_windows_d3d11_surface(
                surface,
                w,
                h,
                expected,
                want_gpu_surface,
                scale_target,
                has_roi,
                roi_mask_info,
            )
        {
            return presented;
        }
        self.present_cpu_readback_hw_video_surface(
            &**surface,
            w,
            h,
            scale_target,
            has_roi,
            roi_mask_info,
        )
    }

    #[cfg(target_os = "windows")]
    #[allow(clippy::too_many_arguments)]
    fn try_present_windows_d3d11_surface(
        &mut self,
        surface: &Arc<dyn unbezel_stream_hw::FrameSurface>,
        w: u32,
        h: u32,
        expected: usize,
        want_gpu_surface: bool,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> Option<SurfacePresentOutput> {
        let cas_sharpness = if self.telemetry.chroma == ChromaFormat::Yuv444 {
            0.0
        } else {
            0.18
        };

        if want_gpu_surface
            && let Some(out) = self.try_present_windows_zero_copy_surface(
                surface,
                has_roi,
                roi_mask_info,
                cas_sharpness,
            )
        {
            return Some(out);
        }

        self.try_present_windows_d3d11_cpu_compose(
            &**surface,
            w,
            h,
            expected,
            scale_target,
            has_roi,
            roi_mask_info,
            cas_sharpness,
        )
    }

    #[cfg(target_os = "windows")]
    fn try_present_windows_zero_copy_surface(
        &self,
        surface: &Arc<dyn unbezel_stream_hw::FrameSurface>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
        cas_sharpness: f32,
    ) -> Option<SurfacePresentOutput> {
        let sharp_overlay =
            (has_roi && roi_mask_info.is_some()).then_some(self.compositor_rgba_scratch.as_slice());
        try_windows_zero_copy_handoff(surface, sharp_overlay.is_some(), cas_sharpness, || {
            let composer = self.win_composer.as_ref()?;
            let (out_surf, timing) = composer
                .compose_hybrid_cas_to_surface(
                    &**surface,
                    sharp_overlay,
                    roi_mask_info,
                    cas_sharpness,
                )
                .ok()?;
            if out_surf.shared_handle() == 0 {
                return None;
            }
            let surf: Arc<dyn unbezel_stream_hw::FrameSurface> = Arc::new(out_surf);
            Some((surf, timing.cas_applied))
        })
    }

    #[cfg(target_os = "windows")]
    #[allow(clippy::too_many_arguments)]
    fn try_present_windows_d3d11_cpu_compose(
        &mut self,
        surface: &dyn unbezel_stream_hw::FrameSurface,
        w: u32,
        h: u32,
        expected: usize,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
        cas_sharpness: f32,
    ) -> Option<SurfacePresentOutput> {
        let composer = self.win_composer.as_ref()?;
        let sharp_overlay =
            (has_roi && roi_mask_info.is_some()).then_some(self.compositor_rgba_scratch.as_slice());
        if let Some((dst_w, dst_h)) = scale_target {
            // Pure video downscale: let `WinDxgiSurface::read_rgba_scaled_into` perform
            // GPU `ID3D11VideoProcessor` downscaling before staging readback.
            let sharp = sharp_overlay?;
            let gpu_res = {
                let scratch = Arc::make_mut(&mut self.video_src_rgba_scratch);
                if scratch.len() != expected {
                    scratch.resize(expected, 0);
                }
                composer.compose_hybrid_cas(
                    surface,
                    Some(sharp),
                    roi_mask_info,
                    cas_sharpness,
                    Some(scratch),
                )
            };
            if let Ok(timing) = gpu_res {
                let dst_len = (dst_w as usize)
                    .saturating_mul(dst_h as usize)
                    .saturating_mul(4);
                let buf = self
                    .rgba_pool
                    .fill_frame(dst_len, |dst| -> Result<(), ()> {
                        self.scale_scratch.scale_rgba_opaque_arc_into(
                            &self.video_src_rgba_scratch,
                            w,
                            h,
                            dst,
                            dst_w,
                            dst_h,
                        );
                        Ok(())
                    })
                    .ok();
                return Some(SurfacePresentOutput {
                    rgba: buf,
                    gpu_surface: None,
                    rgba_width: dst_w,
                    rgba_height: dst_h,
                    used_cas: timing.cas_applied,
                });
            }
            return None;
        }

        let mut cas = false;
        let gpu_res = self.rgba_pool.fill_frame(expected, |dst| {
            composer
                .compose_hybrid_cas(
                    surface,
                    sharp_overlay,
                    roi_mask_info,
                    cas_sharpness,
                    Some(dst),
                )
                .map(|timing| {
                    cas = timing.cas_applied;
                })
        });
        gpu_res.ok().map(|buf| SurfacePresentOutput {
            rgba: Some(buf),
            gpu_surface: None,
            rgba_width: w,
            rgba_height: h,
            used_cas: cas,
        })
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::too_many_arguments)]
    fn present_macos_hw_video_surface(
        &mut self,
        surface: &dyn unbezel_stream_hw::FrameSurface,
        is_gpu: bool,
        w: u32,
        h: u32,
        expected: usize,
        want_gpu_surface: bool,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> SurfacePresentOutput {
        if is_gpu && !self.metal_init_attempted {
            self.metal_init_attempted = true;
            self.metal_presenter = unbezel_stream_hw::MacMetalSurfacePresenter::new().ok();
        }
        if is_gpu
            && let Some(presented) = self.try_present_macos_metal_surface(
                surface,
                w,
                h,
                expected,
                want_gpu_surface,
                scale_target,
                has_roi,
                roi_mask_info,
            )
        {
            return presented;
        }
        self.present_cpu_readback_hw_video_surface(
            surface,
            w,
            h,
            scale_target,
            has_roi,
            roi_mask_info,
        )
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::too_many_arguments)]
    fn try_present_macos_metal_surface(
        &mut self,
        surface: &dyn unbezel_stream_hw::FrameSurface,
        w: u32,
        h: u32,
        expected: usize,
        want_gpu_surface: bool,
        scale_target: Option<(u32, u32)>,
        has_roi: bool,
        roi_mask_info: Option<(&[u8], u32, u32, u32)>,
    ) -> Option<SurfacePresentOutput> {
        let presenter = self.metal_presenter.as_ref()?;
        let cas_sharpness = if self.telemetry.chroma == ChromaFormat::Yuv444 {
            0.0
        } else {
            0.18
        };
        let sharp_overlay = has_roi.then_some(self.compositor_rgba_scratch.as_slice());
        if want_gpu_surface
            && let Ok((out_surf, timing)) = presenter.compose_hybrid_cas_to_surface(
                surface,
                sharp_overlay,
                roi_mask_info,
                cas_sharpness,
            )
        {
            let surf: Arc<dyn unbezel_stream_hw::FrameSurface> = Arc::new(out_surf);
            return Some(SurfacePresentOutput {
                rgba: Some(Arc::from([])),
                gpu_surface: Some(surf),
                rgba_width: 0,
                rgba_height: 0,
                used_cas: timing.cas_applied,
            });
        }
        if let Some((dst_w, dst_h)) = scale_target {
            let gpu_res = {
                let scratch = Arc::make_mut(&mut self.video_src_rgba_scratch);
                if scratch.len() != expected {
                    scratch.resize(expected, 0);
                }
                presenter.compose_hybrid_cas(
                    surface,
                    sharp_overlay,
                    roi_mask_info,
                    cas_sharpness,
                    Some(scratch),
                )
            };
            if let Ok(timing) = gpu_res {
                let dst_len = (dst_w as usize)
                    .saturating_mul(dst_h as usize)
                    .saturating_mul(4);
                let buf = self
                    .rgba_pool
                    .fill_frame(dst_len, |dst| -> Result<(), ()> {
                        self.scale_scratch.scale_rgba_opaque_arc_into(
                            &self.video_src_rgba_scratch,
                            w,
                            h,
                            dst,
                            dst_w,
                            dst_h,
                        );
                        Ok(())
                    })
                    .ok();
                return Some(SurfacePresentOutput {
                    rgba: buf,
                    gpu_surface: None,
                    rgba_width: dst_w,
                    rgba_height: dst_h,
                    used_cas: timing.cas_applied,
                });
            }
            return None;
        }
        let mut cas = false;
        let gpu_res = self.rgba_pool.fill_frame(expected, |dst| {
            presenter
                .compose_hybrid_cas(
                    surface,
                    sharp_overlay,
                    roi_mask_info,
                    cas_sharpness,
                    Some(dst),
                )
                .map(|timing| {
                    cas = timing.cas_applied;
                })
        });
        gpu_res.ok().map(|buf| SurfacePresentOutput {
            rgba: Some(buf),
            gpu_surface: None,
            rgba_width: w,
            rgba_height: h,
            used_cas: cas,
        })
    }

    fn report_vblank_if_available(&mut self, decode_done_ts_us: u64) {
        if !self.telemetry.relay_active
            && let Some(vsync) = ViewerPresentationReader::active_mobile_vsync()
        {
            let sample = vsync.predict_next_vblank_us();
            if sample.is_live {
                self.receiver
                    .set_vsync_nominal_period_us(sample.period_us as f64);
                let _ = self
                    .receiver
                    .report_vblank(decode_done_ts_us, sample.next_vblank_ts_us);
                return;
            }
        }
        #[cfg(target_os = "macos")]
        if !self.telemetry.relay_active
            && let Some(ref dl) = self.display_link_vblank
        {
            let (live, next_vb, period_us) = dl.predict_next_vblank_us();
            if live {
                self.receiver.set_vsync_nominal_period_us(period_us as f64);
                let _ = self.receiver.report_vblank(decode_done_ts_us, next_vb);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = decode_done_ts_us;
    }

    fn handle_audio_frame(&mut self, channels: u8, sample_rate_hz: u32, is_plc: bool, pcm: &[i16]) {
        self.telemetry.audio_frames_rx = self.telemetry.audio_frames_rx.saturating_add(1);
        if is_plc {
            self.telemetry.audio_plc_frames = self.telemetry.audio_plc_frames.saturating_add(1);
        }
        let muted = self.audio_muted.load(Ordering::Acquire);
        if let Some(sink) = self.audio_sink.as_mut() {
            if muted != self.last_muted {
                sink.set_muted(muted);
                self.last_muted = muted;
            }
            if !muted {
                let _ = sink.write_pcm(pcm, channels, sample_rate_hz);
            }
        }
    }

    fn handle_cursor_frame(
        &mut self,
        x: i32,
        y: i32,
        visible: bool,
        shape_id: u64,
        shape: Option<unbezel_stream::CursorShape>,
    ) {
        let shape_rgba = shape.map(|s| UspCursorShapeRgba {
            width: s.width,
            height: s.height,
            hotspot_x: s.hotspot_x,
            hotspot_y: s.hotspot_y,
            rgba: bgra_to_rgba_alpha_arc(&s.pixels),
        });
        if let Some((attached_flag, presenter_slot)) =
            ViewerPresentationReader::active_mobile_gpu_presenter()
            && attached_flag.load(Ordering::Acquire)
        {
            // Single authoritative mobile GPU presenter cursor push:
            // - Fresh shape packets upload directly.
            // - Cached shape switches (`SelectCached` with `shape == None`) resolve from the
            //   receiver compositor's cursor cache when `shape_id` changed.
            // - High-frequency 120 Hz position moves keep `rgba: None` and `width/height = 0` so
            //   `CursorUploadCache` preserves the uploaded texture and hotspot with zero upload.
            let gpu_shape = if let Some(s) = shape_rgba.as_ref() {
                Some((
                    u32::from(s.width),
                    u32::from(s.height),
                    i32::from(s.hotspot_x),
                    i32::from(s.hotspot_y),
                    Arc::clone(&s.rgba),
                ))
            } else if shape_id != 0
                && shape_id != self.mobile_last_cursor_shape_id
                && let Some(comp) = self.receiver.compositor_mut()
                && let Some(cached) = comp.active_cursor_shape()
                && cached.shape_id == shape_id
            {
                Some((
                    u32::from(cached.width),
                    u32::from(cached.height),
                    i32::from(cached.hotspot_x),
                    i32::from(cached.hotspot_y),
                    bgra_to_rgba_alpha_arc(&cached.pixels),
                ))
            } else {
                None
            };
            if let Ok(mut guard) = presenter_slot.lock()
                && guard.is_attached()
            {
                let (w, h, hx, hy, rgba) = match gpu_shape {
                    Some((w, h, hx, hy, rgba)) => {
                        self.mobile_last_cursor_shape_id = shape_id;
                        (w, h, hx, hy, Some(rgba))
                    }
                    None => (0, 0, 0, 0, None),
                };
                guard.update_cursor(HardwareCursorOverlay {
                    x: x as f32,
                    y: y as f32,
                    visible,
                    shape_id,
                    hotspot_x: hx,
                    hotspot_y: hy,
                    width: w,
                    height: h,
                    rgba,
                });
            }
        }
        let _ = self
            .notify_tx
            .send(HubNotification::UspStreamCursor(UspCursorUpdate {
                request_id: self.request_id,
                session_id: self.session_id,
                source: self.target.clone(),
                x,
                y,
                visible,
                shape_id,
                shape: shape_rgba,
            }));
    }

    fn publish_visual_frame(
        &mut self,
        prepared: PreparedVisualFrame,
        is_keyframe: bool,
        visual_from_desktop: bool,
        prep_start: Instant,
    ) -> bool {
        let frame_prep_us = u64::try_from(prep_start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let frame_interval_us = self.telemetry.last_visual_frame_at.map_or(0, |prev| {
            u64::try_from(prev.elapsed().as_micros()).unwrap_or(u64::MAX)
        });
        self.telemetry.last_visual_frame_at = Some(Instant::now());
        if prepared.decode_us > 0 {
            self.telemetry.last_decode_us = prepared.decode_us;
        }
        if frame_interval_us > 0 {
            self.telemetry.last_frame_interval_us = frame_interval_us;
        }
        self.telemetry.record_first_frame_if_needed(
            &self.diag,
            self.log_store.as_deref(),
            prepared.frame_id,
            prepared.width,
            prepared.height,
            prepared.decode_us,
            frame_prep_us,
        );
        self.telemetry.window_frames = self.telemetry.window_frames.saturating_add(1);
        self.telemetry.update_rate_window(&self.receiver, false);

        let Some(rgba) = prepared.rgba else {
            return true;
        };
        self.telemetry.last_frame_prep_us = frame_prep_us;
        self.telemetry.visual_frames += 1;
        self.telemetry.visual_keyframes += u64::from(is_keyframe);
        let telemetry = self.telemetry.build_snapshot(&self.receiver, frame_prep_us);
        self.diag.trace().record_fast(
            if visual_from_desktop {
                TraceEventKind::DesktopRx
            } else {
                TraceEventKind::VideoRx
            },
            self.session_id,
            Some(&self.telemetry.peer_label),
            prepared.frame_id,
            u32::try_from(rgba.len()).unwrap_or(u32::MAX),
            is_keyframe,
            prepared.decode_us,
            frame_prep_us,
            frame_interval_us,
            telemetry.rtt_us,
            None,
        );
        self.telemetry.detect_anomalies(
            &self.diag,
            prepared.frame_id,
            prepared.width,
            prepared.height,
            prepared.rgba_width,
            prepared.rgba_height,
            prepared.decode_us,
            frame_prep_us,
            frame_interval_us,
            visual_from_desktop,
            &telemetry,
        );
        self.telemetry.record_diag_sample(&self.diag, &telemetry);

        let pixels = PresentedPixels {
            revision: self.receiver.resolution_changes_applied(),
            frame_id: prepared.frame_id,
            width: prepared.width,
            height: prepared.height,
            rgba_width: prepared.rgba_width,
            rgba_height: prepared.rgba_height,
            rgba,
            gpu_surface: prepared.gpu_surface,
            from_desktop_compositor: visual_from_desktop,
        };
        if !self.present_pixels(&pixels, telemetry) {
            return false;
        }
        self.last_pixels = Some(pixels);
        self.telemetry.last_telemetry_at = Instant::now();
        true
    }

    fn handle_recv_error(&mut self, err: &StreamError) -> bool {
        if self.stop.stopped() {
            return true;
        }
        if is_fatal_stream_error(err) {
            self.emit_fatal_receiver_error(err);
            return true;
        }
        self.consecutive_recv_errors = self.consecutive_recv_errors.saturating_add(1);
        if self.consecutive_recv_errors >= MAX_CONSECUTIVE_STREAM_ERRORS {
            self.emit_fatal_receiver_error(err);
            return true;
        }
        let _ = self.receiver.send_feedback_ack();
        false
    }

    fn emit_fatal_receiver_error(&mut self, err: &StreamError) {
        let reason = format!("USP receiver error: {err}");
        self.stop_reason = Some(reason.clone());
        let _ = self.notify_tx.send(HubNotification::UspStreamStopped {
            request_id: self.request_id,
            session_id: self.session_id,
            target: self.target.clone(),
            reason,
            is_error: true,
        });
    }

    fn sync_audio_mute_and_idle_refresh(&mut self) -> bool {
        let cur_muted = self.audio_muted.load(Ordering::Acquire);
        if cur_muted != self.last_muted
            && let Some(sink) = self.audio_sink.as_ref()
        {
            sink.set_muted(cur_muted);
            self.last_muted = cur_muted;
        }
        if self
            .last_pixels
            .as_ref()
            .is_some_and(|p| !self.receiver.can_reuse_pixels(p.revision))
        {
            self.last_pixels = None;
        }

        let mut idle_target_resized = false;
        if let Some(ref mut p) = self.last_pixels {
            let pres_now = self.presentation.current();
            let target_px_now = self.presentation.cpu_target_px();
            let comp_bgra = self
                .receiver
                .compositor()
                .map(unbezel_stream::Compositor::framebuffer);
            idle_target_resized = refresh_idle_presented_pixels(
                p,
                pres_now,
                target_px_now,
                comp_bgra,
                &mut self.compositor_rgba_scratch,
                &mut self.compositor_rgba_dims,
                &mut self.rgba_pool,
                &mut self.video_src_rgba_scratch,
                &mut self.scale_scratch,
                &mut self.telemetry.last_gpu_zero_copy,
                &mut self.telemetry.last_gpu_cas_active,
            );
        }

        let needs_pixel_refresh = self.last_pixels.as_ref().is_some_and(|p| {
            idle_target_resized || p.revision != self.receiver.resolution_changes_applied()
        });
        if !needs_pixel_refresh && self.telemetry.last_telemetry_at.elapsed() < TELEMETRY_INTERVAL {
            return true;
        }

        self.telemetry.update_rate_window(&self.receiver, true);
        let telemetry = self
            .telemetry
            .build_snapshot(&self.receiver, self.telemetry.last_frame_prep_us);
        self.telemetry.record_diag_sample(&self.diag, &telemetry);

        if needs_pixel_refresh {
            let new_rev = self.receiver.resolution_changes_applied();
            if let Some(ref mut pixels) = self.last_pixels {
                pixels.revision = new_rev;
            }
            if let Some(ref pixels) = self.last_pixels
                && !self.present_pixels(pixels, telemetry)
            {
                return false;
            }
        } else if self
            .notify_tx
            .send(HubNotification::UspStreamTelemetry {
                request_id: self.request_id,
                target: self.target.clone(),
                telemetry,
            })
            .is_err()
        {
            return false;
        }
        self.telemetry.last_telemetry_at = Instant::now();
        true
    }

    fn present_pixels(
        &self,
        pixels: &PresentedPixels,
        mut telemetry: StreamTelemetrySnapshot,
    ) -> bool {
        let (logical_width, logical_height) = if self.receiver.resolution_changes_applied() > 0 {
            let scale = self.receiver.source_scale_factor().max(0.5);
            (
                ((pixels.width as f32) / scale).round().max(1.0) as u32,
                ((pixels.height as f32) / scale).round().max(1.0) as u32,
            )
        } else {
            (self.logical_width, self.logical_height)
        };
        if pixels.rgba.is_empty() {
            telemetry.presented_width = 0;
            telemetry.presented_height = 0;
        } else {
            telemetry.presented_width = pixels.rgba_width;
            telemetry.presented_height = pixels.rgba_height;
        }
        #[cfg(feature = "verify-stream")]
        if let Some(observer) = &self.observer {
            observer.borrow_mut().frame(
                self.session_id,
                (pixels.width, pixels.height),
                pixels.rgba_width,
                &pixels.rgba,
                pixels.gpu_surface.as_deref(),
            );
        }
        self.first_frame_received.store(true, Ordering::Release);
        self.notify_tx
            .send(HubNotification::UspStreamFrame(UspDecodedFrame {
                request_id: self.request_id,
                session_id: self.session_id,
                source: self.target.clone(),
                frame_id: pixels.frame_id,
                width: pixels.width,
                height: pixels.height,
                rgba_width: pixels.rgba_width,
                rgba_height: pixels.rgba_height,
                logical_width,
                logical_height,
                display_index: self.display_index,
                logical_origin_x: self.logical_origin_x,
                logical_origin_y: self.logical_origin_y,
                rgba: Arc::clone(&pixels.rgba),
                bgra: Arc::clone(&pixels.rgba),
                gpu_surface: pixels.gpu_surface.clone(),
                telemetry,
            }))
            .is_ok()
    }

    fn finish(mut self) {
        self.receiver.shutdown();
        let final_rx = self.receiver.stats().transport;
        self.diag.update_stream_bytes(
            "receiver",
            self.session_id,
            final_rx.rx_bytes,
            final_rx.tx_bytes,
        );
        self.diag
            .mark_stream_stopped("receiver", self.session_id, self.stop_reason.clone());
        let _ = self.notify_tx.send(HubNotification::UspStreamFinalBytes {
            request_id: self.request_id,
            session_id: self.session_id,
            target: self.target.clone(),
            rx_bytes: final_rx.rx_bytes,
            tx_bytes: final_rx.tx_bytes,
        });
        remove_usp_viewer_presentation_slot(self.session_id);
        if let Some(mut sink) = self.audio_sink {
            let _ = sink.stop();
        }
        if self.stop_reason.is_none()
            && let Some((cache_key, cache)) = self.decoder_cache_slot
            && let Some(dec) = self.receiver.into_decoder()
        {
            store_cached_decoder(&cache, cache_key, dec);
        }
    }
}

pub(super) fn spawn_receiver_worker(args: ReceiverWorkerArgs) -> Result<JoinHandle<()>, String> {
    args.active_workers.fetch_add(1, Ordering::AcqRel);
    let active_workers = Arc::clone(&args.active_workers);
    let active_workers_on_err = Arc::clone(&args.active_workers);
    let session_id = args.session_id;
    let presentation = if let Some(ref reader) = args.presentation_reader {
        reader.clone()
    } else if let Some(ref override_atom) = args.target_px_override {
        ViewerPresentationReader::from_detached_atomic(Arc::clone(override_atom), None)
    } else {
        ViewerPresentationReader::for_session(session_id)
    };
    std::thread::Builder::new()
        .name(format!("unbezel-usp-rx-{session_id}"))
        .spawn(move || {
            let _guard = WorkerCountGuard::new(active_workers);
            let _done = FinishFlagGuard(Arc::clone(&args.finished));
            ReceiverPipeline::new(args, presentation).run();
        })
        .map_err(|e| {
            active_workers_on_err.fetch_sub(1, Ordering::AcqRel);
            format!("failed to spawn USP receiver thread: {e}")
        })
}

/// Platform-agnostic decision kernel for Windows zero-copy GPU surface handoff:
/// - Hybrid frames (`has_hybrid_overlay`) MUST succeed through `compose_to_surface` (never passing
///   through the raw un-composited video surface if composition fails).
/// - Pure hardware video frames prefer `compose_to_surface` when CAS sharpening is requested, and
///   otherwise pass `surface` through directly zero-copy when it carries a non-zero DXGI shared
///   handle (`NativeSurfaceHandle::WindowsDxgi { shared_handle != 0 }`).
/// - Unshared or non-DXGI surfaces return `None` so callers fall back cleanly to CPU RGBA.
#[cfg(any(target_os = "windows", test))]
fn try_windows_zero_copy_handoff<F>(
    surface: &Arc<dyn unbezel_stream_hw::FrameSurface>,
    has_hybrid_overlay: bool,
    cas_sharpness: f32,
    compose_to_surface: F,
) -> Option<SurfacePresentOutput>
where
    F: FnOnce() -> Option<(Arc<dyn unbezel_stream_hw::FrameSurface>, bool)>,
{
    let needs_compose = has_hybrid_overlay || cas_sharpness > 0.001;
    if needs_compose && let Some((surf, used_cas)) = compose_to_surface() {
        return Some(SurfacePresentOutput {
            rgba: Some(Arc::from([])),
            gpu_surface: Some(surf),
            rgba_width: 0,
            rgba_height: 0,
            used_cas,
        });
    }
    if !has_hybrid_overlay
        && matches!(
            surface.native_handle(),
            unbezel_stream_hw::NativeSurfaceHandle::WindowsDxgi {
                shared_handle,
                ..
            } if shared_handle != 0
        )
    {
        return Some(SurfacePresentOutput {
            rgba: Some(Arc::from([])),
            gpu_surface: Some(Arc::clone(surface)),
            rgba_width: 0,
            rgba_height: 0,
            used_cas: false,
        });
    }
    None
}

#[cfg(test)]
mod windows_gpu_handoff_tests {
    use super::*;
    use std::any::Any;
    use unbezel_stream_hw::{FrameSurface, NativeSurfaceHandle};

    #[derive(Debug)]
    struct MockDxgiSurface {
        handle: NativeSurfaceHandle,
    }

    impl FrameSurface for MockDxgiSurface {
        fn width(&self) -> u32 {
            1920
        }
        fn height(&self) -> u32 {
            1080
        }
        fn pixel_format(&self) -> PixelFormat {
            PixelFormat::Bgra8
        }
        fn native_handle(&self) -> NativeSurfaceHandle {
            self.handle
        }
        fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
            dst.fill(0xFF);
            Ok(())
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn dxgi_surface(shared_handle: usize) -> Arc<dyn FrameSurface> {
        Arc::new(MockDxgiSurface {
            handle: NativeSurfaceHandle::WindowsDxgi {
                adapter_luid: 0x1234,
                shared_handle,
            },
        })
    }

    #[test]
    fn hybrid_frame_requires_composer_and_never_passes_raw_video_on_failure() {
        let raw = dxgi_surface(0xABCD);
        let composed = dxgi_surface(0xDEAD);

        let ok =
            try_windows_zero_copy_handoff(&raw, true, 0.18, || Some((Arc::clone(&composed), true)))
                .expect("hybrid compose should produce zero-copy surface");
        assert!(ok.used_cas);
        assert_eq!(ok.rgba.as_deref(), Some(&[][..]));
        assert_eq!(ok.rgba_width, 0);
        assert_eq!(ok.rgba_height, 0);
        assert!(Arc::ptr_eq(ok.gpu_surface.as_ref().unwrap(), &composed));

        // Composer failure on a hybrid frame must fall back to CPU RGBA (never emit raw video).
        let failed = try_windows_zero_copy_handoff(&raw, true, 0.18, || None);
        assert!(failed.is_none());
    }

    #[test]
    fn pure_video_uses_composer_when_available_and_falls_back_to_direct_dxgi_passthrough() {
        let raw = dxgi_surface(0xBEEF);
        let composed = dxgi_surface(0xCAFE);

        // 4:2:0 CAS succeeds -> emits composed GPU surface with `used_cas = true`.
        let cas_out = try_windows_zero_copy_handoff(&raw, false, 0.18, || {
            Some((Arc::clone(&composed), true))
        })
        .expect("pure video CAS compose");
        assert!(cas_out.used_cas);
        assert!(Arc::ptr_eq(
            cas_out.gpu_surface.as_ref().unwrap(),
            &composed
        ));

        // 4:2:0 CAS unavailable -> falls back to zero-copy direct passthrough of `raw`.
        let passthrough = try_windows_zero_copy_handoff(&raw, false, 0.18, || None)
            .expect("pure video direct DXGI passthrough");
        assert!(!passthrough.used_cas);
        assert!(Arc::ptr_eq(passthrough.gpu_surface.as_ref().unwrap(), &raw));

        // 4:4:4 (`cas_sharpness == 0.0`) -> skips composer completely and passes through `raw`.
        let mut called = false;
        let direct = try_windows_zero_copy_handoff(&raw, false, 0.0, || {
            called = true;
            None
        })
        .expect("4:4:4 direct DXGI passthrough");
        assert!(!called);
        assert!(!direct.used_cas);
        assert!(Arc::ptr_eq(direct.gpu_surface.as_ref().unwrap(), &raw));

        // Unshared DXGI surface (`shared_handle == 0`) must fall back to CPU RGBA.
        let unshared = dxgi_surface(0);
        assert!(try_windows_zero_copy_handoff(&unshared, false, 0.0, || None).is_none());
    }
}
