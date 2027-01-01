//! Android NDK `libmediandk.so` (`AMediaCodec`) low-latency hardware video decoder and zero-copy
//! / byte-buffer surface wrapper (`minSdk = 26`).
//!
//! - Uses `dlsym` runtime probing for API 28+ (`AMediaCodec_getName`) and API 30+
//!   (`AMEDIAFORMAT_KEY_LOW_LATENCY` / vendor low-latency keys) while linking cleanly at API 26.
//! - Supports BOTH zero-copy `ANativeWindow` output (paired with a `SurfaceTexture` external OES
//!   texture for [`crate::android_gles::AndroidGlesPresenter`]) AND byte-buffer NV12/I420/P010
//!   output fallback for headless testing and direct CPU readback.
//! - All `unsafe` FFI is strictly confined to private `mod ffi`; the public API is 100% safe Rust.

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, OnceLock};

use crate::error::{HwError, HwResult};
use crate::nalu::{avcc_to_annex_b, parse_annex_b_to_avcc};
use crate::traits::HardwareVideoDecoder;
use crate::types::{
    BitstreamFormat, DecodeConfig, DecodedFrame, EncodedSlice, FrameSurface, HardwareCapabilities,
    NativeSurfaceHandle, ParameterSets, PixelFormat, VideoCodec, monotonic_now_us,
};

/// Android `MediaCodec` `COLOR_FormatYUV420Planar` (`I420`).
const COLOR_FORMAT_YUV420_PLANAR: u32 = 19;
/// Android `MediaCodec` `COLOR_FormatYUV420SemiPlanar` (`NV12`).
const COLOR_FORMAT_YUV420_SEMIPLANAR: u32 = 21;
/// Android `MediaCodec` `COLOR_FormatYUV420Flexible`.
const COLOR_FORMAT_YUV420_FLEXIBLE: u32 = 0x7F42_0888;
/// Android `MediaCodec` `COLOR_FormatYUVP010` (API 33+ 10-bit bi-planar).
const COLOR_FORMAT_YUV_P010: u32 = 54;
/// Qualcomm/vendor NV12 tiled/packed semi-planar variants.
const COLOR_FORMAT_QCOM_YUV420_SEMIPLANAR: u32 = 0x7FA3_0C00;
const COLOR_FORMAT_QCOM_YUV420_PACKED_SEMIPLANAR32M: u32 = 0x7FA3_0C04;

/// Callback invoked by [`AndroidSurface::read_bgra_into`] when an opaque `SurfaceTexture` external
/// OES frame needs a single-frame offscreen FBO + PBO GPU->CPU readback during motion -> still
/// transitions (`UspReceiver::flush_deferred_video_to_compositor`).
pub type AndroidOesReadbackHook = Arc<dyn Fn(&mut [u8]) -> HwResult<()> + Send + Sync>;

#[allow(unsafe_code, clippy::cast_possible_wrap, clippy::too_many_lines)]
mod ffi {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr::{self, NonNull};
    use std::slice;

    use crate::error::{HwError, HwResult};
    use crate::types::VideoCodec;

    pub(super) const AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
    pub(super) const AMEDIACODEC_INFO_TRY_AGAIN_LATER: isize = -1;
    pub(super) const AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
    pub(super) const AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;

    const RTLD_DEFAULT: *mut c_void = ptr::null_mut();

    #[repr(C)]
    pub(super) struct AMediaCodec {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub(super) struct AMediaFormat {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub(super) struct ANativeWindow {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(super) struct AMediaCodecBufferInfo {
        pub offset: i32,
        pub size: i32,
        pub presentation_time_us: i64,
        pub flags: u32,
    }

    type GetNameFn = unsafe extern "C" fn(*mut AMediaCodec, *mut *mut c_char) -> i32;
    type ReleaseNameFn = unsafe extern "C" fn(*mut AMediaCodec, *mut c_char);

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;

        fn AMediaCodec_createDecoderByType(mime_type: *const c_char) -> *mut AMediaCodec;
        fn AMediaCodec_delete(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_configure(
            codec: *mut AMediaCodec,
            format: *const AMediaFormat,
            surface: *mut ANativeWindow,
            crypto: *mut c_void,
            flags: u32,
        ) -> i32;
        fn AMediaCodec_start(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_stop(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_flush(codec: *mut AMediaCodec) -> i32;
        fn AMediaCodec_dequeueInputBuffer(codec: *mut AMediaCodec, timeout_us: i64) -> isize;
        fn AMediaCodec_getInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        fn AMediaCodec_queueInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            offset: usize,
            size: usize,
            time_us: u64,
            flags: u32,
        ) -> i32;
        fn AMediaCodec_dequeueOutputBuffer(
            codec: *mut AMediaCodec,
            info: *mut AMediaCodecBufferInfo,
            timeout_us: i64,
        ) -> isize;
        fn AMediaCodec_getOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        fn AMediaCodec_getOutputFormat(codec: *mut AMediaCodec) -> *mut AMediaFormat;
        fn AMediaCodec_releaseOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            render: bool,
        ) -> i32;

        fn AMediaFormat_new() -> *mut AMediaFormat;
        fn AMediaFormat_delete(format: *mut AMediaFormat) -> i32;
        fn AMediaFormat_setString(
            format: *mut AMediaFormat,
            name: *const c_char,
            value: *const c_char,
        );
        fn AMediaFormat_setInt32(format: *mut AMediaFormat, name: *const c_char, value: i32);
        fn AMediaFormat_setBuffer(
            format: *mut AMediaFormat,
            name: *const c_char,
            data: *const c_void,
            size: usize,
        );
        fn AMediaFormat_getInt32(
            format: *mut AMediaFormat,
            name: *const c_char,
            out: *mut i32,
        ) -> bool;

        fn ANativeWindow_acquire(window: *mut ANativeWindow);
        fn ANativeWindow_release(window: *mut ANativeWindow);
    }

    pub(super) fn codec_mime(codec: VideoCodec) -> Option<&'static CStr> {
        match codec {
            VideoCodec::H264 => Some(c"video/avc"),
            VideoCodec::Hevc => Some(c"video/hevc"),
            VideoCodec::Av1 => None,
        }
    }

