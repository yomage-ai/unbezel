//! Cross-platform mobile GPU presentation, lock-free audio ring, Vsync PLL clock bridge,
//! and cursor/dirty-rect upload state shared across iOS (`Metal`) and Android (`GLES3`).
//!
//! All types in this module are 100% safe Rust and compile on every target so desktop unit tests
//! validate mobile lifecycle invariants (such as `MobileLifecycle.tla::NoGpuSubmitAfterDetach`),
//! viewport projection math, 45 ms low-latency SPSC audio trimming, and 120 Hz cursor shape
//! upload deduplication directly in `cargo test -p unbezel-stream-hw`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU32, AtomicU64, Ordering};

use crate::error::{HwError, HwResult};
use crate::types::{
    DirtyRect, FrameSurface, GpuComposeTiming, HardwareCursorOverlay, MobileNativeSurface,
    PixelFormat, ViewportTransform, VsyncSample, monotonic_now_us,
};
use crate::win_present::{HybridOverlayInput, sanitize_cas_sharpness};

/// Canonical mobile/desktop remote audio sample rate (`48 kHz`).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;

/// Canonical interleaved stereo channel count (`2`).
pub const AUDIO_CHANNELS: usize = 2;

/// Power-of-two capacity (`32_768` interleaved `i16` samples ~= `341 ms` at 48 kHz stereo).
const AUDIO_SPSC_CAPACITY: usize = 1 << 15;
const AUDIO_SPSC_MASK: usize = AUDIO_SPSC_CAPACITY - 1;

/// Maximum queued audio latency (`45 ms` = `4_320` interleaved stereo `i16` samples).
/// Samples older than this window are automatically trimmed on the consumer side to cap latency.
pub const AUDIO_MAX_QUEUED_SAMPLES: usize =
    (AUDIO_SAMPLE_RATE_HZ as usize) * AUDIO_CHANNELS * 45 / 1000;

/// Wait-free, lock-free single-producer single-consumer (SPSC) ring buffer for 48 kHz stereo PCM.
///
/// Designed specifically for real-time OS audio callbacks (`AAudio` / `AudioQueue`):
/// - Zero mutex locks and zero heap allocations on both `push_pcm` and `pop_pcm`.
/// - Automatically trims backlog exceeding `45 ms` ([`AUDIO_MAX_QUEUED_SAMPLES`]) while strictly
///   preserving stereo `[L, R]` frame alignment.
/// - Drains incoming samples silently while muted so unmuting immediately plays live audio.
pub struct AudioSpscRing {
    storage: Box<[AtomicI16]>,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    muted: AtomicBool,
    dropped_samples: AtomicU64,
}

