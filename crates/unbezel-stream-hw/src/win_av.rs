//! Native Windows hardware cursor capture (`GetCursorInfo` + `GetIconInfo`) and low-latency
//! WASAPI shared loopback audio capture & render backends (`48 kHz` stereo `i16`).
//!
//! All `unsafe` Win32/COM calls are confined to this module; the public surface implements safe
//! [`CursorCaptureSource`], [`AudioCaptureSource`], and [`AudioRenderSink`] traits.

#![allow(unsafe_code)]

use std::fmt;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM,
    WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetIconInfo, GetSystemMetrics, HCURSOR, ICONINFO,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::error::{HwError, HwResult};
use crate::traits::{AudioCaptureSource, AudioRenderSink, CursorCaptureSource};
use crate::types::{AudioChunkMeta, CursorCaptureConfig, CursorSnapshot, monotonic_now_us};

const AUDIO_SAMPLE_RATE: u32 = 48_000;
const AUDIO_CHANNELS: u16 = 2;
const MAX_CURSOR_DIM: u32 = 64;

fn fnv1a_cursor_hash(w: u16, h: u16, hx: u16, hy: u16, bgra: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in [w, h, hx, hy].iter().flat_map(|v| v.to_le_bytes()) {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for &b in bgra {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    if hash == 0 { 1 } else { hash }
}

fn make_48k_stereo_pcm_format() -> WAVEFORMATEX {
    let block_align = AUDIO_CHANNELS * 2;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: AUDIO_CHANNELS,
        nSamplesPerSec: AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: AUDIO_SAMPLE_RATE * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

struct CachedWinCursorShape {
    hcursor_raw: usize,
    shape_id: u64,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    bgra: Vec<u8>,
}

/// Thread-safe Win32 hardware cursor position & shape capturer (`GetCursorInfo` + `GetIconInfo`).
pub struct WinCursorCaptureSource {
    cfg: CursorCaptureConfig,
    cached: Option<CachedWinCursorShape>,
}

impl fmt::Debug for WinCursorCaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinCursorCaptureSource")
            .field("cfg", &self.cfg)
            .field("has_cached_shape", &self.cached.is_some())
            .finish()
    }
}

impl WinCursorCaptureSource {
    /// Creates a Windows cursor capture source mapped onto `cfg`.
    pub const fn new(cfg: CursorCaptureConfig) -> Self {
        Self { cfg, cached: None }
    }

    fn extract_cursor_shape(hcursor: HCURSOR) -> Option<CachedWinCursorShape> {
        let mut ii = ICONINFO::default();
        // SAFETY: `GetIconInfo` populates `ii` and allocates owned GDI bitmaps freed below.
        if unsafe { GetIconInfo(hcursor.into(), &raw mut ii) }.is_err() {
            return None;
        }
        let result = Self::extract_from_icon_info(hcursor.0 as usize, &ii);
        // SAFETY: Free owned bitmaps returned by `GetIconInfo`.
        unsafe {
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor.into());
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(ii.hbmMask.into());
            }
        }
        result
    }

    #[allow(clippy::too_many_lines)]
    fn extract_from_icon_info(hcursor_raw: usize, ii: &ICONINFO) -> Option<CachedWinCursorShape> {
        let has_color = !ii.hbmColor.is_invalid();
        let probe_bmp = if has_color { ii.hbmColor } else { ii.hbmMask };
        if probe_bmp.is_invalid() {
            return None;
        }

        let mut bm = BITMAP::default();
        // SAFETY: `GetObjectW` inspects the GDI bitmap header into `bm`.
        let got = unsafe {
            GetObjectW(
                probe_bmp.into(),
                i32::try_from(size_of::<BITMAP>()).unwrap_or(0),
                Some((&raw mut bm).cast()),
            )
        };
        if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return None;
        }

        let raw_w = bm.bmWidth as u32;
        let raw_h = if has_color {
            bm.bmHeight as u32
        } else {
            (bm.bmHeight as u32) / 2
        };
        if raw_w == 0 || raw_h == 0 {
            return None;
        }

        // SAFETY: Acquire temporary screen DC & compatible memory DC; both released before return.
        let screen_dc = unsafe { GetDC(None) };
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        let mut bgra = if has_color {
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: raw_w.cast_signed(),
                    biHeight: -raw_h.cast_signed(),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = vec![0u8; (raw_w as usize) * (raw_h as usize) * 4];
            // SAFETY: `buf` is exactly `raw_w * raw_h * 4` bytes matching top-down 32-bit BI_RGB.
            let lines = unsafe {
                GetDIBits(
                    mem_dc,
                    ii.hbmColor,
                    0,
                    raw_h,
                    Some(buf.as_mut_ptr().cast()),
                    &raw mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            if lines == 0 {
                buf.clear();
            } else if buf.as_chunks::<4>().0.iter().all(|px| px[3] == 0) && !ii.hbmMask.is_invalid()
            {
                // Legacy non-alpha color cursor: derive alpha from AND mask bitmap.
                let mut mask_bmi = bmi;
                let mut mask_buf = vec![0u8; buf.len()];
                // SAFETY: `mask_buf` matches `raw_w * raw_h * 4`.
                let mlines = unsafe {
                    GetDIBits(
                        mem_dc,
                        ii.hbmMask,
                        0,
                        raw_h,
                        Some(mask_buf.as_mut_ptr().cast()),
                        &raw mut mask_bmi,
                        DIB_RGB_COLORS,
                    )
                };
                if mlines > 0 {
                    for (px, mpx) in buf
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(mask_buf.as_chunks::<4>().0.iter())
                    {
                        px[3] = if mpx[0] == 0 { 0xFF } else { 0x00 };
                    }
                }
            }
            buf
        } else {
            // Monochrome cursor (e.g. I-Beam): top half is AND mask, bottom half is XOR mask.
            let full_h = raw_h * 2;
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: raw_w.cast_signed(),
                    biHeight: -full_h.cast_signed(),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut full = vec![0u8; (raw_w as usize) * (full_h as usize) * 4];
            // SAFETY: `full` is `raw_w * (2 * raw_h) * 4` bytes.
            let lines = unsafe {
                GetDIBits(
                    mem_dc,
                    ii.hbmMask,
                    0,
                    full_h,
                    Some(full.as_mut_ptr().cast()),
                    &raw mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            let half_bytes = (raw_w as usize) * (raw_h as usize) * 4;
            let mut out = vec![0u8; half_bytes];
            if lines > 0 && full.len() >= half_bytes * 2 {
                let (and_half, xor_half) = full.split_at(half_bytes);
                for ((dst, a), x) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(and_half.as_chunks::<4>().0.iter())
                    .zip(xor_half.as_chunks::<4>().0.iter())
                {
                    let and_on = a[0] != 0;
                    let xor_on = x[0] != 0;
                    match (and_on, xor_on) {
                        (false, false) => dst.copy_from_slice(&[0x10, 0x10, 0x10, 0xFF]),
                        (false, true) => dst.copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]),
                        (true, true) => dst.copy_from_slice(&[0xF5, 0x4E, 0x28, 0xFF]),
                        (true, false) => dst.copy_from_slice(&[0, 0, 0, 0]),
                    }
                }
            } else {
                out.clear();
            }
            out
        };
        // SAFETY: Release temporary DCs.
        unsafe {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
        }

        if bgra.is_empty() {
            return None;
        }

        // Downscale cleanly if cursor exceeds 64x64 (e.g., 200%+ HiDPI accessibility cursors).
        let (final_w, final_h, final_hx, final_hy) =
            if raw_w > MAX_CURSOR_DIM || raw_h > MAX_CURSOR_DIM {
                let scale = (MAX_CURSOR_DIM as f32 / raw_w as f32)
                    .min(MAX_CURSOR_DIM as f32 / raw_h as f32);
                let nw = ((raw_w as f32) * scale).round().clamp(1.0, MAX_CURSOR_DIM as f32) as u32;
                let nh = ((raw_h as f32) * scale).round().clamp(1.0, MAX_CURSOR_DIM as f32) as u32;
                let mut resized = vec![0u8; (nw as usize) * (nh as usize) * 4];
                for dy in 0..nh {
                    let sy = ((dy * raw_h) / nh).min(raw_h - 1);
                    for dx in 0..nw {
                        let sx = ((dx * raw_w) / nw).min(raw_w - 1);
                        let src_i = ((sy * raw_w + sx) as usize) * 4;
                        let dst_i = ((dy * nw + dx) as usize) * 4;
                        resized[dst_i..dst_i + 4].copy_from_slice(&bgra[src_i..src_i + 4]);
                    }
                }
                bgra = resized;
                let hx = (((ii.xHotspot as f32) * scale).round() as u32).min(nw - 1);
                let hy = (((ii.yHotspot as f32) * scale).round() as u32).min(nh - 1);
                (nw as u16, nh as u16, hx as u16, hy as u16)
            } else {
                (
                    raw_w as u16,
                    raw_h as u16,
                    ii.xHotspot.min(raw_w - 1) as u16,
                    ii.yHotspot.min(raw_h - 1) as u16,
                )
            };

        let shape_id = fnv1a_cursor_hash(final_w, final_h, final_hx, final_hy, &bgra);
        Some(CachedWinCursorShape {
            hcursor_raw,
            shape_id,
            width: final_w,
            height: final_h,
            hotspot_x: final_hx,
            hotspot_y: final_hy,
            bgra,
        })
    }
}