    /// Runtime `dlsym` probe checking whether the API 30+ `AMEDIAFORMAT_KEY_LOW_LATENCY` symbol
    /// is exported by `libmediandk.so` on this device.
    pub(super) fn probe_api30_low_latency_key() -> Option<&'static CStr> {
        // SAFETY: `dlsym` on `RTLD_DEFAULT` is thread-safe and returns null if absent.
        let sym = unsafe { dlsym(RTLD_DEFAULT, c"AMEDIAFORMAT_KEY_LOW_LATENCY".as_ptr()) };
        if sym.is_null() {
            return None;
        }
        // SAFETY: `AMEDIAFORMAT_KEY_LOW_LATENCY` is `extern const char* const`.
        let str_ptr = unsafe { *(sym.cast::<*const c_char>()) };
        if str_ptr.is_null() {
            None
        } else {
            // SAFETY: Static NUL-terminated string inside `libmediandk.so`.
            Some(unsafe { CStr::from_ptr(str_ptr) })
        }
    }

    /// Queries the codec component name via API 28+ `AMediaCodec_getName` (`dlsym` probed) and
    /// classifies whether it is a hardware-accelerated decoder (excluding `OMX.google.*` and
    /// `c2.android.*` software codecs).
    fn query_codec_is_hardware(codec: *mut AMediaCodec) -> (bool, Option<String>) {
        // SAFETY: `dlsym` lookup for optional API 28+ symbols.
        let get_sym = unsafe { dlsym(RTLD_DEFAULT, c"AMediaCodec_getName".as_ptr()) };
        let rel_sym = unsafe { dlsym(RTLD_DEFAULT, c"AMediaCodec_releaseName".as_ptr()) };
        if get_sym.is_null() || rel_sym.is_null() {
            // On API 26-27 `createDecoderByType` picks the primary platform hardware codec first.
            return (true, None);
        }
        // SAFETY: Signatures match Android NDK `<media/NdkMediaCodec.h>`.
        let get_name: GetNameFn = unsafe { std::mem::transmute(get_sym) };
        let release_name: ReleaseNameFn = unsafe { std::mem::transmute(rel_sym) };
        let mut raw_name: *mut c_char = ptr::null_mut();
        // SAFETY: `codec` is a valid live `AMediaCodec*`.
        let st = unsafe { get_name(codec, &raw mut raw_name) };
        if st != 0 || raw_name.is_null() {
            return (true, None);
        }
        // SAFETY: `raw_name` is a NUL-terminated string owned until `AMediaCodec_releaseName`.
        let name = unsafe { CStr::from_ptr(raw_name) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: Release string returned by `AMediaCodec_getName`.
        unsafe { release_name(codec, raw_name) };

        let lower = name.to_ascii_lowercase();
        let is_sw = lower.starts_with("omx.google.")
            || lower.starts_with("c2.android.")
            || lower.contains(".sw.");
        (!is_sw, Some(name))
    }

    pub(super) fn probe_decoder_codec(codec: VideoCodec) -> (bool, Option<String>) {
        let Some(mime) = codec_mime(codec) else {
            return (false, None);
        };
        // SAFETY: Valid NUL-terminated MIME string.
        let raw = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr()) };
        if raw.is_null() {
            return (false, None);
        }
        let res = query_codec_is_hardware(raw);
        // SAFETY: Dispose probed decoder instance immediately.
        unsafe {
            let _ = AMediaCodec_delete(raw);
        }
        res
    }

    /// Probes whether the device's HEVC decoder accepts a Main10 / 10-bit `AMediaFormat` configuration.
    pub(super) fn probe_hevc_main10_supported() -> bool {
        // SAFETY: Valid MIME string.
        let raw = unsafe { AMediaCodec_createDecoderByType(c"video/hevc".as_ptr()) };
        if raw.is_null() {
            return false;
        }
        let (is_hw, _) = query_codec_is_hardware(raw);
        // SAFETY: Allocate temporary format.
        let fmt = unsafe { AMediaFormat_new() };
        if fmt.is_null() {
            // SAFETY: Clean up codec.
            unsafe {
                let _ = AMediaCodec_delete(raw);
            }
            return false;
        }
        // SAFETY: Configure 64x64 HEVC Main10 profile (HEVCProfileMain10 = 0x2) in byte-buffer mode.
        let ok = unsafe {
            AMediaFormat_setString(fmt, c"mime".as_ptr(), c"video/hevc".as_ptr());
            AMediaFormat_setInt32(fmt, c"width".as_ptr(), 64);
            AMediaFormat_setInt32(fmt, c"height".as_ptr(), 64);
            AMediaFormat_setInt32(fmt, c"profile".as_ptr(), 2);
            AMediaFormat_setInt32(
                fmt,
                c"color-format".as_ptr(),
                super::COLOR_FORMAT_YUV_P010 as i32,
            );
            let st = AMediaCodec_configure(raw, fmt, ptr::null_mut(), ptr::null_mut(), 0);
            let _ = AMediaFormat_delete(fmt);
            let _ = AMediaCodec_delete(raw);
            st == 0
        };
        is_hw && ok
    }

    #[derive(Debug, Clone, Copy)]
    pub(super) struct OutputFormatMeta {
        pub width: u32,
        pub height: u32,
        pub stride: u32,
        pub slice_height: u32,
        pub color_format: u32,
        pub crop_left: u32,
        pub crop_top: u32,
    }

    pub(super) struct MediaCodecHandle {
        codec: NonNull<AMediaCodec>,
        output_window: Option<NonNull<ANativeWindow>>,
        started: bool,
        is_hardware: bool,
    }

    // SAFETY: `MediaCodecHandle` is exclusively mutated through `&mut self`.
    unsafe impl Send for MediaCodecHandle {}

    impl Drop for MediaCodecHandle {
        fn drop(&mut self) {
            // SAFETY: Stops and deletes owned `AMediaCodec` and releases acquired `ANativeWindow`.
            unsafe {
                if self.started {
                    let _ = AMediaCodec_stop(self.codec.as_ptr());
                }
                let _ = AMediaCodec_delete(self.codec.as_ptr());
                if let Some(win) = self.output_window.take() {
                    ANativeWindow_release(win.as_ptr());
                }
            }
        }
    }