impl fmt::Debug for AudioSpscRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioSpscRing")
            .field("capacity_samples", &AUDIO_SPSC_CAPACITY)
            .field("queued_samples", &self.queued_samples())
            .field("muted", &self.is_muted())
            .field(
                "dropped_samples",
                &self.dropped_samples.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl Default for AudioSpscRing {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSpscRing {
    /// Allocates an empty lock-free 48 kHz stereo SPSC audio ring buffer.
    pub fn new() -> Self {
        let mut storage = Vec::with_capacity(AUDIO_SPSC_CAPACITY);
        for _ in 0..AUDIO_SPSC_CAPACITY {
            storage.push(AtomicI16::new(0));
        }
        Self {
            storage: storage.into_boxed_slice(),
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            muted: AtomicBool::new(false),
            dropped_samples: AtomicU64::new(0),
        }
    }

    /// Toggles instant output muting without tearing down the audio callback stream.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    /// Returns `true` when output is muted.
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Approximate number of interleaved `i16` samples currently buffered.
    pub fn queued_samples(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        usize::try_from(w.saturating_sub(r)).unwrap_or(AUDIO_SPSC_CAPACITY)
    }

    /// Cumulative count of stale samples trimmed to preserve the 45 ms latency ceiling.
    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples.load(Ordering::Relaxed)
    }

    /// Enqueues stereo-aligned interleaved `i16` PCM samples from the producer (network/Opus) thread.
    ///
    /// Never blocks or acquires locks. If `pcm` exceeds [`AUDIO_MAX_QUEUED_SAMPLES`], only the
    /// freshest `45 ms` stereo-aligned tail is pushed.
    pub fn push_pcm(&self, mut pcm: &[i16]) -> usize {
        // Keep strict stereo `[L, R]` alignment.
        let aligned_len = pcm.len() & !1usize;
        if aligned_len == 0 || self.is_muted() {
            return 0;
        }
        pcm = &pcm[..aligned_len];
        if pcm.len() > AUDIO_MAX_QUEUED_SAMPLES {
            let trim = (pcm.len() - AUDIO_MAX_QUEUED_SAMPLES) & !1usize;
            self.dropped_samples
                .fetch_add(trim as u64, Ordering::Relaxed);
            pcm = &pcm[trim..];
        }

        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = usize::try_from(w.saturating_sub(r)).unwrap_or(AUDIO_SPSC_CAPACITY);
        let free = AUDIO_SPSC_CAPACITY.saturating_sub(used) & !1usize;
        let to_write = pcm.len().min(free);
        if to_write < pcm.len() {
            let skipped = (pcm.len() - to_write) & !1usize;
            self.dropped_samples
                .fetch_add(skipped as u64, Ordering::Relaxed);
            // Prefer the freshest audio tail when the consumer has fallen far behind.
            pcm = &pcm[pcm.len() - to_write..];
        }

        for (i, &sample) in pcm.iter().enumerate() {
            let idx = (usize::try_from(w).unwrap_or(0).wrapping_add(i)) & AUDIO_SPSC_MASK;
            self.storage[idx].store(sample, Ordering::Relaxed);
        }
        self.write_pos
            .store(w.wrapping_add(to_write as u64), Ordering::Release);
        to_write
    }

    /// Reads interleaved `i16` samples into `dst` from the real-time audio callback thread.
    ///
    /// Automatically trims backlog above `45 ms` ([`AUDIO_MAX_QUEUED_SAMPLES`]), zero-fills on
    /// underrun or mute, and returns the number of live (non-zero-padded) samples consumed.
    pub fn pop_pcm(&self, dst: &mut [i16]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let muted = self.is_muted();
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let mut avail = usize::try_from(w.saturating_sub(r)).unwrap_or(AUDIO_SPSC_CAPACITY);

        // Enforce 45 ms maximum queue depth directly on the consumer side (race-free SPSC).
        if avail > AUDIO_MAX_QUEUED_SAMPLES {
            let mut drop_n = avail - AUDIO_MAX_QUEUED_SAMPLES;
            drop_n = (drop_n + 1) & !1usize;
            if drop_n > avail {
                drop_n = avail & !1usize;
            }
            r = r.wrapping_add(drop_n as u64);
            avail = avail.saturating_sub(drop_n);
            self.dropped_samples
                .fetch_add(drop_n as u64, Ordering::Relaxed);
        }

        let to_read = avail.min(dst.len());
        if muted {
            dst.fill(0);
            self.read_pos
                .store(r.wrapping_add(to_read as u64), Ordering::Release);
            return 0;
        }

        for (i, slot) in dst.iter_mut().take(to_read).enumerate() {
            let idx = (usize::try_from(r).unwrap_or(0).wrapping_add(i)) & AUDIO_SPSC_MASK;
            *slot = self.storage[idx].load(Ordering::Relaxed);
        }
        if to_read < dst.len() {
            dst[to_read..].fill(0);
        }
        self.read_pos
            .store(r.wrapping_add(to_read as u64), Ordering::Release);
        to_read
    }

    /// Clears queued audio logically from the consumer side.
    pub fn reset_consumer(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
    }
}

/// Lock-free display `VBlank` clock bridge feeding closed-loop 60/120 Hz `VsyncPll` phase locking
/// from iOS `CADisplayLink` or Android `AChoreographer_postFrameCallback64`.
pub struct VsyncClockBridge {
    last_vblank_ts_us: AtomicU64,
    last_report_ts_us: AtomicU64,
    period_us: AtomicU64,
    refresh_hz: AtomicU32,
    has_sample: AtomicBool,
}

impl fmt::Debug for VsyncClockBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VsyncClockBridge")
            .field("refresh_hz", &self.refresh_hz())
            .field("period_us", &self.period_us.load(Ordering::Relaxed))
            .field(
                "last_vblank_ts_us",
                &self.last_vblank_ts_us.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl VsyncClockBridge {
    /// Creates a new `VSync` bridge initialized with nominal `initial_hz` (clamped to `24..=240`).
    pub fn new(initial_hz: u32) -> Self {
        let hz = initial_hz.clamp(24, 240);
        let period_us = 1_000_000u64 / u64::from(hz);
        Self {
            last_vblank_ts_us: AtomicU64::new(0),
            last_report_ts_us: AtomicU64::new(0),
            period_us: AtomicU64::new(period_us),
            refresh_hz: AtomicU32::new(hz),
            has_sample: AtomicBool::new(false),
        }
    }

    /// Records a hardware `VBlank` event where `vblank_ts_us` is already in the
    /// [`monotonic_now_us`] epoch and `period_us` is the display refresh period (`4_000..=50_000` us).
    ///
    /// Lock-free and safe to call directly from `CADisplayLink` or `AChoreographer` callbacks.
    pub fn report_vblank(&self, vblank_ts_us: u64, period_us: u64) {
        self.report_vblank_at(vblank_ts_us, period_us, monotonic_now_us());
    }

    /// Deterministic clock-injected variant of [`Self::report_vblank`] for unit testing.
    pub fn report_vblank_at(&self, vblank_ts_us: u64, period_us: u64, now_us: u64) {
        let clamped_period = period_us.clamp(4_167, 41_667);
        let hz = ((1_000_000u64 + clamped_period / 2) / clamped_period).clamp(24, 240) as u32;
        self.period_us.store(clamped_period, Ordering::Release);
        self.refresh_hz.store(hz, Ordering::Release);
        self.last_vblank_ts_us
            .store(vblank_ts_us, Ordering::Release);
        self.last_report_ts_us.store(now_us, Ordering::Release);
        self.has_sample.store(true, Ordering::Release);
    }

    /// Records a hardware `VBlank` reported as a relative `delta_us` from "now" (useful when the
    /// OS callback delivers timestamps in `mach_absolute_time` or `CLOCK_MONOTONIC` rather than
    /// `monotonic_now_us()`).
    pub fn report_vblank_delta(&self, delta_to_next_vblank_us: u64, period_us: u64) {
        let now_us = monotonic_now_us();
        let clamped_period = period_us.clamp(4_167, 41_667);
        let clamped_delta = delta_to_next_vblank_us.min(clamped_period.saturating_mul(2));
        self.report_vblank_at(now_us.saturating_add(clamped_delta), clamped_period, now_us);
    }

    /// Returns the most recently observed display refresh rate in Hz (`24..=240`).
    pub fn refresh_hz(&self) -> u32 {
        self.refresh_hz.load(Ordering::Acquire).clamp(24, 240)
    }

    /// Predicts the next hardware `VBlank` timestamp in the [`monotonic_now_us`] clock epoch.
    pub fn predict_next_vblank_us(&self) -> VsyncSample {
        self.predict_next_vblank_at(monotonic_now_us())
    }

    /// Deterministic clock-injected variant of [`Self::predict_next_vblank_us`].
    pub fn predict_next_vblank_at(&self, now_us: u64) -> VsyncSample {
        let has_sample = self.has_sample.load(Ordering::Acquire);
        let period_us = self.period_us.load(Ordering::Acquire).clamp(4_167, 41_667);
        let refresh_hz = self.refresh_hz();
        let last_vblank = self.last_vblank_ts_us.load(Ordering::Acquire);
        let last_report = self.last_report_ts_us.load(Ordering::Acquire);

        // Reject stale callbacks (app backgrounded / paused display link) after 6 periods or 150 ms.
        let stale_limit_us = period_us.saturating_mul(6).max(150_000);
        if !has_sample
            || now_us < last_report
            || now_us.saturating_sub(last_report) > stale_limit_us
        {
            return VsyncSample {
                is_live: false,
                next_vblank_ts_us: now_us.saturating_add(period_us / 2),
                period_us,
                refresh_hz,
            };
        }

        let next_vblank = if last_vblank <= now_us {
            let elapsed = now_us - last_vblank;
            let steps = (elapsed / period_us) + 1;
            last_vblank.saturating_add(steps.saturating_mul(period_us))
        } else {
            let delta = last_vblank - now_us;
            if delta > period_us.saturating_mul(2) {
                now_us.saturating_add(delta % period_us)
            } else {
                last_vblank
            }
        };

        VsyncSample {
            is_live: true,
            next_vblank_ts_us: next_vblank,
            period_us,
            refresh_hz,
        }
    }
}

/// Deduplicates cursor bitmap uploads so 120 Hz pointer motion performs zero GPU texture uploads
/// and only re-uploads when `shape_id` changes with valid `RGBA8` pixels.
#[derive(Debug, Default)]
pub struct CursorUploadCache {
    visible: bool,
    x: f32,
    y: f32,
    hotspot_x: i32,
    hotspot_y: i32,
    width: u32,
    height: u32,
    uploaded_shape_id: u64,
    has_texture: bool,
    upload_count: u64,
}

/// Action returned by [`CursorUploadCache::update`] telling the GPU backend whether a texture
/// upload is required before updating cursor uniforms.
#[derive(Debug, Clone)]
pub enum CursorUploadAction {
    /// Only uniform position/visibility/hotspot changed (zero texture upload).
    PositionOnly,
    /// New cursor shape arrived and must be uploaded to the GPU RGBA8 cursor texture.
    UploadTexture {
        shape_id: u64,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
    },
}

impl CursorUploadCache {
    /// Creates an empty cursor state cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates cursor position/visibility and returns [`CursorUploadAction::UploadTexture`] ONLY
    /// when `cursor.shape_id` changed (or no texture has been uploaded yet) and `cursor.rgba` is
    /// a valid `width * height * 4` bitmap.
    pub fn update(&mut self, cursor: &HardwareCursorOverlay) -> CursorUploadAction {
        self.visible = cursor.visible;
        self.x = if cursor.x.is_finite() { cursor.x } else { 0.0 };
        self.y = if cursor.y.is_finite() { cursor.y } else { 0.0 };

        if cursor.shape_id != 0
            && (cursor.shape_id != self.uploaded_shape_id || !self.has_texture)
            && cursor.has_valid_rgba()
            && let Some(ref rgba) = cursor.rgba
        {
            self.hotspot_x = cursor.hotspot_x;
            self.hotspot_y = cursor.hotspot_y;
            self.width = cursor.width;
            self.height = cursor.height;
            self.uploaded_shape_id = cursor.shape_id;
            self.has_texture = true;
            self.upload_count = self.upload_count.saturating_add(1);
            return CursorUploadAction::UploadTexture {
                shape_id: cursor.shape_id,
                width: cursor.width,
                height: cursor.height,
                rgba: Arc::clone(rgba),
            };
        }

        // Preserve cached hotspot on lightweight move-only updates (`width == 0 && height == 0`).
        if cursor.width > 0 && cursor.height > 0 {
            self.hotspot_x = cursor.hotspot_x;
            self.hotspot_y = cursor.hotspot_y;
        }

        CursorUploadAction::PositionOnly
    }

    /// Resets GPU texture presence (e.g. after EGL context recreation or Metal device reset).
    pub fn invalidate_gpu_texture(&mut self) {
        self.has_texture = false;
        self.uploaded_shape_id = 0;
    }

    /// Current cursor visibility flag.
    pub const fn visible(&self) -> bool {
        self.visible && self.has_texture && self.width > 0 && self.height > 0
    }

    /// Current cursor hotspot position in remote source pixels.
    pub const fn position(&self) -> (f32, f32) {
        (self.x, self.y)
    }

    /// Current cursor hotspot offset in cursor bitmap pixels.
    pub const fn hotspot(&self) -> (i32, i32) {
        (self.hotspot_x, self.hotspot_y)
    }

    /// Current uploaded cursor bitmap dimensions in pixels.
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Total GPU cursor texture uploads performed (telemetry / test verification).
    pub const fn upload_count(&self) -> u64 {
        self.upload_count
    }
}

/// Strategy for uploading CPU lossless RGBA8 pixels into a GPU texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyUploadPlan {
    /// Upload the full `width x height` frame in one contiguous call (first frame, resize, or
    /// dirty area >= 75% of the frame).
    FullFrame,
    /// Upload only the clamped non-empty dirty sub-rectangles via `replaceRegion` / `glTexSubImage2D`.
    SubRects(Vec<DirtyRect>),
}

/// Computes an optimal GPU texture upload plan for a `width x height` lossless frame.
///
/// Forces [`DirtyUploadPlan::FullFrame`] when `texture_reallocated` is true, `dirty_rects` is
/// empty, or the combined dirty rect area covers at least 75% of the frame.
pub fn plan_dirty_rect_upload(
    width: u32,
    height: u32,
    dirty_rects: &[DirtyRect],
    texture_reallocated: bool,
) -> DirtyUploadPlan {
    if texture_reallocated || dirty_rects.is_empty() || width == 0 || height == 0 {
        return DirtyUploadPlan::FullFrame;
    }
    let frame_area = u64::from(width) * u64::from(height);
    let mut clamped = Vec::with_capacity(dirty_rects.len());
    let mut total_dirty_area = 0u64;
    for rect in dirty_rects {
        if let Some(r) = rect.clamp_to(width, height) {
            total_dirty_area = total_dirty_area.saturating_add(r.area());
            clamped.push(r);
        }
    }
    if clamped.is_empty() || total_dirty_area.saturating_mul(4) >= frame_area.saturating_mul(3) {
        DirtyUploadPlan::FullFrame
    } else {
        DirtyUploadPlan::SubRects(clamped)
    }
}

/// Unified mobile zero-copy GPU presentation interface implemented by iOS (`CAMetalLayer` + Metal)
/// and Android (`ANativeWindow` + EGL/GLES3).
///
/// # Lifecycle Invariant (`MobileLifecycle.tla::NoGpuSubmitAfterDetach`)
/// - Before `attach_surface(...)` succeeds or after `detach_sync()` returns, `is_attached()` MUST
///   be `false` and both `present_hybrid(...)` and `present_rgba_dirty(...)` MUST reject submissions
///   without dispatching any GPU command buffer or EGL swap.
/// - `detach_sync()` MUST synchronously drain all in-flight GPU work (Metal `waitUntilCompleted` /
///   EGL `eglMakeCurrent(NO_SURFACE)` + `eglDestroySurface` + `ANativeWindow_release`) before
///   returning so iOS backgrounding never triggers `0xdead10cc` and Android `surfaceDestroyed`
///   never triggers `BufferQueue abandoned`.
pub trait MobileSurfacePresenter: Send + fmt::Debug {
    /// Human-readable GPU presentation backend identifier.
    fn backend_name(&self) -> &'static str;

    /// Attaches (or re-attaches) the presenter to a mobile OS native presentation surface.
    fn attach_surface(
        &mut self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> HwResult<()>;

    /// Updates drawable pixel dimensions and display scale factor (e.g. orientation change).
    fn resize(&mut self, width: u32, height: u32, scale: f32) -> HwResult<()>;

    /// Updates GPU pinch-to-zoom, pan, and 2.2x circular precision loupe parameters.
    fn set_viewport_transform(&mut self, transform: ViewportTransform);

    /// Returns the currently active sanitized [`ViewportTransform`].
    fn viewport_transform(&self) -> ViewportTransform;

    /// Updates the decoupled 120 Hz remote hardware cursor overlay.
    ///
    /// Texture upload occurs ONLY when `shape_id` changes and `rgba` is `Some`.
    fn update_cursor(&mut self, cursor: HardwareCursorOverlay);

    /// Presents a decoded hardware video surface with optional single-pass `R8UI` lossless tile
    /// overlay, incremental dirty-rect lossless upload, AMD `FidelityFX` CAS, GPU viewport
    /// zoom/pan, 2.2x circular loupe, and 120 Hz hardware cursor overlay.
    fn present_hybrid(
        &mut self,
        video_surface: &dyn FrameSurface,
        overlay: Option<HybridOverlayInput<'_>>,
        dirty_rects: &[DirtyRect],
        cas_sharpness: f32,
    ) -> HwResult<GpuComposeTiming>;

    /// Presents a pure lossless `RGBA8` frame with incremental dirty-rect upload, GPU viewport
    /// zoom/pan, 2.2x circular loupe, and 120 Hz hardware cursor overlay.
    fn present_rgba_dirty(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        dirty_rects: &[DirtyRect],
    ) -> HwResult<GpuComposeTiming>;

    /// Performs an on-demand single-frame GPU->CPU BGRA8 readback of the most recently presented
    /// video frame (e.g. offscreen FBO + PBO on Android during motion -> still transition to seed
    /// `UspReceiver`'s lossless `Compositor` for 0-error `HybridAdaptive`).
    ///
    /// Returns `(width, height)` populated into `dst[..width * height * 4]`.
    fn read_last_frame_bgra_into(&mut self, dst: &mut [u8]) -> HwResult<(u32, u32)>;

    /// Returns `true` when attached to a live OS surface and accepting GPU frames.
    fn is_attached(&self) -> bool;

    /// Synchronously drains all in-flight GPU work and detaches/releases the native surface.
    ///
    /// Guaranteed idempotent; never panics or unwraps locks.
    fn detach_sync(&mut self);
}

/// Deterministic pure-Rust headless implementation of [`MobileSurfacePresenter`] for unit testing
/// and cross-platform verification of `NoGpuSubmitAfterDetach`, dirty-rect upload planning, cursor
/// shape upload dedup, and viewport projection invariants.
pub struct HeadlessMobilePresenter {
    attached: bool,
    width: u32,
    height: u32,
    scale: f32,
    transform: ViewportTransform,
    cursor: CursorUploadCache,
    last_frame_w: u32,
    last_frame_h: u32,
    last_frame_bgra: Vec<u8>,
    submitted_frames: u64,
    cached_re_presents: u64,
    last_upload_was_partial: bool,
}

impl fmt::Debug for HeadlessMobilePresenter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeadlessMobilePresenter")
            .field("attached", &self.attached)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("scale", &self.scale)
            .field("submitted_frames", &self.submitted_frames)
            .field("cursor_uploads", &self.cursor.upload_count())
            .finish_non_exhaustive()
    }
}