impl CursorCaptureSource for WinCursorCaptureSource {
    fn capture(&mut self, last_shape_id: u64) -> Option<CursorSnapshot> {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `GetCursorInfo` is thread-safe and writes into `ci`.
        if unsafe { GetCursorInfo(&raw mut ci) }.is_err() {
            return None;
        }
        let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
        // SAFETY: Read-only Win32 virtual-screen origin metrics (`SM_XVIRTUALSCREEN` / `SM_YVIRTUALSCREEN`).
        let (virt_x, virt_y) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
            )
        };
        let (stream_x, stream_y, on_display) = crate::mf_geometry::map_win_cursor_to_stream(
            ci.ptScreenPos.x,
            ci.ptScreenPos.y,
            virt_x,
            virt_y,
            self.cfg.display_origin_x,
            self.cfg.display_origin_y,
            self.cfg.logical_width,
            self.cfg.logical_height,
            self.cfg.stream_width,
            self.cfg.stream_height,
        );

        let hraw = ci.hCursor.0 as usize;
        if visible && hraw != 0 {
            let need_extract = self
                .cached
                .as_ref()
                .is_none_or(|c| c.hcursor_raw != hraw);
            if need_extract && let Some(fresh) = Self::extract_cursor_shape(ci.hCursor) {
                self.cached = Some(fresh);
            }
        }

        if let Some(c) = self.cached.as_ref() {
            Some(CursorSnapshot {
                x: stream_x,
                y: stream_y,
                visible: visible && on_display,
                shape_id: c.shape_id,
                width: c.width,
                height: c.height,
                hotspot_x: c.hotspot_x,
                hotspot_y: c.hotspot_y,
                bgra_pixels: (c.shape_id != last_shape_id).then(|| c.bgra.clone()),
            })
        } else {
            Some(CursorSnapshot {
                x: stream_x,
                y: stream_y,
                visible: visible && on_display,
                shape_id: 0,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                bgra_pixels: None,
            })
        }
    }
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Self {
        // SAFETY: Initialize COM MTA on the calling worker thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches successful `CoInitializeEx` on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Low-latency Windows WASAPI shared loopback system audio capturer (`48 kHz` stereo `i16`).
pub struct WinWasapiLoopbackCapture {
    client: Option<IAudioClient>,
    capture: Option<IAudioCaptureClient>,
    com_guard: Option<ComGuard>,
}

// SAFETY: Created and used exclusively on the dedicated USP sender thread.
unsafe impl Send for WinWasapiLoopbackCapture {}

impl fmt::Debug for WinWasapiLoopbackCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinWasapiLoopbackCapture")
            .field("running", &self.capture.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for WinWasapiLoopbackCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl WinWasapiLoopbackCapture {
    /// Creates an idle WASAPI loopback capturer (call [`AudioCaptureSource::start`] on worker thread).
    pub const fn new() -> Self {
        Self {
            client: None,
            capture: None,
            com_guard: None,
        }
    }
}

impl AudioCaptureSource for WinWasapiLoopbackCapture {
    fn start(&mut self) -> HwResult<()> {
        if self.capture.is_some() {
            return Ok(());
        }
        let com = ComGuard::init();
        let wfx = make_48k_stereo_pcm_format();
        // SAFETY: Standard WASAPI loopback activation on default render endpoint.
        let (client, cap) = unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| {
                    HwError::Capture(format!("WASAPI MMDeviceEnumerator failed: {e}"))
                })?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| HwError::Capture(format!("WASAPI default render endpoint failed: {e}")))?;
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| HwError::Capture(format!("WASAPI Activate IAudioClient failed: {e}")))?;
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &raw const wfx, None)
                .map_err(|e| HwError::Capture(format!("WASAPI loopback Initialize failed: {e}")))?;
            let cap: IAudioCaptureClient = client.GetService().map_err(|e| {
                HwError::Capture(format!("WASAPI GetService IAudioCaptureClient failed: {e}"))
            })?;
            client
                .Start()
                .map_err(|e| HwError::Capture(format!("WASAPI loopback Start failed: {e}")))?;
            (client, cap)
        };
        self.client = Some(client);
        self.capture = Some(cap);
        self.com_guard = Some(com);
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        if let Some(client) = self.client.take() {
            // SAFETY: Best-effort stop on active `IAudioClient`.
            let _ = unsafe { client.Stop() };
        }
        self.capture = None;
        self.com_guard = None;
        Ok(())
    }

    fn drain_pcm(&mut self, out_pcm_i16: &mut Vec<i16>) -> HwResult<Option<AudioChunkMeta>> {
        let Some(cap) = self.capture.as_ref() else {
            return Ok(None);
        };
        let mut total_frames = 0u32;
        loop {
            // SAFETY: Non-blocking `GetNextPacketSize` + `GetBuffer` / `ReleaseBuffer` loop.
            let next_frames = unsafe { cap.GetNextPacketSize() }.unwrap_or(0);
            if next_frames == 0 {
                break;
            }
            let mut data_ptr = ptr::null_mut();
            let mut num_frames = 0u32;
            let mut flags = 0u32;
            let res = unsafe {
                cap.GetBuffer(
                    &raw mut data_ptr,
                    &raw mut num_frames,
                    &raw mut flags,
                    None,
                    None,
                )
            };
            if res.is_err() {
                break;
            }
            let sample_count = (num_frames as usize) * usize::from(AUDIO_CHANNELS);
            if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                out_pcm_i16.resize(out_pcm_i16.len() + sample_count, 0);
            } else {
                let byte_count = sample_count * size_of::<i16>();
                // SAFETY: Buffer contains `byte_count` little-endian 16-bit interleaved PCM bytes.
                let bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_count) };
                out_pcm_i16.reserve(sample_count);
                for pair in bytes.as_chunks::<2>().0 {
                    out_pcm_i16.push(i16::from_le_bytes(*pair));
                }
            }
            total_frames = total_frames.saturating_add(num_frames);
            // SAFETY: Matches preceding `GetBuffer`.
            let _ = unsafe { cap.ReleaseBuffer(num_frames) };
            if total_frames >= 1_920 {
                break;
            }
        }
        if total_frames == 0 {
            Ok(None)
        } else {
            Ok(Some(AudioChunkMeta {
                sample_rate_hz: AUDIO_SAMPLE_RATE,
                channels: AUDIO_CHANNELS as u8,
                frame_samples: total_frames.min(u32::from(u16::MAX)) as u16,
                capture_ts_us: monotonic_now_us(),
            }))
        }
    }
}