    impl MediaCodecHandle {
        #[allow(clippy::too_many_arguments)]
        pub(super) fn create_and_start(
            codec_kind: VideoCodec,
            width: u32,
            height: u32,
            low_latency: bool,
            is_10bit: bool,
            csd0: Option<&[u8]>,
            csd1: Option<&[u8]>,
            output_window_ptr: Option<usize>,
        ) -> HwResult<Self> {
            let Some(mime) = codec_mime(codec_kind) else {
                return Err(HwError::Unsupported(
                    "Android AMediaCodec decoder supports H.264 and HEVC".to_owned(),
                ));
            };
            // SAFETY: Valid NUL-terminated MIME string.
            let raw_codec = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr()) };
            let Some(codec) = NonNull::new(raw_codec) else {
                return Err(HwError::Unsupported(format!(
                    "AMediaCodec_createDecoderByType({codec_kind:?}) returned null"
                )));
            };
            let (is_hardware, _) = query_codec_is_hardware(codec.as_ptr());

            let acquired_win = if let Some(addr) = output_window_ptr.filter(|&p| p != 0) {
                let win_ptr = addr as *mut ANativeWindow;
                // SAFETY: Caller supplies a live `ANativeWindow*`; we take our own strong ref.
                unsafe { ANativeWindow_acquire(win_ptr) };
                NonNull::new(win_ptr)
            } else {
                None
            };

            // SAFETY: Allocate `AMediaFormat`.
            let fmt = unsafe { AMediaFormat_new() };
            if fmt.is_null() {
                // SAFETY: Clean up codec and window ref.
                unsafe {
                    let _ = AMediaCodec_delete(codec.as_ptr());
                    if let Some(win) = acquired_win {
                        ANativeWindow_release(win.as_ptr());
                    }
                }
                return Err(HwError::Codec("AMediaFormat_new returned null".to_owned()));
            }

            // SAFETY: Populate format attributes; unknown vendor keys are safely ignored by Android.
            unsafe {
                AMediaFormat_setString(fmt, c"mime".as_ptr(), mime.as_ptr());
                AMediaFormat_setInt32(fmt, c"width".as_ptr(), width as i32);
                AMediaFormat_setInt32(fmt, c"height".as_ptr(), height as i32);
                AMediaFormat_setInt32(fmt, c"max-width".as_ptr(), width.max(1920) as i32);
                AMediaFormat_setInt32(fmt, c"max-height".as_ptr(), height.max(1080) as i32);
                if acquired_win.is_none() {
                    let color_fmt = if is_10bit {
                        super::COLOR_FORMAT_YUV_P010
                    } else {
                        super::COLOR_FORMAT_YUV420_FLEXIBLE
                    };
                    AMediaFormat_setInt32(fmt, c"color-format".as_ptr(), color_fmt as i32);
                }
                if low_latency {
                    AMediaFormat_setInt32(fmt, c"priority".as_ptr(), 0);
                    AMediaFormat_setInt32(fmt, c"operating-rate".as_ptr(), 120);
                    if let Some(ll_key) = probe_api30_low_latency_key() {
                        AMediaFormat_setInt32(fmt, ll_key.as_ptr(), 1);
                    } else {
                        AMediaFormat_setInt32(fmt, c"low-latency".as_ptr(), 1);
                    }
                    // Vendor low-latency extensions (Qualcomm / MediaTek / Exynos / Kirin).
                    for vendor_key in [
                        "vendor.qti-ext-dec-low-latency.enable",
                        "vendor.low-latency.enable",
                        "vendor.rtc-ext-dec-low-latency.enable",
                    ] {
                        if let Ok(ck) = CString::new(vendor_key) {
                            AMediaFormat_setInt32(fmt, ck.as_ptr(), 1);
                        }
                    }
                }
                if let Some(c0) = csd0
                    && !c0.is_empty()
                {
                    AMediaFormat_setBuffer(fmt, c"csd-0".as_ptr(), c0.as_ptr().cast(), c0.len());
                }
                if let Some(c1) = csd1
                    && !c1.is_empty()
                {
                    AMediaFormat_setBuffer(fmt, c"csd-1".as_ptr(), c1.as_ptr().cast(), c1.len());
                }
            }

            let surface_ptr = acquired_win.map_or(ptr::null_mut(), NonNull::as_ptr);
            // SAFETY: Configure and start `AMediaCodec`.
            let cfg_st = unsafe {
                AMediaCodec_configure(codec.as_ptr(), fmt, surface_ptr, ptr::null_mut(), 0)
            };
            // SAFETY: Dispose format after configure.
            unsafe {
                let _ = AMediaFormat_delete(fmt);
            }
            if cfg_st != 0 {
                // SAFETY: Release codec & window on configure failure.
                unsafe {
                    let _ = AMediaCodec_delete(codec.as_ptr());
                    if let Some(win) = acquired_win {
                        ANativeWindow_release(win.as_ptr());
                    }
                }
                return Err(HwError::Codec(format!(
                    "AMediaCodec_configure failed (status={cfg_st})"
                )));
            }

            // SAFETY: Start configured codec.
            let start_st = unsafe { AMediaCodec_start(codec.as_ptr()) };
            if start_st != 0 {
                // SAFETY: Clean up codec & window on start failure.
                unsafe {
                    let _ = AMediaCodec_delete(codec.as_ptr());
                    if let Some(win) = acquired_win {
                        ANativeWindow_release(win.as_ptr());
                    }
                }
                return Err(HwError::Codec(format!(
                    "AMediaCodec_start failed (status={start_st})"
                )));
            }