impl Default for HeadlessMobilePresenter {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessMobilePresenter {
    /// Creates a detached headless mobile presenter for testing.
    pub fn new() -> Self {
        Self {
            attached: false,
            width: 0,
            height: 0,
            scale: 1.0,
            transform: ViewportTransform::default(),
            cursor: CursorUploadCache::new(),
            last_frame_w: 0,
            last_frame_h: 0,
            last_frame_bgra: Vec::new(),
            submitted_frames: 0,
            cached_re_presents: 0,
            last_upload_was_partial: false,
        }
    }

    /// Number of GPU frames submitted while attached.
    pub const fn submitted_frames(&self) -> u64 {
        self.submitted_frames
    }

    /// Number of zero-copy static cached frame re-presents triggered by viewport/cursor/resize
    /// updates while attached with a cached frame (`last_frame_w > 0 && last_frame_h > 0`).
    pub const fn cached_re_present_count(&self) -> u64 {
        self.cached_re_presents
    }

    /// Number of cursor shape texture uploads executed.
    pub const fn cursor_upload_count(&self) -> u64 {
        self.cursor.upload_count()
    }

    /// Whether the most recent lossless upload used partial dirty-rect updates.
    pub const fn last_upload_was_partial(&self) -> bool {
        self.last_upload_was_partial
    }