impl Drop for WinWasapiLoopbackCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Low-latency Windows WASAPI shared audio output sink (`48 kHz` stereo `i16`).
pub struct WinWasapiAudioRenderer {
    client: Option<IAudioClient>,
    render: Option<IAudioRenderClient>,
    buffer_frames: u32,
    muted: Arc<AtomicBool>,
    com_guard: Option<ComGuard>,
}

// SAFETY: Created and driven on the dedicated USP receiver thread; `muted` is atomic.
unsafe impl Send for WinWasapiAudioRenderer {}

impl fmt::Debug for WinWasapiAudioRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinWasapiAudioRenderer")
            .field("running", &self.render.is_some())
            .field("muted", &self.muted.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for WinWasapiAudioRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl WinWasapiAudioRenderer {
    /// Creates an idle WASAPI audio output sink (call [`AudioRenderSink::start`] on receiver thread).
    pub fn new() -> Self {
        Self {
            client: None,
            render: None,
            buffer_frames: 0,
            muted: Arc::new(AtomicBool::new(false)),
            com_guard: None,
        }
    }
}

impl AudioRenderSink for WinWasapiAudioRenderer {
    fn start(&mut self) -> HwResult<()> {
        if self.render.is_some() {
            return Ok(());
        }
        let com = ComGuard::init();
        let wfx = make_48k_stereo_pcm_format();
        // SAFETY: Standard WASAPI shared-mode render initialization with OS resampler.
        let (client, render, buf_frames) = unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| {
                    HwError::Backend {
                        code: e.code().0,
                        message: format!("WASAPI MMDeviceEnumerator failed: {e}"),
                    }
                })?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| HwError::Backend {
                    code: e.code().0,
                    message: format!("WASAPI default render failed: {e}"),
                })?;
            let client: IAudioClient =
                device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| HwError::Backend {
                        code: e.code().0,
                        message: format!("WASAPI Activate failed: {e}"),
                    })?;
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 250_000, 0, &raw const wfx, None)
                .map_err(|e| HwError::Backend {
                    code: e.code().0,
                    message: format!("WASAPI render Initialize failed: {e}"),
                })?;
            let buf_frames = client.GetBufferSize().map_err(|e| HwError::Backend {
                code: e.code().0,
                message: format!("WASAPI GetBufferSize failed: {e}"),
            })?;
            let render: IAudioRenderClient = client.GetService().map_err(|e| HwError::Backend {
                code: e.code().0,
                message: format!("WASAPI GetService IAudioRenderClient failed: {e}"),
            })?;
            client.Start().map_err(|e| HwError::Backend {
                code: e.code().0,
                message: format!("WASAPI render Start failed: {e}"),
            })?;
            (client, render, buf_frames)
        };
        self.client = Some(client);
        self.render = Some(render);
        self.buffer_frames = buf_frames;
        self.com_guard = Some(com);
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        if let Some(client) = self.client.take() {
            // SAFETY: Best-effort stop on active `IAudioClient`.
            let _ = unsafe { client.Stop() };
        }
        self.render = None;
        self.buffer_frames = 0;
        self.com_guard = None;
        Ok(())
    }

    fn write_pcm(&mut self, pcm_i16: &[i16], channels: u8, sample_rate_hz: u32) -> HwResult<()> {
        if self.muted.load(Ordering::Acquire)
            || pcm_i16.is_empty()
            || channels != 2
            || sample_rate_hz != AUDIO_SAMPLE_RATE
        {
            return Ok(());
        }
        let (Some(client), Some(render)) = (self.client.as_ref(), self.render.as_ref()) else {
            return Ok(());
        };
        let req_frames = (pcm_i16.len() / 2) as u32;
        // SAFETY: Query available buffer space and copy interleaved 16-bit PCM frames.
        unsafe {
            let padding = client.GetCurrentPadding().unwrap_or(self.buffer_frames);
            let avail = self.buffer_frames.saturating_sub(padding);
            let write_frames = req_frames.min(avail);
            if write_frames == 0 {
                return Ok(());
            }
            if let Ok(dst_ptr) = render.GetBuffer(write_frames) {
                let byte_count = (write_frames as usize) * 2 * size_of::<i16>();
                // SAFETY: `dst_ptr` holds `write_frames` stereo 16-bit PCM frames; byte copy avoids alignment assumptions.
                ptr::copy_nonoverlapping(pcm_i16.as_ptr().cast::<u8>(), dst_ptr, byte_count);
                let _ = render.ReleaseBuffer(write_frames, 0);
            }
        }
        Ok(())
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }
}

impl Drop for WinWasapiAudioRenderer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