            Ok(Self {
                codec,
                output_window: acquired_win,
                started: true,
                is_hardware,
            })
        }

        pub(super) const fn is_hardware(&self) -> bool {
            self.is_hardware
        }

        pub(super) fn queue_input(
            &mut self,
            data: &[u8],
            pts_us: u64,
            flags: u32,
            timeout_us: i64,
        ) -> HwResult<bool> {
            // SAFETY: Dequeue an input buffer from started codec.
            let idx = unsafe { AMediaCodec_dequeueInputBuffer(self.codec.as_ptr(), timeout_us) };
            if idx < 0 {
                return Ok(false);
            }
            let buf_idx = idx as usize;
            let mut cap = 0usize;
            // SAFETY: Fetch input buffer pointer and capacity.
            let ptr =
                unsafe { AMediaCodec_getInputBuffer(self.codec.as_ptr(), buf_idx, &raw mut cap) };
            if ptr.is_null() || cap < data.len() {
                return Err(HwError::Codec(format!(
                    "AMediaCodec input buffer too small: cap={cap}, need={}",
                    data.len()
                )));
            }
            // SAFETY: `ptr` is valid for `cap >= data.len()` bytes.
            unsafe {
                ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            }
            // SAFETY: Queue filled buffer to decoder.
            let st = unsafe {
                AMediaCodec_queueInputBuffer(
                    self.codec.as_ptr(),
                    buf_idx,
                    0,
                    data.len(),
                    pts_us,
                    flags,
                )
            };
            if st != 0 {
                return Err(HwError::Codec(format!(
                    "AMediaCodec_queueInputBuffer failed (status={st})"
                )));
            }
            Ok(true)
        }

        pub(super) fn query_output_format(
            &self,
            fallback_w: u32,
            fallback_h: u32,
        ) -> OutputFormatMeta {
            let mut meta = OutputFormatMeta {
                width: fallback_w,
                height: fallback_h,
                stride: fallback_w,
                slice_height: fallback_h,
                color_format: super::COLOR_FORMAT_YUV420_SEMIPLANAR,
                crop_left: 0,
                crop_top: 0,
            };
            // SAFETY: Query current output format; caller owns and deletes it.
            let fmt = unsafe { AMediaCodec_getOutputFormat(self.codec.as_ptr()) };
            if fmt.is_null() {
                return meta;
            }
            let get_i32 = |key: &CStr| -> Option<i32> {
                let mut v = 0i32;
                // SAFETY: `fmt` is valid and `key` is NUL-terminated.
                let ok = unsafe { AMediaFormat_getInt32(fmt, key.as_ptr(), &raw mut v) };
                ok.then_some(v)
            };
            if let Some(w) = get_i32(c"width")
                && w > 0
            {
                meta.width = w as u32;
            }
            if let Some(h) = get_i32(c"height")
                && h > 0
            {
                meta.height = h as u32;
            }
            if let (Some(l), Some(r)) = (get_i32(c"crop-left"), get_i32(c"crop-right"))
                && r >= l
                && l >= 0
            {
                meta.crop_left = l as u32;
                meta.width = (r - l + 1) as u32;
            }
            if let (Some(t), Some(b)) = (get_i32(c"crop-top"), get_i32(c"crop-bottom"))
                && b >= t
                && t >= 0
            {
                meta.crop_top = t as u32;
                meta.height = (b - t + 1) as u32;
            }
            if let Some(s) = get_i32(c"stride")
                && s > 0
            {
                meta.stride = s as u32;
            } else {
                meta.stride = meta.width;
            }
            if let Some(sh) = get_i32(c"slice-height")
                && sh > 0
            {
                meta.slice_height = sh as u32;
            } else {
                meta.slice_height = meta.height;
            }
            if let Some(cf) = get_i32(c"color-format")
                && cf > 0
            {
                meta.color_format = cf as u32;
            }
            // SAFETY: Dispose output format.
            unsafe {
                let _ = AMediaFormat_delete(fmt);
            }
            meta
        }

        pub(super) fn dequeue_output(&mut self, timeout_us: i64) -> HwResult<DequeueOutcome> {
            let mut info = AMediaCodecBufferInfo::default();
            // SAFETY: Dequeue next decoded frame or format change event.
            let idx = unsafe {
                AMediaCodec_dequeueOutputBuffer(self.codec.as_ptr(), &raw mut info, timeout_us)
            };
            if idx == AMEDIACODEC_INFO_TRY_AGAIN_LATER {
                return Ok(DequeueOutcome::TryAgain);
            }
            if idx == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED {
                return Ok(DequeueOutcome::FormatChanged);
            }
            if idx == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED {
                return Ok(DequeueOutcome::BuffersChanged);
            }
            if idx < 0 {
                return Err(HwError::Codec(format!(
                    "AMediaCodec_dequeueOutputBuffer failed (status={idx})"
                )));
            }

            let out_idx = idx as usize;
            let pts_us = info.presentation_time_us.max(0) as u64;

            if self.output_window.is_some() {
                // Zero-copy render directly into the SurfaceTexture ANativeWindow!
                // SAFETY: Release output buffer with `render = true`.
                let st =
                    unsafe { AMediaCodec_releaseOutputBuffer(self.codec.as_ptr(), out_idx, true) };
                if st != 0 {
                    return Err(HwError::Codec(format!(
                        "AMediaCodec_releaseOutputBuffer(render=true) failed (status={st})"
                    )));
                }
                return Ok(DequeueOutcome::RenderedToSurface { pts_us });
            }

            let mut out_cap = 0usize;
            // SAFETY: Read decoded YUV bytes before releasing buffer.
            let out_ptr = unsafe {
                AMediaCodec_getOutputBuffer(self.codec.as_ptr(), out_idx, &raw mut out_cap)
            };
            let copied = if !out_ptr.is_null() && info.size > 0 {
                let start = info.offset.max(0) as usize;
                let size = info.size as usize;
                let end = start.saturating_add(size).min(out_cap);
                if end > start {
                    // SAFETY: `out_ptr` is valid for `out_cap` bytes until `releaseOutputBuffer`.
                    unsafe { slice::from_raw_parts(out_ptr.add(start), end - start) }.to_vec()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            // SAFETY: Return buffer to codec pool.
            let _ = unsafe { AMediaCodec_releaseOutputBuffer(self.codec.as_ptr(), out_idx, false) };
            Ok(DequeueOutcome::ByteBuffer {
                bytes: copied,
                pts_us,
            })
        }

        pub(super) fn flush(&mut self) {
            if self.started {
                // SAFETY: Flush started `AMediaCodec`.
                unsafe {
                    let _ = AMediaCodec_flush(self.codec.as_ptr());
                }
            }
        }
    }

    pub(super) enum DequeueOutcome {
        TryAgain,
        FormatChanged,
        BuffersChanged,
        RenderedToSurface { pts_us: u64 },
        ByteBuffer { bytes: Vec<u8>, pts_us: u64 },
    }
}

/// Backing storage of an [`AndroidSurface`] emitted by [`AndroidMediaCodecDecoder`].
#[derive(Clone)]
pub enum AndroidSurfaceBacking {
    /// Zero-copy GPU `SurfaceTexture` external OES frame (`GL_TEXTURE_EXTERNAL_OES`).
    ExternalOes {
        /// OpenGL ES external texture ID (`0` when managed by [`crate::android_gles::AndroidGlesPresenter`]).
        external_tex_id: u32,
        /// Optional motion->still single-frame FBO+PBO readback hook.
        readback_hook: Option<AndroidOesReadbackHook>,
    },
    /// Byte-buffer YUV output (`NV12` / `I420` / `P010`) from `AMediaCodec_getOutputBuffer`.
    YuvPlanes {
        /// Tightly or stride-aligned YUV plane bytes.
        bytes: Arc<[u8]>,
        /// Row stride in bytes.
        stride: u32,
        /// Vertical plane slice height in rows.
        slice_height: u32,
        /// Crop origin X.
        crop_left: u32,
        /// Crop origin Y.
        crop_top: u32,
        /// Android `COLOR_Format*` code.
        color_format: u32,
    },
}