    #[inline]
    fn re_present_cached_frame(&mut self) {
        if self.attached && self.last_frame_w > 0 && self.last_frame_h > 0 {
            self.cached_re_presents = self.cached_re_presents.saturating_add(1);
        }
    }
}

impl MobileSurfacePresenter for HeadlessMobilePresenter {
    fn backend_name(&self) -> &'static str {
        "Headless Mobile Reference Presenter"
    }

    fn attach_surface(
        &mut self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> HwResult<()> {
        let valid_ptr = match surface {
            MobileNativeSurface::IosMetalLayer { layer_ptr } => layer_ptr != 0,
            MobileNativeSurface::AndroidNativeWindow { window_ptr }
            | MobileNativeSurface::AndroidExternalOesWindow { window_ptr, .. } => window_ptr != 0,
        };
        if !valid_ptr || width == 0 || height == 0 {
            return Err(HwError::InvalidInput(
                "attach_surface requires non-null surface handle and non-zero dimensions"
                    .to_owned(),
            ));
        }
        self.width = width;
        self.height = height;
        self.scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        self.attached = true;
        Ok(())
    }

    fn resize(&mut self, width: u32, height: u32, scale: f32) -> HwResult<()> {
        if width == 0 || height == 0 {
            return Err(HwError::InvalidInput(
                "resize dimensions must be non-zero".to_owned(),
            ));
        }
        self.width = width;
        self.height = height;
        if scale.is_finite() && scale > 0.0 {
            self.scale = scale;
        }
        self.re_present_cached_frame();
        Ok(())
    }

    fn set_viewport_transform(&mut self, transform: ViewportTransform) {
        let sanitized = transform.sanitized();
        if sanitized != self.transform {
            self.transform = sanitized;
            self.re_present_cached_frame();
        }
    }

    fn viewport_transform(&self) -> ViewportTransform {
        self.transform
    }

    fn update_cursor(&mut self, cursor: HardwareCursorOverlay) {
        let was_visible = self.cursor.visible();
        let prev_pos = self.cursor.position();
        let prev_hot = self.cursor.hotspot();
        let uploaded = matches!(
            self.cursor.update(&cursor),
            CursorUploadAction::UploadTexture { .. }
        );
        let now_visible = self.cursor.visible();
        let changed = uploaded
            || was_visible != now_visible
            || (now_visible
                && (self.cursor.position() != prev_pos || self.cursor.hotspot() != prev_hot));
        if changed {
            self.re_present_cached_frame();
        }
    }

    fn present_hybrid(
        &mut self,
        video_surface: &dyn FrameSurface,
        overlay: Option<HybridOverlayInput<'_>>,
        dirty_rects: &[DirtyRect],
        cas_sharpness: f32,
    ) -> HwResult<GpuComposeTiming> {
        if !self.attached {
            return Err(HwError::Surface(
                "mobile surface presenter is detached; GPU submit blocked".to_owned(),
            ));
        }
        let w = video_surface.width();
        let h = video_surface.height();
        let (sharp_tiles, video_tiles, hybrid_mask_applied) = if let Some(ov) = overlay {
            let (s, v) = ov.validate_and_count(w, h)?;
            (s, v, true)
        } else {
            (0, 0, false)
        };
        let reallocated = self.last_frame_w != w || self.last_frame_h != h;
        let plan = plan_dirty_rect_upload(w, h, dirty_rects, reallocated);
        self.last_upload_was_partial = matches!(plan, DirtyUploadPlan::SubRects(_));

        let byte_len = PixelFormat::bgra_byte_len(w, h)?;
        if self.last_frame_bgra.len() != byte_len {
            self.last_frame_bgra.resize(byte_len, 0);
        }
        let _ = video_surface.read_bgra_into(&mut self.last_frame_bgra);
        self.last_frame_w = w;
        self.last_frame_h = h;
        self.submitted_frames = self.submitted_frames.saturating_add(1);

        let sharpness = sanitize_cas_sharpness(cas_sharpness);
        Ok(GpuComposeTiming {
            width: w,
            height: h,
            surface_id: video_surface.iosurface_id().unwrap_or(0),
            zero_copy: video_surface.is_zero_copy_gpu(),
            cas_applied: sharpness > 0.001,
            hybrid_mask_applied,
            sharp_tiles,
            video_tiles,
            ..GpuComposeTiming::default()
        })
    }

    fn present_rgba_dirty(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        dirty_rects: &[DirtyRect],
    ) -> HwResult<GpuComposeTiming> {
        if !self.attached {
            return Err(HwError::Surface(
                "mobile surface presenter is detached; GPU submit blocked".to_owned(),
            ));
        }
        let byte_len = PixelFormat::bgra_byte_len(width, height)?;
        if rgba.len() < byte_len {
            return Err(HwError::InvalidInput(format!(
                "rgba buffer too small: need {byte_len}, got {}",
                rgba.len()
            )));
        }
        let reallocated = self.last_frame_w != width || self.last_frame_h != height;
        let plan = plan_dirty_rect_upload(width, height, dirty_rects, reallocated);
        self.last_upload_was_partial = matches!(plan, DirtyUploadPlan::SubRects(_));

        if self.last_frame_bgra.len() != byte_len {
            self.last_frame_bgra.resize(byte_len, 0);
        }
        let (src_px, _) = rgba[..byte_len].as_chunks::<4>();
        let (dst_px, _) = self.last_frame_bgra.as_chunks_mut::<4>();
        for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
            *d = [s[2], s[1], s[0], 0xFF];
        }
        self.last_frame_w = width;
        self.last_frame_h = height;
        self.submitted_frames = self.submitted_frames.saturating_add(1);

        Ok(GpuComposeTiming {
            width,
            height,
            zero_copy: false,
            ..GpuComposeTiming::default()
        })
    }