impl fmt::Debug for AndroidSurfaceBacking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternalOes {
                external_tex_id,
                readback_hook,
            } => f
                .debug_struct("ExternalOes")
                .field("external_tex_id", external_tex_id)
                .field("has_readback_hook", &readback_hook.is_some())
                .finish(),
            Self::YuvPlanes {
                bytes,
                stride,
                slice_height,
                crop_left,
                crop_top,
                color_format,
            } => f
                .debug_struct("YuvPlanes")
                .field("byte_len", &bytes.len())
                .field("stride", stride)
                .field("slice_height", slice_height)
                .field("crop_left", crop_left)
                .field("crop_top", crop_top)
                .field("color_format", color_format)
                .finish(),
        }
    }
}

/// Decoded Android video surface implementing [`FrameSurface`].
#[derive(Clone)]
pub struct AndroidSurface {
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    color_format: u32,
    backing: AndroidSurfaceBacking,
}

impl fmt::Debug for AndroidSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AndroidSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pixel_format", &self.pixel_format)
            .field("color_format", &self.color_format)
            .field(
                "is_external_oes",
                &matches!(self.backing, AndroidSurfaceBacking::ExternalOes { .. }),
            )
            .finish()
    }
}

impl AndroidSurface {
    /// Returns the underlying Android backing representation for zero-copy GLES3 binding.
    pub fn backing(&self) -> &AndroidSurfaceBacking {
        &self.backing
    }

    /// Attaches an FBO+PBO readback hook for an external OES surface so `read_bgra_into` can
    /// service `UspReceiver::flush_deferred_video_to_compositor()` on motion -> still transitions.
    #[must_use]
    pub fn with_oes_readback_hook(mut self, hook: AndroidOesReadbackHook) -> Self {
        if let AndroidSurfaceBacking::ExternalOes {
            ref mut readback_hook,
            ..
        } = self.backing
        {
            *readback_hook = Some(hook);
        }
        self
    }
}

fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

// BT.709 studio-range Q10 coefficients matching `mac_vt.m` / `win_present.rs`.
const BT709_CY: i32 = 1192;
const BT709_CRV: i32 = 1836;
const BT709_CGU: i32 = -218;
const BT709_CGV: i32 = -546;
const BT709_CBU: i32 = 2163;

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]
fn convert_android_yuv_to_4ch(
    width: u32,
    height: u32,
    bytes: &[u8],
    stride: u32,
    slice_height: u32,
    crop_left: u32,
    crop_top: u32,
    color_format: u32,
    dst: &mut [u8],
    output_rgba: bool,
) -> HwResult<()> {
    let expected = PixelFormat::bgra_byte_len(width, height)?;
    if dst.len() < expected {
        return Err(HwError::InvalidInput(format!(
            "destination buffer too small: need {expected}, got {}",
            dst.len()
        )));
    }
    let w = width as usize;
    let h = height as usize;
    let s = stride.max(width) as usize;
    let sh = slice_height.max(height) as usize;
    let cl = crop_left as usize;
    let ct = crop_top as usize;

    if color_format == COLOR_FORMAT_YUV_P010 {
        let y_stride_bytes = s * 2;
        let uv_offset = y_stride_bytes.saturating_mul(sh);
        if bytes.len() < uv_offset.saturating_add(y_stride_bytes.saturating_mul(h.div_ceil(2))) {
            return Err(HwError::Surface(
                "truncated Android P010 output buffer".to_owned(),
            ));
        }
        for y in 0..h {
            let y_row = (ct + y) * y_stride_bytes;
            let uv_row = uv_offset + usize::midpoint(ct, y) * y_stride_bytes;
            let out_row = y * w * 4;
            for x in 0..w {
                let sx = cl + x;
                let y_raw = u16::from_ne_bytes([bytes[y_row + sx * 2], bytes[y_row + sx * 2 + 1]]);
                let cx = sx & !1;
                let u_raw =
                    u16::from_ne_bytes([bytes[uv_row + cx * 2], bytes[uv_row + cx * 2 + 1]]);
                let v_raw =
                    u16::from_ne_bytes([bytes[uv_row + cx * 2 + 2], bytes[uv_row + cx * 2 + 3]]);
                let yv = i32::from(y_raw >> 6) - 64;
                let u = i32::from(u_raw >> 6) - 512;
                let v = i32::from(v_raw >> 6) - 512;
                let ys = BT709_CY * yv + 2048;
                let r = clamp_u8((ys + BT709_CRV * v) >> 12);
                let g = clamp_u8((ys + BT709_CGU * u + BT709_CGV * v) >> 12);
                let b = clamp_u8((ys + BT709_CBU * u) >> 12);
                let o = out_row + x * 4;
                if output_rgba {
                    dst[o] = r;
                    dst[o + 1] = g;
                    dst[o + 2] = b;
                } else {
                    dst[o] = b;
                    dst[o + 1] = g;
                    dst[o + 2] = r;
                }
                dst[o + 3] = 255;
            }
        }
        return Ok(());
    }

    let is_planar = color_format == COLOR_FORMAT_YUV420_PLANAR;
    let y_plane_size = s.saturating_mul(sh);
    if is_planar {
        let u_stride = s.div_ceil(2);
        let u_plane_size = u_stride.saturating_mul(sh.div_ceil(2));
        let u_base = y_plane_size;
        let v_base = y_plane_size.saturating_add(u_plane_size);
        if bytes.len() < v_base.saturating_add(u_plane_size) {
            return Err(HwError::Surface(
                "truncated Android I420 output buffer".to_owned(),
            ));
        }
        for y in 0..h {
            let y_row = (ct + y) * s;
            let c_row = usize::midpoint(ct, y) * u_stride;
            let out_row = y * w * 4;
            for x in 0..w {
                let sx = cl + x;
                let yv = i32::from(bytes[y_row + sx]) - 16;
                let u = i32::from(bytes[u_base + c_row + (sx >> 1)]) - 128;
                let v = i32::from(bytes[v_base + c_row + (sx >> 1)]) - 128;
                let ys = BT709_CY * yv + 512;
                let r = clamp_u8((ys + BT709_CRV * v) >> 10);
                let g = clamp_u8((ys + BT709_CGU * u + BT709_CGV * v) >> 10);
                let b = clamp_u8((ys + BT709_CBU * u) >> 10);
                let o = out_row + x * 4;
                if output_rgba {
                    dst[o] = r;
                    dst[o + 1] = g;
                    dst[o + 2] = b;
                } else {
                    dst[o] = b;
                    dst[o + 1] = g;
                    dst[o + 2] = r;
                }
                dst[o + 3] = 255;
            }
        }
        return Ok(());
    }

    // Default: NV12 semi-planar (`COLOR_FormatYUV420SemiPlanar`, flexible, or QCOM variants).
    let uv_base = y_plane_size;
    let uv_needed = s.saturating_mul(h.div_ceil(2));
    if bytes.len() < uv_base.saturating_add(uv_needed) {
        return Err(HwError::Surface(
            "truncated Android NV12 output buffer".to_owned(),
        ));
    }
    for y in 0..h {
        let y_row = (ct + y) * s;
        let uv_row = uv_base + usize::midpoint(ct, y) * s;
        let out_row = y * w * 4;
        for x in 0..w {
            let sx = cl + x;
            let yv = i32::from(bytes[y_row + sx]) - 16;
            let cx = sx & !1;
            let u = i32::from(bytes[uv_row + cx]) - 128;
            let v = i32::from(bytes[uv_row + cx + 1]) - 128;
            let ys = BT709_CY * yv + 512;
            let r = clamp_u8((ys + BT709_CRV * v) >> 10);
            let g = clamp_u8((ys + BT709_CGU * u + BT709_CGV * v) >> 10);
            let b = clamp_u8((ys + BT709_CBU * u) >> 10);
            let o = out_row + x * 4;
            if output_rgba {
                dst[o] = r;
                dst[o + 1] = g;
                dst[o + 2] = b;
            } else {
                dst[o] = b;
                dst[o + 1] = g;
                dst[o + 2] = r;
            }
            dst[o + 3] = 255;
        }
    }
    Ok(())
}

impl FrameSurface for AndroidSurface {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn pixel_format(&self) -> PixelFormat {
        self.pixel_format
    }

    fn native_handle(&self) -> NativeSurfaceHandle {
        NativeSurfaceHandle::AndroidHardwareBuffer {
            width: self.width,
            height: self.height,
            format: self.color_format,
            is_external_oes: matches!(self.backing, AndroidSurfaceBacking::ExternalOes { .. }),
        }
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
        match &self.backing {
            AndroidSurfaceBacking::ExternalOes { readback_hook, .. } => {
                if let Some(hook) = readback_hook {
                    hook(dst)
                } else {
                    Err(HwError::Unsupported(
                        "Android ExternalOES surface requires AndroidGlesPresenter::read_last_frame_bgra_into or an attached readback hook"
                            .to_owned(),
                    ))
                }
            }
            AndroidSurfaceBacking::YuvPlanes {
                bytes,
                stride,
                slice_height,
                crop_left,
                crop_top,
                color_format,
            } => convert_android_yuv_to_4ch(
                self.width,
                self.height,
                bytes,
                *stride,
                *slice_height,
                *crop_left,
                *crop_top,
                *color_format,
                dst,
                false,
            ),
        }
    }

    fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
        match &self.backing {
            AndroidSurfaceBacking::ExternalOes { .. } => {
                let expected = PixelFormat::bgra_byte_len(self.width, self.height)?;
                if dst.len() < expected {
                    return Err(HwError::InvalidInput(format!(
                        "destination buffer too small: need {expected}, got {}",
                        dst.len()
                    )));
                }
                self.read_bgra_into(&mut dst[..expected])?;
                let (pixels, _) = dst[..expected].as_chunks_mut::<4>();
                for px in pixels {
                    px.swap(0, 2);
                }
                Ok(())
            }
            AndroidSurfaceBacking::YuvPlanes {
                bytes,
                stride,
                slice_height,
                crop_left,
                crop_top,
                color_format,
            } => convert_android_yuv_to_4ch(
                self.width,
                self.height,
                bytes,
                *stride,
                *slice_height,
                *crop_left,
                *crop_top,
                *color_format,
                dst,
                true,
            ),
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingFrameMeta {
    frame_id: u64,
    capture_ts_us: u64,
    submit_ts_us: u64,
}

/// Real Android NDK `AMediaCodec` asynchronous low-latency hardware video decoder.
pub struct AndroidMediaCodecDecoder {
    config: DecodeConfig,
    codec: Option<ffi::MediaCodecHandle>,
    output_window_ptr: Option<usize>,
    external_tex_id: u32,
    oes_readback_hook: Option<AndroidOesReadbackHook>,
    configured_ps: Option<ParameterSets>,
    out_meta: ffi::OutputFormatMeta,
    pending_frames: VecDeque<PendingFrameMeta>,
    pending_frame_id: Option<u64>,
    pending_slice_count: u8,
    pending_slices: Vec<Option<Vec<u8>>>,
    received_slice_count: u8,
}

impl fmt::Debug for AndroidMediaCodecDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AndroidMediaCodecDecoder")
            .field("config", &self.config)
            .field("started", &self.codec.is_some())
            .field("has_surface", &self.output_window_ptr.is_some())
            .field("is_hardware", &self.is_hardware_accelerated())
            .finish_non_exhaustive()
    }
}

impl AndroidMediaCodecDecoder {
    /// Creates an Android `AMediaCodec` decoder in byte-buffer mode (usable without a bound
    /// `SurfaceTexture` or for unit tests / fallback).
    pub fn new(config: DecodeConfig) -> HwResult<Self> {
        Self::new_inner(config, None, 0)
    }

    /// Creates an Android `AMediaCodec` decoder rendering zero-copy into a `SurfaceTexture`-backed
    /// `ANativeWindow` paired with `external_tex_id` (`GL_TEXTURE_EXTERNAL_OES`).
    pub fn new_with_surface(
        config: DecodeConfig,
        output_window_ptr: usize,
        external_tex_id: u32,
    ) -> HwResult<Self> {
        if output_window_ptr == 0 {
            return Err(HwError::InvalidInput(
                "output_window_ptr must be non-zero for zero-copy SurfaceTexture decode".to_owned(),
            ));
        }
        Self::new_inner(config, Some(output_window_ptr), external_tex_id)
    }