    fn read_last_frame_bgra_into(&mut self, dst: &mut [u8]) -> HwResult<(u32, u32)> {
        if self.last_frame_w == 0 || self.last_frame_h == 0 || self.last_frame_bgra.is_empty() {
            return Err(HwError::Surface(
                "no presented frame available for readback".to_owned(),
            ));
        }
        if dst.len() < self.last_frame_bgra.len() {
            return Err(HwError::InvalidInput(format!(
                "readback buffer too small: need {}, got {}",
                self.last_frame_bgra.len(),
                dst.len()
            )));
        }
        dst[..self.last_frame_bgra.len()].copy_from_slice(&self.last_frame_bgra);
        Ok((self.last_frame_w, self.last_frame_h))
    }

    fn is_attached(&self) -> bool {
        self.attached
    }

    fn detach_sync(&mut self) {
        self.attached = false;
        self.last_frame_w = 0;
        self.last_frame_h = 0;
        self.cursor.invalidate_gpu_texture();
    }
}

/// Platform-dispatched concrete mobile GPU presenter (iOS `CAMetalLayer` / Android `GLES3`).
pub struct MobileGpuPresenter {
    #[cfg(target_os = "ios")]
    inner: crate::ios::IosMetalPresenter,
    #[cfg(target_os = "android")]
    inner: crate::android_gles::AndroidGlesPresenter,
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    inner: HeadlessMobilePresenter,
}

impl fmt::Debug for MobileGpuPresenter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MobileGpuPresenter")
            .field("backend", &self.backend_name())
            .field("attached", &self.is_attached())
            .finish()
    }
}

impl MobileGpuPresenter {
    /// Creates a detached mobile GPU presenter for the current target OS.
    ///
    /// On iOS, creates an [`crate::ios::IosMetalPresenter`] (Metal + `CAMetalLayer`).
    /// On Android, creates an [`crate::android_gles::AndroidGlesPresenter`] (EGL + GLES3).
    /// On non-mobile desktop targets, returns [`HwError::Unsupported`]; use
    /// [`HeadlessMobilePresenter`] for desktop tests or [`crate::NativeVideoSurfaceHost`] for desktop UI.
    pub fn new() -> HwResult<Self> {
        #[cfg(target_os = "ios")]
        {
            Ok(Self {
                inner: crate::ios::IosMetalPresenter::new()?,
            })
        }
        #[cfg(target_os = "android")]
        {
            Ok(Self {
                inner: crate::android_gles::AndroidGlesPresenter::new()?,
            })
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            Err(HwError::Unsupported(
                "MobileGpuPresenter is only available on iOS and Android; use NativeVideoSurfaceHost on desktop"
                    .to_owned(),
            ))
        }
    }

    /// Creates a [`MobileGpuPresenter`] backed by [`HeadlessMobilePresenter`] on desktop targets
    /// for integration testing.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    pub fn new_headless_for_test() -> Self {
        Self {
            inner: HeadlessMobilePresenter::new(),
        }
    }
}