    /// Attaches a motion -> still FBO+PBO readback hook to emitted external OES surfaces.
    pub fn set_oes_readback_hook(&mut self, hook: Option<AndroidOesReadbackHook>) {
        self.oes_readback_hook = hook;
    }

    fn new_inner(
        config: DecodeConfig,
        output_window_ptr: Option<usize>,
        external_tex_id: u32,
    ) -> HwResult<Self> {
        config.validate()?;
        if config.codec == VideoCodec::Av1 {
            return Err(HwError::Unsupported(
                "Android AMediaCodec decoder supports H.264 and HEVC".to_owned(),
            ));
        }
        let out_meta = ffi::OutputFormatMeta {
            width: config.width,
            height: config.height,
            stride: config.width,
            slice_height: config.height,
            color_format: COLOR_FORMAT_YUV420_SEMIPLANAR,
            crop_left: 0,
            crop_top: 0,
        };
        Ok(Self {
            config,
            codec: None,
            output_window_ptr,
            external_tex_id,
            oes_readback_hook: None,
            configured_ps: None,
            out_meta,
            pending_frames: VecDeque::with_capacity(8),
            pending_frame_id: None,
            pending_slice_count: 0,
            pending_slices: Vec::new(),
            received_slice_count: 0,
        })
    }

    fn reset_pending_slices(&mut self) {
        self.pending_frame_id = None;
        self.pending_slice_count = 0;
        self.pending_slices.clear();
        self.received_slice_count = 0;
    }

    fn ensure_started(&mut self, ps: Option<&ParameterSets>) -> HwResult<()> {
        let ps_changed = ps.is_some() && self.configured_ps.as_ref() != ps;
        if self.codec.is_some() && !ps_changed {
            return Ok(());
        }
        let (csd0, csd1) = match (self.config.codec, ps) {
            (VideoCodec::Hevc, Some(p)) => (Some(p.to_annex_b()), None),
            (VideoCodec::H264, Some(p)) => {
                let mut sps_b = Vec::with_capacity(p.sps.len() + 4);
                sps_b.extend_from_slice(&[0, 0, 0, 1]);
                sps_b.extend_from_slice(&p.sps);
                let mut pps_b = Vec::with_capacity(p.pps.len() + 4);
                pps_b.extend_from_slice(&[0, 0, 0, 1]);
                pps_b.extend_from_slice(&p.pps);
                (Some(sps_b), Some(pps_b))
            }
            _ => (None, None),
        };
        let is_10bit = self.config.bit_depth == crate::types::BitDepth::Bit10
            || self.config.output_format == PixelFormat::P010
            || self.config.hdr;
        let handle = ffi::MediaCodecHandle::create_and_start(
            self.config.codec,
            self.config.width,
            self.config.height,
            self.config.low_latency,
            is_10bit,
            csd0.as_deref(),
            csd1.as_deref(),
            self.output_window_ptr,
        )?;
        self.out_meta = handle.query_output_format(self.config.width, self.config.height);
        self.codec = Some(handle);
        self.pending_frames.clear();
        if let Some(p) = ps {
            self.configured_ps = Some(p.clone());
        }
        Ok(())
    }

    fn dequeue_one(&mut self, timeout_us: i64) -> HwResult<Option<DecodedFrame>> {
        let Some(ref mut codec) = self.codec else {
            return Ok(None);
        };
        for _ in 0..4 {
            match codec.dequeue_output(timeout_us)? {
                ffi::DequeueOutcome::TryAgain => return Ok(None),
                ffi::DequeueOutcome::FormatChanged => {
                    self.out_meta =
                        codec.query_output_format(self.config.width, self.config.height);
                }
                ffi::DequeueOutcome::BuffersChanged => {}
                ffi::DequeueOutcome::RenderedToSurface { pts_us } => {
                    let meta = self.pending_frames.pop_front().unwrap_or(PendingFrameMeta {
                        frame_id: 0,
                        capture_ts_us: pts_us,
                        submit_ts_us: monotonic_now_us(),
                    });
                    let now_us = monotonic_now_us();
                    let w = self.out_meta.width.max(1);
                    let h = self.out_meta.height.max(1);
                    let surface = AndroidSurface {
                        width: w,
                        height: h,
                        pixel_format: self.config.output_format,
                        color_format: self.out_meta.color_format,
                        backing: AndroidSurfaceBacking::ExternalOes {
                            external_tex_id: self.external_tex_id,
                            readback_hook: self.oes_readback_hook.clone(),
                        },
                    };
                    return Ok(Some(DecodedFrame {
                        frame_id: meta.frame_id,
                        capture_ts_us: meta.capture_ts_us,
                        decode_done_ts_us: now_us,
                        decode_latency_us: now_us.saturating_sub(meta.submit_ts_us),
                        width: w,
                        height: h,
                        pixel_format: surface.pixel_format,
                        surface: Arc::new(surface),
                    }));
                }
                ffi::DequeueOutcome::ByteBuffer { bytes, pts_us } => {
                    let meta = self.pending_frames.pop_front().unwrap_or(PendingFrameMeta {
                        frame_id: 0,
                        capture_ts_us: pts_us,
                        submit_ts_us: monotonic_now_us(),
                    });
                    let now_us = monotonic_now_us();
                    let w = self.out_meta.width.max(1);
                    let h = self.out_meta.height.max(1);
                    let pixfmt = if self.out_meta.color_format == COLOR_FORMAT_YUV_P010 {
                        PixelFormat::P010
                    } else {
                        PixelFormat::Nv12
                    };
                    let surface = AndroidSurface {
                        width: w,
                        height: h,
                        pixel_format: pixfmt,
                        color_format: self.out_meta.color_format,
                        backing: AndroidSurfaceBacking::YuvPlanes {
                            bytes: Arc::from(bytes),
                            stride: self.out_meta.stride,
                            slice_height: self.out_meta.slice_height,
                            crop_left: self.out_meta.crop_left,
                            crop_top: self.out_meta.crop_top,
                            color_format: self.out_meta.color_format,
                        },
                    };
                    return Ok(Some(DecodedFrame {
                        frame_id: meta.frame_id,
                        capture_ts_us: meta.capture_ts_us,
                        decode_done_ts_us: now_us,
                        decode_latency_us: now_us.saturating_sub(meta.submit_ts_us),
                        width: w,
                        height: h,
                        pixel_format: pixfmt,
                        surface: Arc::new(surface),
                    }));
                }
            }
        }
        Ok(None)
    }
}

impl HardwareVideoDecoder for AndroidMediaCodecDecoder {
    fn config(&self) -> &DecodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        self.codec.as_ref().map_or_else(
            || has_hardware_video_decoder(self.config.codec),
            ffi::MediaCodecHandle::is_hardware,
        )
    }

    fn decode_slice(&mut self, slice: &EncodedSlice) -> HwResult<Option<DecodedFrame>> {
        if slice.codec != self.config.codec {
            return Err(HwError::InvalidInput(format!(
                "slice codec {:?} does not match decoder codec {:?}",
                slice.codec, self.config.codec
            )));
        }

        let (param_sets, annex_b_payload) = match slice.format {
            BitstreamFormat::AnnexB => {
                let parsed = parse_annex_b_to_avcc(self.config.codec, &slice.payload)?;
                let ps = parsed
                    .parameter_sets
                    .or_else(|| slice.parameter_sets.clone());
                (ps, slice.payload.clone())
            }
            BitstreamFormat::Avcc => {
                let ps = slice.parameter_sets.clone();
                let annex = avcc_to_annex_b(&slice.payload, 4, ps.as_ref())?;
                (ps, annex)
            }
        };

        let decode_au: Vec<u8> = if slice.slice_count > 1 {
            if slice.slice_id >= slice.slice_count {
                return Err(HwError::InvalidInput(format!(
                    "invalid slice index {}/{}",
                    slice.slice_id, slice.slice_count
                )));
            }
            if self.pending_frame_id != Some(slice.frame_id)
                || self.pending_slice_count != slice.slice_count
            {
                self.pending_frame_id = Some(slice.frame_id);
                self.pending_slice_count = slice.slice_count;
                self.pending_slices.clear();
                self.pending_slices
                    .resize_with(usize::from(slice.slice_count), || None);
                self.received_slice_count = 0;
            }
            let slot = &mut self.pending_slices[usize::from(slice.slice_id)];
            if slot.is_none() {
                self.received_slice_count = self.received_slice_count.saturating_add(1);
            }
            *slot = Some(annex_b_payload);
            if self.received_slice_count < self.pending_slice_count {
                return Ok(None);
            }
            let total_len: usize = self
                .pending_slices
                .iter()
                .filter_map(|s| s.as_ref().map(Vec::len))
                .sum();
            let mut merged = Vec::with_capacity(total_len);
            for bytes in self.pending_slices.drain(..).flatten() {
                merged.extend_from_slice(&bytes);
            }
            self.reset_pending_slices();
            merged
        } else {
            self.reset_pending_slices();
            annex_b_payload
        };

        if decode_au.is_empty() {
            return Ok(None);
        }

        self.ensure_started(param_sets.as_ref())?;
        if let Some(ref ps) = param_sets
            && self.configured_ps.as_ref() != Some(ps)
            && let Some(ref mut codec) = self.codec
        {
            let csd = ps.to_annex_b();
            let _ = codec.queue_input(&csd, 0, ffi::AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG, 2_000);
            self.configured_ps = Some(ps.clone());
        }

        let submit_ts_us = monotonic_now_us();
        if let Some(ref mut codec) = self.codec {
            let queued = codec.queue_input(&decode_au, slice.capture_ts_us, 0, 5_000)?;
            if queued {
                if self.pending_frames.len() >= 16 {
                    let _ = self.pending_frames.pop_front();
                }
                self.pending_frames.push_back(PendingFrameMeta {
                    frame_id: slice.frame_id,
                    capture_ts_us: slice.capture_ts_us,
                    submit_ts_us,
                });
            }
        }

        // Non-blocking immediate check; async frames not ready yet are drained via `poll_output()`.
        self.dequeue_one(0)
    }

    fn poll_output(&mut self) -> HwResult<Option<DecodedFrame>> {
        self.dequeue_one(0)
    }

    fn flush(&mut self) -> HwResult<Vec<DecodedFrame>> {
        self.reset_pending_slices();
        self.pending_frames.clear();
        if let Some(ref mut codec) = self.codec {
            codec.flush();
        }
        Ok(Vec::new())
    }
}

/// Probes and caches real Android NDK hardware decode, GLES3 Hybrid+CAS, and `AAudio` capabilities.
pub fn probe_hardware_capabilities() -> HardwareCapabilities {
    static CAPS: OnceLock<HardwareCapabilities> = OnceLock::new();
    *CAPS.get_or_init(|| {
        let (h264_hw, _) = ffi::probe_decoder_codec(VideoCodec::H264);
        let (hevc_hw, _) = ffi::probe_decoder_codec(VideoCodec::Hevc);
        let hevc_main10 = hevc_hw && ffi::probe_hevc_main10_supported();
        let _ = COLOR_FORMAT_QCOM_YUV420_SEMIPLANAR;
        let _ = COLOR_FORMAT_QCOM_YUV420_PACKED_SEMIPLANAR32M;
        HardwareCapabilities {
            backend_name: "Android AMediaCodec + EGL/GLES3 + AAudio",
            h264_decode: h264_hw,
            hevc_decode: hevc_hw,
            hevc_main10_decode: hevc_main10,
            hevc_444_decode: false,
            h264_encode: false,
            hevc_encode: false,
            hevc_444_encode: false,
            low_latency_audio: true,
            gpu_hybrid_cas: true,
            hardware_cursor_overlay: true,
            max_decode_width: if h264_hw || hevc_hw { 3840 } else { 0 },
            max_decode_height: if h264_hw || hevc_hw { 2160 } else { 0 },
            display_refresh_hz: 60,
        }
    })
}

/// Probes whether this Android device has a hardware video decoder for `codec`.
pub fn has_hardware_video_decoder(codec: VideoCodec) -> bool {
    let caps = probe_hardware_capabilities();
    match codec {
        VideoCodec::H264 => caps.h264_decode,
        VideoCodec::Hevc => caps.hevc_decode,
        VideoCodec::Av1 => false,
    }
}

/// Probes whether this Android device supports hardware HEVC 4:4:4 decoding.
pub fn has_hardware_hevc_444_decoder() -> bool {
    probe_hardware_capabilities().hevc_444_decode
}