impl MobileSurfacePresenter for MobileGpuPresenter {
    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    fn attach_surface(
        &mut self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> HwResult<()> {
        self.inner.attach_surface(surface, width, height, scale)
    }

    fn resize(&mut self, width: u32, height: u32, scale: f32) -> HwResult<()> {
        self.inner.resize(width, height, scale)
    }

    fn set_viewport_transform(&mut self, transform: ViewportTransform) {
        self.inner.set_viewport_transform(transform);
    }

    fn viewport_transform(&self) -> ViewportTransform {
        self.inner.viewport_transform()
    }

    fn update_cursor(&mut self, cursor: HardwareCursorOverlay) {
        self.inner.update_cursor(cursor);
    }

    fn present_hybrid(
        &mut self,
        video_surface: &dyn FrameSurface,
        overlay: Option<HybridOverlayInput<'_>>,
        dirty_rects: &[DirtyRect],
        cas_sharpness: f32,
    ) -> HwResult<GpuComposeTiming> {
        self.inner
            .present_hybrid(video_surface, overlay, dirty_rects, cas_sharpness)
    }

    fn present_rgba_dirty(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        dirty_rects: &[DirtyRect],
    ) -> HwResult<GpuComposeTiming> {
        self.inner
            .present_rgba_dirty(rgba, width, height, dirty_rects)
    }

    fn read_last_frame_bgra_into(&mut self, dst: &mut [u8]) -> HwResult<(u32, u32)> {
        self.inner.read_last_frame_bgra_into(dst)
    }

    fn is_attached(&self) -> bool {
        self.inner.is_attached()
    }

    fn detach_sync(&mut self) {
        self.inner.detach_sync();
    }
}

/// Cross-platform hardware `VSync` tracker unifying macOS `CVDisplayLink`, iOS `CADisplayLink`,
/// Android `AChoreographer_postFrameCallback64`, and host-driven [`VsyncClockBridge`].
pub struct PlatformVsyncTracker {
    bridge: Arc<VsyncClockBridge>,
    #[cfg(target_os = "macos")]
    mac_dl: Option<crate::mac::MacDisplayLinkVblank>,
    #[cfg(target_os = "ios")]
    ios_dl: Option<crate::ios::IosDisplayLinkVblank>,
    #[cfg(target_os = "android")]
    android_ch: Option<crate::android_vsync::AndroidChoreographerVsync>,
}

impl fmt::Debug for PlatformVsyncTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlatformVsyncTracker")
            .field("refresh_hz", &self.refresh_hz())
            .field("bridge", &self.bridge)
            .finish_non_exhaustive()
    }
}

impl PlatformVsyncTracker {
    /// Creates a platform `VSync` tracker, automatically starting the native display-link callback
    /// when available on macOS (`CVDisplayLink`), iOS (`CADisplayLink`), or Android (`AChoreographer`).
    pub fn new() -> Self {
        let nominal_hz = crate::local_display_refresh_hz();
        let bridge = Arc::new(VsyncClockBridge::new(nominal_hz));
        #[cfg(target_os = "macos")]
        {
            Self {
                bridge,
                mac_dl: crate::mac::MacDisplayLinkVblank::new().ok(),
            }
        }
        #[cfg(target_os = "ios")]
        {
            Self {
                bridge: Arc::clone(&bridge),
                ios_dl: crate::ios::IosDisplayLinkVblank::new().ok(),
            }
        }
        #[cfg(target_os = "android")]
        {
            let android_ch =
                crate::android_vsync::AndroidChoreographerVsync::new(Arc::clone(&bridge)).ok();
            Self { bridge, android_ch }
        }
        #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
        {
            Self { bridge }
        }
    }

    /// Returns a shared handle to the underlying [`VsyncClockBridge`] so Swift `CADisplayLink` or
    /// Kotlin `Choreographer` can also push `VBlank` timestamps directly via [`VsyncClockBridge::report_vblank`].
    pub fn bridge(&self) -> Arc<VsyncClockBridge> {
        Arc::clone(&self.bridge)
    }

    /// Directly reports a host-observed `VBlank` timestamp (`vblank_ts_us` in [`monotonic_now_us`]
    /// epoch) and refresh period (`period_us`).
    pub fn report_vblank(&self, vblank_ts_us: u64, period_us: u64) {
        self.bridge.report_vblank(vblank_ts_us, period_us);
    }

    /// Reports a host-observed `VBlank` as a relative lead time `delta_to_next_vblank_us` from
    /// "now" and refresh period `period_us`, aligning OS uptime clocks (`CACurrentMediaTime` /
    /// `CLOCK_MONOTONIC`) into the [`monotonic_now_us`] epoch.
    pub fn report_vblank_delta(&self, delta_to_next_vblank_us: u64, period_us: u64) {
        self.bridge
            .report_vblank_delta(delta_to_next_vblank_us, period_us);
    }

    /// Returns the active display refresh rate in Hz (`24..=240`).
    pub fn refresh_hz(&self) -> u32 {
        #[cfg(target_os = "ios")]
        if let Some(ref dl) = self.ios_dl {
            let sample = dl.predict_next_vblank_us();
            if sample.is_live {
                return sample.refresh_hz;
            }
        }
        self.bridge.refresh_hz()
    }

    /// Predicts the next hardware `VBlank` in the [`monotonic_now_us`] epoch.
    pub fn predict_next_vblank_us(&self) -> VsyncSample {
        #[cfg(target_os = "macos")]
        if let Some(ref dl) = self.mac_dl {
            let (is_live, next_vblank_ts_us, period_us) = dl.predict_next_vblank_us();
            if is_live {
                let p = period_us.clamp(4_167, 41_667);
                let hz = ((1_000_000u64 + p / 2) / p).clamp(24, 240) as u32;
                return VsyncSample {
                    is_live: true,
                    next_vblank_ts_us,
                    period_us: p,
                    refresh_hz: hz,
                };
            }
        }
        #[cfg(target_os = "ios")]
        if let Some(ref dl) = self.ios_dl {
            let sample = dl.predict_next_vblank_us();
            if sample.is_live {
                return sample;
            }
        }
        #[cfg(target_os = "android")]
        if let Some(ref ch) = self.android_ch {
            ch.request_next_if_attached();
        }
        self.bridge.predict_next_vblank_us()
    }
}

impl Default for PlatformVsyncTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CpuFrameSurface;

    #[test]
    fn viewport_transform_clamps_and_sanitizes_non_finite_values() {
        let dirty = ViewportTransform {
            zoom: f32::NAN,
            pan_x: -3.0,
            pan_y: 5.0,
            magnifier_active: true,
            magnifier_x: f32::INFINITY,
            magnifier_y: -0.5,
            magnifier_zoom: 99.0,
        };
        let s = dirty.sanitized();
        assert!((s.zoom - 1.0).abs() < 1e-6);
        assert!((s.pan_x - 0.0).abs() < 1e-6);
        assert!((s.pan_y - 1.0).abs() < 1e-6);
        assert!(s.magnifier_active);
        assert!((s.magnifier_x - 0.5).abs() < 1e-6);
        assert!((s.magnifier_y - 0.0).abs() < 1e-6);
        assert!((s.magnifier_zoom - 6.0).abs() < 1e-6);

        let def = ViewportTransform::default();
        assert!(def.is_identity());
        assert!((def.magnifier_zoom - 2.2).abs() < 1e-6);
    }

    #[test]
    fn viewport_projection_fits_and_zooms_roundtrip_cleanly() {
        // 16:9 desktop (1920x1080) on 19.5:9 phone landscape (2532x1170)
        let fit = ViewportTransform::default().compute_projection(1920, 1080, 2532, 1170);
        // Center maps to (0.5, 0.5)
        let (cu, cv) = fit.screen_to_source_uv(0.5, 0.5).expect("center visible");
        assert!((cu - 0.5).abs() < 1e-4);
        assert!((cv - 0.5).abs() < 1e-4);
        // Extreme left edge is pillarbox backdrop
        assert!(fit.screen_to_source_uv(0.01, 0.5).is_none());

        // Zoom 2.5x panned to bottom-right corner fills full screen edge-to-edge
        let zoomed = ViewportTransform {
            zoom: 2.5,
            pan_x: 1.0,
            pan_y: 1.0,
            ..ViewportTransform::default()
        }
        .compute_projection(1920, 1080, 2532, 1170);
        let (br_u, br_v) = zoomed
            .screen_to_source_uv(1.0, 1.0)
            .expect("bottom right visible");
        assert!((br_u - 1.0).abs() < 1e-4);
        assert!((br_v - 1.0).abs() < 1e-4);

        // Inverse projection round-trips accurately
        let (sx, sy) = zoomed.source_to_screen_uv(0.85, 0.85);
        let (ru, rv) = zoomed
            .screen_to_source_uv(sx, sy)
            .expect("round-trip inside screen");
        assert!((ru - 0.85).abs() < 1e-4);
        assert!((rv - 0.85).abs() < 1e-4);
    }

    #[test]
    fn cursor_upload_cache_uploads_only_on_shape_change() {
        let mut cache = CursorUploadCache::new();
        let shape_a: Arc<[u8]> = Arc::from(vec![0xFFu8; 16 * 16 * 4]);
        let shape_b: Arc<[u8]> = Arc::from(vec![0x88u8; 24 * 24 * 4]);

        let first = HardwareCursorOverlay {
            visible: true,
            x: 100.0,
            y: 200.0,
            shape_id: 1,
            hotspot_x: 2,
            hotspot_y: 3,
            width: 16,
            height: 16,
            rgba: Some(Arc::clone(&shape_a)),
        };
        assert!(matches!(
            cache.update(&first),
            CursorUploadAction::UploadTexture { shape_id: 1, .. }
        ));
        assert_eq!(cache.upload_count(), 1);

        // 120 Hz pointer move with same shape_id & no rgba -> ZERO texture upload.
        for i in 0..120 {
            let mv = HardwareCursorOverlay {
                visible: true,
                x: 100.0 + i as f32,
                y: 200.0,
                shape_id: 1,
                hotspot_x: 2,
                hotspot_y: 3,
                width: 16,
                height: 16,
                rgba: None,
            };
            assert!(matches!(
                cache.update(&mv),
                CursorUploadAction::PositionOnly
            ));
        }
        assert_eq!(cache.upload_count(), 1);
        assert!(cache.visible());

        // New shape_id triggers upload.
        let second = HardwareCursorOverlay {
            visible: true,
            x: 300.0,
            y: 400.0,
            shape_id: 2,
            hotspot_x: 8,
            hotspot_y: 8,
            width: 24,
            height: 24,
            rgba: Some(shape_b),
        };
        assert!(matches!(
            cache.update(&second),
            CursorUploadAction::UploadTexture { shape_id: 2, .. }
        ));
        assert_eq!(cache.upload_count(), 2);
    }

    #[test]
    fn audio_spsc_ring_trims_to_45ms_and_preserves_stereo_alignment() {
        let ring = AudioSpscRing::new();
        // Push 100 ms of stereo audio (9_600 samples) in 5 ms chunks (480 samples each).
        // Encode stereo frames as [frame_idx, -frame_idx] so we verify stereo alignment after trim.
        let mut frame_id = 1i16;
        for _ in 0..20 {
            let mut chunk = Vec::with_capacity(480);
            for _ in 0..240 {
                chunk.push(frame_id);
                chunk.push(-frame_id);
                frame_id = frame_id.wrapping_add(1);
            }
            ring.push_pcm(&chunk);
        }

        // First pop trims excess > 45 ms (`AUDIO_MAX_QUEUED_SAMPLES = 4320`) on consumer side.
        let mut out = vec![0i16; 480];
        let read = ring.pop_pcm(&mut out);
        assert_eq!(read, 480);
        assert!(ring.dropped_samples() > 0);
        // Verify stereo [L, R] pairing was strictly preserved (`R == -L`).
        for pair in out.as_chunks::<2>().0 {
            assert_eq!(pair[1], -pair[0], "stereo alignment broken after 45ms trim");
            assert!(pair[0] > 2000, "trimmed audio should contain freshest tail");
        }

        // Muting drains without emitting non-zero audio.
        ring.set_muted(true);
        let read_muted = ring.pop_pcm(&mut out);
        assert_eq!(read_muted, 0);
        assert!(out.iter().all(|&s| s == 0));
    }

    #[test]
    fn vsync_clock_bridge_extrapolates_120hz_and_rejects_stale_callbacks() {
        let bridge = VsyncClockBridge::new(120);
        // Report 120 Hz VBlank (period = 8_333 us) at t = 100_000 us.
        bridge.report_vblank_at(100_000, 8_333, 98_000);
        let s1 = bridge.predict_next_vblank_at(101_000);
        assert!(s1.is_live);
        assert_eq!(s1.refresh_hz, 120);
        assert_eq!(s1.period_us, 8_333);
        assert_eq!(s1.next_vblank_ts_us, 108_333);

        // After 200 ms without callbacks (> 150 ms stale window), falls back to non-live estimate.
        let stale = bridge.predict_next_vblank_at(400_000);
        assert!(!stale.is_live);
        assert_eq!(stale.next_vblank_ts_us, 400_000 + 8_333 / 2);
    }

    #[test]
    fn vsync_clock_bridge_report_vblank_delta_aligns_to_monotonic_epoch() {
        let tracker = PlatformVsyncTracker::new();
        let before = monotonic_now_us();
        tracker.report_vblank_delta(4_000, 8_333);
        let sample = tracker.bridge().predict_next_vblank_us();
        let after = monotonic_now_us();
        assert!(sample.is_live);
        assert_eq!(sample.refresh_hz, 120);
        assert_eq!(sample.period_us, 8_333);
        assert!(
            sample.next_vblank_ts_us >= before
                && sample.next_vblank_ts_us <= after.saturating_add(sample.period_us * 2),
            "next_vblank_ts_us={} must align to monotonic_now_us() window [{before}, {}]",
            sample.next_vblank_ts_us,
            after.saturating_add(sample.period_us * 2)
        );

        // Zero delta (just-fired Android Choreographer VSync) extrapolates one period ahead.
        let before0 = monotonic_now_us();
        tracker.report_vblank_delta(0, 16_667);
        let s0 = tracker.bridge().predict_next_vblank_us();
        let after0 = monotonic_now_us();
        assert!(s0.is_live);
        assert_eq!(s0.refresh_hz, 60);
        assert!(
            s0.next_vblank_ts_us >= before0
                && s0.next_vblank_ts_us <= after0.saturating_add(s0.period_us * 2),
            "zero-delta vblank must align to monotonic_now_us() window"
        );
    }

    #[test]
    fn headless_presenter_re_presents_cached_frame_on_static_desktop_interactions() {
        let mut p = HeadlessMobilePresenter::new();
        let surf = CpuFrameSurface::from_bgra(64, 64, vec![0x55u8; 64 * 64 * 4]).expect("surf");
        let shape: Arc<[u8]> = Arc::from(vec![0xFFu8; 16 * 16 * 4]);

        // Detached: viewport/cursor/resize must never trigger re-present.
        p.set_viewport_transform(ViewportTransform {
            zoom: 2.0,
            ..ViewportTransform::default()
        });
        p.update_cursor(HardwareCursorOverlay {
            visible: true,
            x: 10.0,
            y: 10.0,
            shape_id: 7,
            hotspot_x: 3,
            hotspot_y: 4,
            width: 16,
            height: 16,
            rgba: Some(Arc::clone(&shape)),
        });
        assert_eq!(p.cached_re_present_count(), 0);

        // Attached before first frame: still no cached frame to re-present.
        p.attach_surface(
            MobileNativeSurface::IosMetalLayer { layer_ptr: 0x1000 },
            1170,
            2532,
            3.0,
        )
        .expect("attach");
        p.resize(2532, 1170, 3.0).expect("resize before frame");
        assert_eq!(p.cached_re_present_count(), 0);

        // Present initial frame, then interact on a static 0 B/f desktop.
        p.present_hybrid(&surf, None, &[], 0.0).expect("present");
        assert_eq!(p.submitted_frames(), 1);
        assert_eq!(p.cached_re_present_count(), 0);

        // 1. Pinch-zoom / 2.2x loupe triggers zero-copy cached re-present.
        p.set_viewport_transform(ViewportTransform {
            zoom: 2.5,
            pan_x: 0.4,
            pan_y: 0.6,
            magnifier_active: true,
            magnifier_x: 0.5,
            magnifier_y: 0.5,
            magnifier_zoom: 2.2,
        });
        assert_eq!(p.cached_re_present_count(), 1);

        // Identical viewport transform is deduplicated.
        p.set_viewport_transform(ViewportTransform {
            zoom: 2.5,
            pan_x: 0.4,
            pan_y: 0.6,
            magnifier_active: true,
            magnifier_x: 0.5,
            magnifier_y: 0.5,
            magnifier_zoom: 2.2,
        });
        assert_eq!(p.cached_re_present_count(), 1);

        // 2. Orientation resize triggers zero-copy cached re-present.
        p.resize(1170, 2532, 3.0).expect("rotate resize");
        assert_eq!(p.cached_re_present_count(), 2);

        // 3. Hardware cursor move-only update triggers re-present and preserves cached hotspot.
        p.update_cursor(HardwareCursorOverlay {
            visible: true,
            x: 24.0,
            y: 36.0,
            shape_id: 7,
            hotspot_x: 0,
            hotspot_y: 0,
            width: 0,
            height: 0,
            rgba: None,
        });
        assert_eq!(p.cached_re_present_count(), 3);
        assert_eq!(p.cursor.hotspot(), (3, 4));
        assert_eq!(p.submitted_frames(), 1);

        // 4. Detach immediately fences cached re-presents (`NoGpuSubmitAfterDetach`).
        p.detach_sync();
        p.set_viewport_transform(ViewportTransform::default());
        p.resize(1170, 2532, 3.0).expect("resize detached");
        p.update_cursor(HardwareCursorOverlay {
            visible: true,
            x: 50.0,
            y: 50.0,
            shape_id: 7,
            hotspot_x: 0,
            hotspot_y: 0,
            width: 0,
            height: 0,
            rgba: None,
        });
        assert_eq!(p.cached_re_present_count(), 3);
    }

    #[test]
    fn headless_presenter_enforces_no_gpu_submit_after_detach() {
        let mut p = HeadlessMobilePresenter::new();
        let surf = CpuFrameSurface::from_bgra(64, 64, vec![0x77u8; 64 * 64 * 4]).expect("surf");
        // Detached initially: submit must be rejected.
        assert!(!p.is_attached());
        assert!(p.present_hybrid(&surf, None, &[], 0.0).is_err());
        assert_eq!(p.submitted_frames(), 0);

        // Attach -> presents succeed with partial dirty rect detection.
        p.attach_surface(
            MobileNativeSurface::IosMetalLayer { layer_ptr: 0x1000 },
            1170,
            2532,
            3.0,
        )
        .expect("attach");
        assert!(p.is_attached());
        let timing1 = p
            .present_hybrid(&surf, None, &[DirtyRect::new(0, 0, 16, 16)], 0.5)
            .expect("first present");
        assert!(timing1.cas_applied);
        assert!(!p.last_upload_was_partial(), "first frame must upload full");

        let _timing2 = p
            .present_hybrid(&surf, None, &[DirtyRect::new(8, 8, 16, 16)], 0.0)
            .expect("second present");
        assert!(
            p.last_upload_was_partial(),
            "subsequent small dirty rect must use partial sub-rect upload"
        );
        assert_eq!(p.submitted_frames(), 2);

        // Single-frame BGRA readback works for motion -> still compositor seed.
        let mut rb = vec![0u8; 64 * 64 * 4];
        assert_eq!(
            p.read_last_frame_bgra_into(&mut rb).expect("readback"),
            (64, 64)
        );
        assert_eq!(&rb[0..4], &[0x77, 0x77, 0x77, 0x77]);

        // detach_sync() immediately fences all subsequent GPU submits (`NoGpuSubmitAfterDetach`).
        p.detach_sync();
        assert!(!p.is_attached());
        assert!(p.present_hybrid(&surf, None, &[], 0.0).is_err());
        assert!(
            p.present_rgba_dirty(&vec![0u8; 64 * 64 * 4], 64, 64, &[])
                .is_err()
        );
        assert_eq!(p.submitted_frames(), 2);
    }
}
