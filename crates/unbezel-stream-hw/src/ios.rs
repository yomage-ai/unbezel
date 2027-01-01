//! Real iOS hardware video decoding (`VideoToolbox`), zero-copy `CAMetalLayer` single-pass
//! Hybrid + CAS + Zoom/Loupe/Cursor presentation (`Metal`), low-latency `AudioQueue` playback,
//! and 120 Hz `ProMotion` `CADisplayLink` `VSync` tracking.
//!
//! All `unsafe` FFI code is strictly confined to private `mod ffi`; the entire public API is
//! 100% safe Rust. Compiles for both iOS devices (`aarch64-apple-ios`) and iOS Simulator
//! (`aarch64-apple-ios-sim`).

use std::any::Any;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::error::{HwError, HwResult};
use crate::mobile::{
    CursorUploadAction, CursorUploadCache, DirtyUploadPlan, MobileSurfacePresenter,
    plan_dirty_rect_upload,
};
use crate::nalu::parse_annex_b_to_avcc;
use crate::traits::{AudioRenderSink, HardwareVideoDecoder};
use crate::types::{
    BitDepth, BitstreamFormat, ChromaFormat, DecodeConfig, DecodedFrame, DirtyRect, EncodedSlice,
    FrameSurface, GpuComposeTiming, HardwareCapabilities, HardwareCursorOverlay,
    MobileNativeSurface, NativeSurfaceHandle, ParameterSets, PixelFormat, VideoCodec,
    ViewportTransform, VsyncSample, monotonic_now_us,
};
use crate::win_present::{HybridOverlayInput, sanitize_cas_sharpness};

#[allow(unsafe_code)]
mod ffi {
    use std::ffi::{c_char, c_void};
    use std::ptr::{self, NonNull};

    use crate::error::{HwError, HwResult};
    use crate::types::{
        BitDepth, ChromaFormat, DirtyRect, GpuComposeTiming, ParameterSets, PixelFormat, VideoCodec,
    };

    const UNBEZEL_IOS_OK: i32 = 0;
    const UNBEZEL_IOS_UNAVAILABLE: i32 = 1;
    const UNBEZEL_IOS_PERMISSION_DENIED: i32 = 2;
    const UNBEZEL_IOS_TIMEOUT: i32 = 3;
    const UNBEZEL_IOS_INVALID_ARG: i32 = 4;
    const UNBEZEL_IOS_CODEC_ERROR: i32 = 6;
    const UNBEZEL_IOS_NO_FRAME: i32 = 7;

    const UNBEZEL_IOS_CODEC_HEVC: u32 = 0;
    const UNBEZEL_IOS_CODEC_H264: u32 = 1;
    const UNBEZEL_IOS_CODEC_AV1: u32 = 2;

    const UNBEZEL_IOS_PIXFMT_BGRA8: u32 = 0;
    const UNBEZEL_IOS_PIXFMT_NV12: u32 = 1;
    const UNBEZEL_IOS_PIXFMT_P010: u32 = 2;

    const UNBEZEL_IOS_CHROMA_420: u32 = 0;
    const UNBEZEL_IOS_CHROMA_444: u32 = 1;

    const UNBEZEL_IOS_BITDEPTH_8: u32 = 8;
    const UNBEZEL_IOS_BITDEPTH_10: u32 = 10;

    #[repr(C)]
    pub(super) struct OpaqueCvPixelBuffer {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueIosVtDecoder {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueIosMetalPresenter {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueIosDisplayLink {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(super) struct RawIosRect {
        pub x: u32,
        pub y: u32,
        pub width: u32,
        pub height: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(super) struct RawIosViewportUniforms {
        pub u_scale: f32,
        pub v_scale: f32,
        pub u_offset: f32,
        pub v_offset: f32,
        pub src_width: f32,
        pub src_height: f32,
        pub dst_width: f32,
        pub dst_height: f32,
        pub magnifier_active: u32,
        pub magnifier_x: f32,
        pub magnifier_y: f32,
        pub magnifier_zoom: f32,
        pub cursor_visible: u32,
        pub cursor_x: f32,
        pub cursor_y: f32,
        pub cursor_hotspot_x: f32,
        pub cursor_hotspot_y: f32,
        pub cursor_w: f32,
        pub cursor_h: f32,
        pub _pad0: u32,
        pub backdrop_r: f32,
        pub backdrop_g: f32,
        pub backdrop_b: f32,
        pub _pad1: f32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct RawIosComposeOut {
        bind_latency_us: u64,
        gpu_compose_us: u64,
        total_us: u64,
        width: u32,
        height: u32,
        iosurface_id: u32,
        sharp_tiles: u32,
        video_tiles: u32,
        zero_copy: u8,
        cas_applied: u8,
        hybrid_mask_applied: u8,
        _pad0: u8,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub(super) struct RawIosCapabilitiesOut {
        pub h264_decode: u8,
        pub hevc_decode: u8,
        pub hevc_main10_decode: u8,
        pub metal_available: u8,
        pub display_refresh_hz: u32,
    }

    unsafe extern "C" {
        fn unbezel_ios_display_refresh_hz() -> u32;
        fn unbezel_ios_probe_capabilities(out_caps: *mut RawIosCapabilitiesOut);

        fn unbezel_ios_pb_retain(pb: *mut OpaqueCvPixelBuffer) -> *mut OpaqueCvPixelBuffer;
        fn unbezel_ios_pb_release(pb: *mut OpaqueCvPixelBuffer);
        fn unbezel_ios_pb_info(
            pb: *mut OpaqueCvPixelBuffer,
            out_width: *mut u32,
            out_height: *mut u32,
            out_pixfmt: *mut u32,
            out_iosurface_id: *mut u32,
        ) -> i32;
        fn unbezel_ios_pb_cv_fourcc(pb: *mut OpaqueCvPixelBuffer) -> u32;
        fn unbezel_ios_pb_read_bgra(
            pb: *mut OpaqueCvPixelBuffer,
            dst: *mut u8,
            dst_len: usize,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_pb_read_rgba(
            pb: *mut OpaqueCvPixelBuffer,
            dst: *mut u8,
            dst_len: usize,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;

        fn unbezel_ios_vt_decoder_create(
            codec_id: u32,
            output_pixfmt: u32,
            low_latency: u8,
            chroma_format: u32,
            bit_depth: u32,
            hdr: u8,
            out_dec: *mut *mut OpaqueIosVtDecoder,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_vt_decoder_configure_hevc(
            dec: *mut OpaqueIosVtDecoder,
            vps: *const u8,
            vps_len: usize,
            sps: *const u8,
            sps_len: usize,
            pps: *const u8,
            pps_len: usize,
            out_is_hardware: *mut u8,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_vt_decoder_configure_h264(
            dec: *mut OpaqueIosVtDecoder,
            sps: *const u8,
            sps_len: usize,
            pps: *const u8,
            pps_len: usize,
            out_is_hardware: *mut u8,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_vt_decoder_decode(
            dec: *mut OpaqueIosVtDecoder,
            avcc_data: *const u8,
            avcc_len: usize,
            pts_us: u64,
            out_pb: *mut *mut OpaqueCvPixelBuffer,
            out_decode_latency_us: *mut u64,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_vt_decoder_flush(dec: *mut OpaqueIosVtDecoder);
        fn unbezel_ios_vt_decoder_destroy(dec: *mut OpaqueIosVtDecoder);

        fn unbezel_ios_metal_presenter_create(
            out_presenter: *mut *mut OpaqueIosMetalPresenter,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_metal_presenter_attach(
            p: *mut OpaqueIosMetalPresenter,
            raw_metal_layer: *mut c_void,
            width: u32,
            height: u32,
            scale: f32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_metal_presenter_resize(
            p: *mut OpaqueIosMetalPresenter,
            width: u32,
            height: u32,
            scale: f32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_metal_presenter_upload_cursor(
            p: *mut OpaqueIosMetalPresenter,
            rgba: *const u8,
            width: u32,
            height: u32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn unbezel_ios_metal_presenter_present_hybrid(
            p: *mut OpaqueIosMetalPresenter,
            pb: *mut OpaqueCvPixelBuffer,
            lossless_rgba: *const u8,
            lossless_rgba_len: usize,
            dirty_rects: *const RawIosRect,
            dirty_rect_count: u32,
            tile_mask_r8: *const u8,
            mask_cols: u32,
            mask_rows: u32,
            tile_size: u32,
            cas_sharpness: f32,
            vp_uniforms: *const RawIosViewportUniforms,
            out_info: *mut RawIosComposeOut,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn unbezel_ios_metal_presenter_present_rgba_dirty(
            p: *mut OpaqueIosMetalPresenter,
            rgba: *const u8,
            rgba_len: usize,
            width: u32,
            height: u32,
            dirty_rects: *const RawIosRect,
            dirty_rect_count: u32,
            vp_uniforms: *const RawIosViewportUniforms,
            out_info: *mut RawIosComposeOut,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_metal_presenter_re_present(
            p: *mut OpaqueIosMetalPresenter,
            vp_uniforms: *const RawIosViewportUniforms,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_metal_presenter_read_last_bgra(
            p: *mut OpaqueIosMetalPresenter,
            dst: *mut u8,
            dst_len: usize,
            out_width: *mut u32,
            out_height: *mut u32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_ios_metal_presenter_detach_sync(p: *mut OpaqueIosMetalPresenter);
        fn unbezel_ios_metal_presenter_destroy(p: *mut OpaqueIosMetalPresenter);

        fn unbezel_ios_display_link_create(out_dl: *mut *mut OpaqueIosDisplayLink) -> i32;
        fn unbezel_ios_display_link_next_vblank(
            dl: *mut OpaqueIosDisplayLink,
            out_delta_us: *mut u64,
            out_period_us: *mut u64,
        ) -> u8;
        fn unbezel_ios_display_link_destroy(dl: *mut OpaqueIosDisplayLink);

        /* Shared Apple lock-free SPSC AudioQueue output (`src/apple_audio.m`). */
        fn unbezel_mac_audio_out_create(out_handle: *mut *mut c_void) -> i32;
        fn unbezel_mac_audio_out_write(handle: *mut c_void, pcm: *const i16, sample_count: usize);
        fn unbezel_mac_audio_out_set_muted(handle: *mut c_void, muted: u8);
        fn unbezel_mac_audio_out_destroy(handle: *mut c_void);
    }

    fn c_buf_to_string(buf: &[c_char]) -> String {
        let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let bytes: Vec<u8> = buf[..nul_pos].iter().map(|&c| c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn map_status(status: i32, err_buf: &[c_char], fallback: &str) -> HwError {
        let raw_msg = c_buf_to_string(err_buf);
        let msg = if raw_msg.is_empty() {
            fallback.to_owned()
        } else {
            raw_msg
        };
        match status {
            UNBEZEL_IOS_PERMISSION_DENIED => HwError::PermissionDenied(msg),
            UNBEZEL_IOS_UNAVAILABLE => HwError::Unsupported(msg),
            UNBEZEL_IOS_TIMEOUT => HwError::Timeout(msg),
            UNBEZEL_IOS_INVALID_ARG => HwError::InvalidInput(msg),
            UNBEZEL_IOS_CODEC_ERROR => HwError::Codec(msg),
            _ => HwError::Backend {
                code: status,
                message: msg,
            },
        }
    }

    fn codec_to_id(codec: VideoCodec) -> u32 {
        match codec {
            VideoCodec::Hevc => UNBEZEL_IOS_CODEC_HEVC,
            VideoCodec::H264 => UNBEZEL_IOS_CODEC_H264,
            VideoCodec::Av1 => UNBEZEL_IOS_CODEC_AV1,
        }
    }

    fn pixfmt_to_id(fmt: PixelFormat) -> u32 {
        match fmt {
            PixelFormat::Bgra8 => UNBEZEL_IOS_PIXFMT_BGRA8,
            PixelFormat::Nv12 => UNBEZEL_IOS_PIXFMT_NV12,
            PixelFormat::P010 => UNBEZEL_IOS_PIXFMT_P010,
        }
    }

    fn id_to_pixfmt(id: u32) -> PixelFormat {
        match id {
            UNBEZEL_IOS_PIXFMT_NV12 => PixelFormat::Nv12,
            UNBEZEL_IOS_PIXFMT_P010 => PixelFormat::P010,
            _ => PixelFormat::Bgra8,
        }
    }

    pub(super) fn probe_capabilities() -> RawIosCapabilitiesOut {
        let mut out = RawIosCapabilitiesOut::default();
        // SAFETY: `out` is a valid stack struct.
        unsafe { unbezel_ios_probe_capabilities(&raw mut out) };
        out
    }

    pub(super) fn display_refresh_hz() -> u32 {
        // SAFETY: Safe ObjC bridge guarded by `@autoreleasepool` / `@try` and `isMainThread`.
        unsafe { unbezel_ios_display_refresh_hz() }
    }

    /// Reference-counted safe owner of an iOS `CVPixelBufferRef`.
    pub(super) struct IosCvPixelBufferHandle {
        ptr: NonNull<OpaqueCvPixelBuffer>,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        iosurface_id: u32,
    }

    // SAFETY: CoreVideo retain/release is thread-safe and pixels are read-only once wrapped.
    unsafe impl Send for IosCvPixelBufferHandle {}
    // SAFETY: Same invariant.
    unsafe impl Sync for IosCvPixelBufferHandle {}

    impl Clone for IosCvPixelBufferHandle {
        fn clone(&self) -> Self {
            // SAFETY: `self.ptr` is a live retained `CVPixelBufferRef`.
            let retained = unsafe { unbezel_ios_pb_retain(self.ptr.as_ptr()) };
            let ptr = NonNull::new(retained).expect("CVPixelBufferRetain returned null");
            Self {
                ptr,
                width: self.width,
                height: self.height,
                pixel_format: self.pixel_format,
                iosurface_id: self.iosurface_id,
            }
        }
    }

    impl Drop for IosCvPixelBufferHandle {
        fn drop(&mut self) {
            // SAFETY: Releases the exact +1 retain owned by this handle.
            unsafe { unbezel_ios_pb_release(self.ptr.as_ptr()) };
        }
    }

    impl IosCvPixelBufferHandle {
        fn from_owned_raw(raw: *mut OpaqueCvPixelBuffer) -> HwResult<Self> {
            let Some(ptr) = NonNull::new(raw) else {
                return Err(HwError::Surface("null iOS CVPixelBufferRef".to_owned()));
            };
            let mut w = 0u32;
            let mut h = 0u32;
            let mut pf = 0u32;
            let mut sid = 0u32;
            // SAFETY: `ptr` is valid and owned by us.
            let st = unsafe {
                unbezel_ios_pb_info(
                    ptr.as_ptr(),
                    &raw mut w,
                    &raw mut h,
                    &raw mut pf,
                    &raw mut sid,
                )
            };
            if st != UNBEZEL_IOS_OK {
                // SAFETY: Release owned pixel buffer before returning error.
                unsafe { unbezel_ios_pb_release(ptr.as_ptr()) };
                return Err(HwError::Surface(
                    "failed to query iOS CVPixelBuffer metadata".to_owned(),
                ));
            }
            Ok(Self {
                ptr,
                width: w,
                height: h,
                pixel_format: id_to_pixfmt(pf),
                iosurface_id: sid,
            })
        }

        pub(super) const fn as_ptr(&self) -> *mut OpaqueCvPixelBuffer {
            self.ptr.as_ptr()
        }

        pub(super) const fn width(&self) -> u32 {
            self.width
        }

        pub(super) const fn height(&self) -> u32 {
            self.height
        }

        pub(super) const fn pixel_format(&self) -> PixelFormat {
            self.pixel_format
        }

        pub(super) const fn iosurface_id(&self) -> u32 {
            self.iosurface_id
        }

        pub(super) fn cv_fourcc(&self) -> u32 {
            // SAFETY: `self.ptr` is a live `CVPixelBufferRef`.
            unsafe { unbezel_ios_pb_cv_fourcc(self.ptr.as_ptr()) }
        }

        pub(super) fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `dst` is writable for `dst.len()` bytes.
            let st = unsafe {
                unbezel_ios_pb_read_bgra(
                    self.ptr.as_ptr(),
                    dst.as_mut_ptr(),
                    dst.len(),
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "iOS CVPixelBuffer BGRA read failed",
                ));
            }
            Ok(())
        }

        pub(super) fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `dst` is writable for `dst.len()` bytes.
            let st = unsafe {
                unbezel_ios_pb_read_rgba(
                    self.ptr.as_ptr(),
                    dst.as_mut_ptr(),
                    dst.len(),
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "iOS CVPixelBuffer RGBA read failed",
                ));
            }
            Ok(())
        }
    }

    pub(super) struct IosVtDecoderHandle {
        ptr: NonNull<OpaqueIosVtDecoder>,
        is_hardware: bool,
    }

    // SAFETY: `UnbezelIosVtDecoder` uses internal mutex synchronization and is exclusively mutated via `&mut self`.
    unsafe impl Send for IosVtDecoderHandle {}

    impl Drop for IosVtDecoderHandle {
        fn drop(&mut self) {
            // SAFETY: Owned decoder handle created by `unbezel_ios_vt_decoder_create`.
            unsafe { unbezel_ios_vt_decoder_destroy(self.ptr.as_ptr()) };
        }
    }

    impl IosVtDecoderHandle {
        pub(super) fn create(
            codec: VideoCodec,
            output_pixfmt: PixelFormat,
            low_latency: bool,
            chroma_format: ChromaFormat,
            bit_depth: BitDepth,
            hdr: bool,
        ) -> HwResult<Self> {
            let mut raw: *mut OpaqueIosVtDecoder = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            let chroma_id = match chroma_format {
                ChromaFormat::Yuv420 => UNBEZEL_IOS_CHROMA_420,
                ChromaFormat::Yuv444 => UNBEZEL_IOS_CHROMA_444,
            };
            let bd_id = match bit_depth {
                BitDepth::Bit8 => UNBEZEL_IOS_BITDEPTH_8,
                BitDepth::Bit10 => UNBEZEL_IOS_BITDEPTH_10,
            };
            // SAFETY: Valid out pointers.
            let st = unsafe {
                unbezel_ios_vt_decoder_create(
                    codec_to_id(codec),
                    pixfmt_to_id(output_pixfmt),
                    u8::from(low_latency),
                    chroma_id,
                    bd_id,
                    u8::from(hdr),
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "failed to create iOS VideoToolbox decoder",
                ));
            }
            let ptr = NonNull::new(raw).ok_or_else(|| {
                HwError::Codec("iOS VideoToolbox decoder returned null".to_owned())
            })?;
            Ok(Self {
                ptr,
                is_hardware: false,
            })
        }

        pub(super) const fn is_hardware(&self) -> bool {
            self.is_hardware
        }

        pub(super) fn configure(&mut self, codec: VideoCodec, ps: &ParameterSets) -> HwResult<()> {
            let mut is_hw = 0u8;
            let mut err_buf = [0 as c_char; 512];
            let st = match codec {
                VideoCodec::Hevc => {
                    let Some(vps) = ps.vps.as_deref() else {
                        return Err(HwError::InvalidInput(
                            "HEVC parameter sets missing VPS".to_owned(),
                        ));
                    };
                    // SAFETY: Valid slices and decoder pointer.
                    unsafe {
                        unbezel_ios_vt_decoder_configure_hevc(
                            self.ptr.as_ptr(),
                            vps.as_ptr(),
                            vps.len(),
                            ps.sps.as_ptr(),
                            ps.sps.len(),
                            ps.pps.as_ptr(),
                            ps.pps.len(),
                            &raw mut is_hw,
                            err_buf.as_mut_ptr(),
                            err_buf.len(),
                        )
                    }
                }
                VideoCodec::H264 => {
                    // SAFETY: Valid slices and decoder pointer.
                    unsafe {
                        unbezel_ios_vt_decoder_configure_h264(
                            self.ptr.as_ptr(),
                            ps.sps.as_ptr(),
                            ps.sps.len(),
                            ps.pps.as_ptr(),
                            ps.pps.len(),
                            &raw mut is_hw,
                            err_buf.as_mut_ptr(),
                            err_buf.len(),
                        )
                    }
                }
                VideoCodec::Av1 => {
                    return Err(HwError::Unsupported(
                        "iOS VideoToolbox decoder does not support AV1".to_owned(),
                    ));
                }
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "failed to configure iOS VideoToolbox decoder",
                ));
            }
            self.is_hardware = is_hw != 0;
            Ok(())
        }

        pub(super) fn decode(
            &mut self,
            avcc: &[u8],
            pts_us: u64,
        ) -> HwResult<Option<(IosCvPixelBufferHandle, u64)>> {
            let mut raw_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut lat_us = 0u64;
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Valid AVCC slice and out pointers.
            let st = unsafe {
                unbezel_ios_vt_decoder_decode(
                    self.ptr.as_ptr(),
                    avcc.as_ptr(),
                    avcc.len(),
                    pts_us,
                    &raw mut raw_pb,
                    &raw mut lat_us,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st == UNBEZEL_IOS_NO_FRAME {
                return Ok(None);
            }
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(st, &err_buf, "iOS VideoToolbox decode failed"));
            }
            let pb = IosCvPixelBufferHandle::from_owned_raw(raw_pb)?;
            Ok(Some((pb, lat_us)))
        }

        pub(super) fn flush(&mut self) {
            // SAFETY: Valid decoder handle.
            unsafe { unbezel_ios_vt_decoder_flush(self.ptr.as_ptr()) };
        }
    }

    pub(super) struct IosMetalPresenterHandle {
        ptr: NonNull<OpaqueIosMetalPresenter>,
    }

    // SAFETY: Internal `pthread_mutex_t` and atomic detach guard serialize all Metal queue operations.
    unsafe impl Send for IosMetalPresenterHandle {}

    impl Drop for IosMetalPresenterHandle {
        fn drop(&mut self) {
            // SAFETY: Destroys and synchronously drains owned presenter.
            unsafe { unbezel_ios_metal_presenter_destroy(self.ptr.as_ptr()) };
        }
    }

    impl IosMetalPresenterHandle {
        pub(super) fn create() -> HwResult<Self> {
            let mut raw: *mut OpaqueIosMetalPresenter = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Valid out pointers.
            let st = unsafe {
                unbezel_ios_metal_presenter_create(
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "failed to create iOS Metal presenter",
                ));
            }
            let ptr = NonNull::new(raw)
                .ok_or_else(|| HwError::Surface("iOS Metal presenter returned null".to_owned()))?;
            Ok(Self { ptr })
        }

        pub(super) fn attach(
            &mut self,
            layer_ptr: usize,
            width: u32,
            height: u32,
            scale: f32,
        ) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Caller passed a live `CAMetalLayer *` address from UIKit/Swift.
            let st = unsafe {
                unbezel_ios_metal_presenter_attach(
                    self.ptr.as_ptr(),
                    layer_ptr as *mut c_void,
                    width,
                    height,
                    scale,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(st, &err_buf, "failed to attach CAMetalLayer"));
            }
            Ok(())
        }

        pub(super) fn resize(&mut self, width: u32, height: u32, scale: f32) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Valid presenter handle.
            let st = unsafe {
                unbezel_ios_metal_presenter_resize(
                    self.ptr.as_ptr(),
                    width,
                    height,
                    scale,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(st, &err_buf, "failed to resize CAMetalLayer"));
            }
            Ok(())
        }

        pub(super) fn upload_cursor(
            &mut self,
            rgba: &[u8],
            width: u32,
            height: u32,
        ) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Valid RGBA buffer of `width * height * 4` bytes.
            let st = unsafe {
                unbezel_ios_metal_presenter_upload_cursor(
                    self.ptr.as_ptr(),
                    rgba.as_ptr(),
                    width,
                    height,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "failed to upload iOS cursor bitmap",
                ));
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub(super) fn present_hybrid(
            &mut self,
            pb: &IosCvPixelBufferHandle,
            lossless_rgba: Option<&[u8]>,
            dirty_rects: &[DirtyRect],
            mask: Option<(&[u8], u32, u32, u32)>,
            cas_sharpness: f32,
            vp_uniforms: &RawIosViewportUniforms,
        ) -> HwResult<GpuComposeTiming> {
            let raw_rects: Vec<RawIosRect> = dirty_rects
                .iter()
                .map(|r| RawIosRect {
                    x: r.x,
                    y: r.y,
                    width: r.width,
                    height: r.height,
                })
                .collect();
            let (l_ptr, l_len) = lossless_rgba.map_or((ptr::null(), 0), |s| (s.as_ptr(), s.len()));
            let (m_ptr, m_cols, m_rows, t_size) =
                mask.map_or((ptr::null(), 0, 0, 0), |(m, c, r, t)| (m.as_ptr(), c, r, t));
            let (r_ptr, r_cnt) = if raw_rects.is_empty() {
                (ptr::null(), 0u32)
            } else {
                (
                    raw_rects.as_ptr(),
                    raw_rects.len().min(u32::MAX as usize) as u32,
                )
            };
            let mut out = RawIosComposeOut::default();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: All pointers are valid for the duration of the synchronous call.
            let st = unsafe {
                unbezel_ios_metal_presenter_present_hybrid(
                    self.ptr.as_ptr(),
                    pb.as_ptr(),
                    l_ptr,
                    l_len,
                    r_ptr,
                    r_cnt,
                    m_ptr,
                    m_cols,
                    m_rows,
                    t_size,
                    cas_sharpness,
                    vp_uniforms,
                    &raw mut out,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "iOS Metal hybrid presentation failed",
                ));
            }
            Ok(GpuComposeTiming {
                bind_latency_us: out.bind_latency_us,
                gpu_compose_us: out.gpu_compose_us,
                readback_us: 0,
                total_us: out.total_us,
                width: out.width,
                height: out.height,
                surface_id: out.iosurface_id,
                zero_copy: out.zero_copy != 0,
                cas_applied: out.cas_applied != 0,
                hybrid_mask_applied: out.hybrid_mask_applied != 0,
                sharp_tiles: out.sharp_tiles,
                video_tiles: out.video_tiles,
            })
        }

        pub(super) fn present_rgba_dirty(
            &mut self,
            rgba: &[u8],
            width: u32,
            height: u32,
            dirty_rects: &[DirtyRect],
            vp_uniforms: &RawIosViewportUniforms,
        ) -> HwResult<GpuComposeTiming> {
            let raw_rects: Vec<RawIosRect> = dirty_rects
                .iter()
                .map(|r| RawIosRect {
                    x: r.x,
                    y: r.y,
                    width: r.width,
                    height: r.height,
                })
                .collect();
            let (r_ptr, r_cnt) = if raw_rects.is_empty() {
                (ptr::null(), 0u32)
            } else {
                (
                    raw_rects.as_ptr(),
                    raw_rects.len().min(u32::MAX as usize) as u32,
                )
            };
            let mut out = RawIosComposeOut::default();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Valid slices and presenter pointer.
            let st = unsafe {
                unbezel_ios_metal_presenter_present_rgba_dirty(
                    self.ptr.as_ptr(),
                    rgba.as_ptr(),
                    rgba.len(),
                    width,
                    height,
                    r_ptr,
                    r_cnt,
                    vp_uniforms,
                    &raw mut out,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "iOS Metal RGBA dirty presentation failed",
                ));
            }
            Ok(GpuComposeTiming {
                bind_latency_us: 0,
                gpu_compose_us: out.gpu_compose_us,
                readback_us: 0,
                total_us: out.total_us,
                width: out.width,
                height: out.height,
                surface_id: 0,
                zero_copy: false,
                cas_applied: false,
                hybrid_mask_applied: false,
                sharp_tiles: 0,
                video_tiles: 0,
            })
        }

        pub(super) fn re_present(&mut self, vp_uniforms: &RawIosViewportUniforms) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Valid presenter handle and uniform pointer for synchronous call.
            let st = unsafe {
                unbezel_ios_metal_presenter_re_present(
                    self.ptr.as_ptr(),
                    vp_uniforms,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st == UNBEZEL_IOS_OK || st == UNBEZEL_IOS_NO_FRAME {
                return Ok(());
            }
            Err(map_status(
                st,
                &err_buf,
                "iOS Metal cached frame re-presentation failed",
            ))
        }

        pub(super) fn read_last_bgra_into(&mut self, dst: &mut [u8]) -> HwResult<(u32, u32)> {
            let mut w = 0u32;
            let mut h = 0u32;
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Valid output buffer and presenter handle.
            let st = unsafe {
                unbezel_ios_metal_presenter_read_last_bgra(
                    self.ptr.as_ptr(),
                    dst.as_mut_ptr(),
                    dst.len(),
                    &raw mut w,
                    &raw mut h,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if st != UNBEZEL_IOS_OK {
                return Err(map_status(
                    st,
                    &err_buf,
                    "iOS Metal last-frame BGRA readback failed",
                ));
            }
            Ok((w, h))
        }

        pub(super) fn detach_sync(&mut self) {
            // SAFETY: Synchronously drains in-flight command buffers and detaches CAMetalLayer.
            unsafe { unbezel_ios_metal_presenter_detach_sync(self.ptr.as_ptr()) };
        }
    }

    pub(super) struct IosDisplayLinkHandle {
        ptr: NonNull<OpaqueIosDisplayLink>,
    }

    // SAFETY: Internal state uses C11 atomics; teardown dispatches invalidation cleanly to main queue.
    unsafe impl Send for IosDisplayLinkHandle {}
    // SAFETY: `next_vblank` reads exclusively through atomic loads.
    unsafe impl Sync for IosDisplayLinkHandle {}

    impl Drop for IosDisplayLinkHandle {
        fn drop(&mut self) {
            // SAFETY: Owned display-link handle.
            unsafe { unbezel_ios_display_link_destroy(self.ptr.as_ptr()) };
        }
    }

    impl IosDisplayLinkHandle {
        pub(super) fn create() -> HwResult<Self> {
            let mut raw: *mut OpaqueIosDisplayLink = ptr::null_mut();
            // SAFETY: Valid out pointer.
            let st = unsafe { unbezel_ios_display_link_create(&raw mut raw) };
            if st != UNBEZEL_IOS_OK {
                return Err(HwError::Unsupported(format!(
                    "iOS CADisplayLink unavailable (status={st})"
                )));
            }
            let ptr = NonNull::new(raw)
                .ok_or_else(|| HwError::Unsupported("CADisplayLink returned null".to_owned()))?;
            Ok(Self { ptr })
        }

        pub(super) fn next_vblank_delta_and_period_us(&self) -> (bool, u64, u64) {
            let mut delta_us = 0u64;
            let mut period_us = 16_667u64;
            // SAFETY: Valid display-link handle.
            let live = unsafe {
                unbezel_ios_display_link_next_vblank(
                    self.ptr.as_ptr(),
                    &raw mut delta_us,
                    &raw mut period_us,
                )
            };
            (live != 0, delta_us, period_us)
        }
    }

    pub(super) struct IosAudioOutHandle {
        ptr: NonNull<c_void>,
    }

    // SAFETY: Shared `apple_audio.m` uses lock-free SPSC atomics.
    unsafe impl Send for IosAudioOutHandle {}
    // SAFETY: Atomic mute/stop controls are thread-safe.
    unsafe impl Sync for IosAudioOutHandle {}

    impl Drop for IosAudioOutHandle {
        fn drop(&mut self) {
            // SAFETY: Disposes owned `AudioQueue`.
            unsafe { unbezel_mac_audio_out_destroy(self.ptr.as_ptr()) };
        }
    }

    impl IosAudioOutHandle {
        pub(super) fn create() -> HwResult<Self> {
            let mut raw: *mut c_void = ptr::null_mut();
            // SAFETY: Valid out pointer.
            let st = unsafe { unbezel_mac_audio_out_create(&raw mut raw) };
            if st != 0 {
                return Err(HwError::Backend {
                    code: st,
                    message: format!("iOS AudioQueueNewOutput/Start failed (status={st})"),
                });
            }
            let ptr = NonNull::new(raw).ok_or_else(|| HwError::Backend {
                code: -1,
                message: "iOS AudioQueue returned null handle".to_owned(),
            })?;
            Ok(Self { ptr })
        }

        pub(super) fn write(&self, pcm: &[i16]) {
            if pcm.is_empty() {
                return;
            }
            // SAFETY: Valid PCM slice and live AudioQueue handle.
            unsafe { unbezel_mac_audio_out_write(self.ptr.as_ptr(), pcm.as_ptr(), pcm.len()) };
        }

        pub(super) fn set_muted(&self, muted: bool) {
            // SAFETY: Live AudioQueue handle.
            unsafe { unbezel_mac_audio_out_set_muted(self.ptr.as_ptr(), u8::from(muted)) };
        }
    }
}

/// Zero-copy iOS `CVPixelBuffer` (`IOSurface`-backed on device) implementing [`FrameSurface`].
#[derive(Clone)]
pub struct IosSurface {
    handle: ffi::IosCvPixelBufferHandle,
}

impl fmt::Debug for IosSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IosSurface")
            .field("width", &self.handle.width())
            .field("height", &self.handle.height())
            .field("pixel_format", &self.handle.pixel_format())
            .field("iosurface_id", &self.handle.iosurface_id())
            .finish_non_exhaustive()
    }
}

impl IosSurface {
    fn from_handle(handle: ffi::IosCvPixelBufferHandle) -> Self {
        Self { handle }
    }

    /// Raw `CoreVideo` `FourCC` pixel format code (`420v`, `x420`, `444v`, `x444`, `BGRA`, etc.).
    pub fn cv_pixel_format_fourcc(&self) -> u32 {
        self.handle.cv_fourcc()
    }
}

impl FrameSurface for IosSurface {
    fn width(&self) -> u32 {
        self.handle.width()
    }

    fn height(&self) -> u32 {
        self.handle.height()
    }

    fn pixel_format(&self) -> PixelFormat {
        self.handle.pixel_format()
    }

    fn native_handle(&self) -> NativeSurfaceHandle {
        NativeSurfaceHandle::Ios {
            iosurface_id: self.handle.iosurface_id(),
            has_cv_pixel_buffer: true,
        }
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
        self.handle.read_bgra_into(dst)
    }

    fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
        self.handle.read_rgba_into(dst)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Real iOS hardware low-latency video decoder (`VTDecompressionSession`) supporting H.264,
/// HEVC Main, HEVC Main10 (`P010`), and HEVC Main444 (`4:4:4`).
pub struct IosVideoToolboxDecoder {
    config: DecodeConfig,
    handle: ffi::IosVtDecoderHandle,
    configured_ps: Option<ParameterSets>,
    pending_frame_id: Option<u64>,
    pending_slice_count: u8,
    pending_slices: Vec<Option<Vec<u8>>>,
    received_slice_count: u8,
}

impl fmt::Debug for IosVideoToolboxDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IosVideoToolboxDecoder")
            .field("config", &self.config)
            .field("is_hardware", &self.handle.is_hardware())
            .field("configured", &self.configured_ps.is_some())
            .finish_non_exhaustive()
    }
}

impl IosVideoToolboxDecoder {
    /// Creates an iOS `VideoToolbox` hardware decoder session.
    pub fn new(config: DecodeConfig) -> HwResult<Self> {
        config.validate()?;
        if config.codec == VideoCodec::Av1 {
            return Err(HwError::Unsupported(
                "iOS VideoToolbox decoder supports HEVC and H.264".to_owned(),
            ));
        }
        let handle = ffi::IosVtDecoderHandle::create(
            config.codec,
            config.output_format,
            config.low_latency,
            config.chroma_format,
            config.bit_depth,
            config.hdr,
        )?;
        Ok(Self {
            config,
            handle,
            configured_ps: None,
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
}

impl HardwareVideoDecoder for IosVideoToolboxDecoder {
    fn config(&self) -> &DecodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        self.handle.is_hardware()
    }

    fn decode_slice(&mut self, slice: &EncodedSlice) -> HwResult<Option<DecodedFrame>> {
        if slice.codec != self.config.codec {
            return Err(HwError::InvalidInput(format!(
                "slice codec {:?} does not match decoder codec {:?}",
                slice.codec, self.config.codec
            )));
        }

        let (param_sets, avcc_payload) = match slice.format {
            BitstreamFormat::AnnexB => {
                let parsed = parse_annex_b_to_avcc(self.config.codec, &slice.payload)?;
                let ps = parsed
                    .parameter_sets
                    .or_else(|| slice.parameter_sets.clone());
                (ps, parsed.avcc_payload)
            }
            BitstreamFormat::Avcc => (slice.parameter_sets.clone(), slice.payload.clone()),
        };

        if let Some(ps) = param_sets
            && self.configured_ps.as_ref() != Some(&ps)
        {
            self.handle.configure(self.config.codec, &ps)?;
            self.configured_ps = Some(ps);
        }

        if self.configured_ps.is_none() {
            return Err(HwError::Codec(
                "cannot decode frame before receiving parameter sets (VPS/SPS/PPS)".to_owned(),
            ));
        }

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
            *slot = Some(avcc_payload);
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
            avcc_payload
        };

        if decode_au.is_empty() {
            return Ok(None);
        }

        let Some((pb, decode_latency_us)) = self.handle.decode(&decode_au, slice.capture_ts_us)?
        else {
            return Ok(None);
        };

        let width = pb.width();
        let height = pb.height();
        let pixel_format = pb.pixel_format();
        let surface = Arc::new(IosSurface::from_handle(pb));

        Ok(Some(DecodedFrame {
            frame_id: slice.frame_id,
            capture_ts_us: slice.capture_ts_us,
            decode_done_ts_us: monotonic_now_us(),
            decode_latency_us,
            width,
            height,
            pixel_format,
            surface,
        }))
    }

    fn flush(&mut self) -> HwResult<Vec<DecodedFrame>> {
        self.reset_pending_slices();
        self.handle.flush();
        Ok(Vec::new())
    }
}

/// iOS `CAMetalLayer` zero-copy single-pass Hybrid + CAS + Zoom/Pan + 2.2x Loupe + 120 Hz Hardware
/// Cursor presenter implementing [`MobileSurfacePresenter`].
pub struct IosMetalPresenter {
    handle: ffi::IosMetalPresenterHandle,
    attached: bool,
    drawable_w: u32,
    drawable_h: u32,
    scale: f32,
    last_src_w: u32,
    last_src_h: u32,
    transform: ViewportTransform,
    cursor: CursorUploadCache,
    scratch_rgba: Vec<u8>,
}

impl fmt::Debug for IosMetalPresenter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IosMetalPresenter")
            .field("attached", &self.attached)
            .field("drawable_w", &self.drawable_w)
            .field("drawable_h", &self.drawable_h)
            .field("scale", &self.scale)
            .field("transform", &self.transform)
            .finish_non_exhaustive()
    }
}

impl IosMetalPresenter {
    /// Creates a detached iOS Metal presenter. Call [`MobileSurfacePresenter::attach_surface`] with
    /// a `CAMetalLayer` handle before presenting frames.
    pub fn new() -> HwResult<Self> {
        Ok(Self {
            handle: ffi::IosMetalPresenterHandle::create()?,
            attached: false,
            drawable_w: 0,
            drawable_h: 0,
            scale: 1.0,
            last_src_w: 0,
            last_src_h: 0,
            transform: ViewportTransform::default(),
            cursor: CursorUploadCache::new(),
            scratch_rgba: Vec::new(),
        })
    }

    fn build_viewport_uniforms(&self, src_w: u32, src_h: u32) -> ffi::RawIosViewportUniforms {
        let proj = self.transform.compute_projection(
            src_w,
            src_h,
            self.drawable_w.max(1),
            self.drawable_h.max(1),
        );
        let (cx, cy) = self.cursor.position();
        let (hx, hy) = self.cursor.hotspot();
        let (cw, ch) = self.cursor.dimensions();
        ffi::RawIosViewportUniforms {
            u_scale: proj.u_scale,
            v_scale: proj.v_scale,
            u_offset: proj.u_offset,
            v_offset: proj.v_offset,
            src_width: src_w.max(1) as f32,
            src_height: src_h.max(1) as f32,
            dst_width: self.drawable_w.max(1) as f32,
            dst_height: self.drawable_h.max(1) as f32,
            magnifier_active: u32::from(self.transform.magnifier_active),
            magnifier_x: self.transform.magnifier_x,
            magnifier_y: self.transform.magnifier_y,
            magnifier_zoom: self.transform.magnifier_zoom,
            cursor_visible: u32::from(self.cursor.visible()),
            cursor_x: cx,
            cursor_y: cy,
            cursor_hotspot_x: hx as f32,
            cursor_hotspot_y: hy as f32,
            cursor_w: cw as f32,
            cursor_h: ch as f32,
            _pad0: 0,
            backdrop_r: 0x0F as f32 / 255.0,
            backdrop_g: 0x13 as f32 / 255.0,
            backdrop_b: 0x1C as f32 / 255.0,
            _pad1: 0.0,
        }
    }

    fn re_present_cached_frame(&mut self) {
        if !self.attached || self.last_src_w == 0 || self.last_src_h == 0 {
            return;
        }
        let uniforms = self.build_viewport_uniforms(self.last_src_w, self.last_src_h);
        let _ = self.handle.re_present(&uniforms);
    }
}

impl MobileSurfacePresenter for IosMetalPresenter {
    fn backend_name(&self) -> &'static str {
        "iOS CAMetalLayer + Metal"
    }

    fn attach_surface(
        &mut self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> HwResult<()> {
        let MobileNativeSurface::IosMetalLayer { layer_ptr } = surface else {
            return Err(HwError::Unsupported(
                "IosMetalPresenter requires MobileNativeSurface::IosMetalLayer".to_owned(),
            ));
        };
        if layer_ptr == 0 || width == 0 || height == 0 {
            return Err(HwError::InvalidInput(
                "attach_surface requires non-null CAMetalLayer and non-zero size".to_owned(),
            ));
        }
        let safe_scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        self.handle.attach(layer_ptr, width, height, safe_scale)?;
        self.drawable_w = width;
        self.drawable_h = height;
        self.scale = safe_scale;
        self.attached = true;
        Ok(())
    }

    fn resize(&mut self, width: u32, height: u32, scale: f32) -> HwResult<()> {
        if width == 0 || height == 0 {
            return Err(HwError::InvalidInput(
                "resize dimensions must be non-zero".to_owned(),
            ));
        }
        let safe_scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            self.scale
        };
        self.handle.resize(width, height, safe_scale)?;
        self.drawable_w = width;
        self.drawable_h = height;
        self.scale = safe_scale;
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
        let uploaded = match self.cursor.update(&cursor) {
            CursorUploadAction::UploadTexture {
                width,
                height,
                rgba,
                ..
            } => {
                let _ = self.handle.upload_cursor(&rgba, width, height);
                true
            }
            CursorUploadAction::PositionOnly => false,
        };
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
                "IosMetalPresenter is detached; GPU submit blocked".to_owned(),
            ));
        }
        let w = video_surface.width();
        let h = video_surface.height();
        let reallocated = self.last_src_w != w || self.last_src_h != h;
        let plan = plan_dirty_rect_upload(w, h, dirty_rects, reallocated);
        let rects_slice: &[DirtyRect] = match &plan {
            DirtyUploadPlan::FullFrame => &[],
            DirtyUploadPlan::SubRects(v) => v.as_slice(),
        };
        let uniforms = self.build_viewport_uniforms(w, h);
        let sharpness = sanitize_cas_sharpness(cas_sharpness);

        let result = if let Some(ios_surf) = video_surface.as_any().downcast_ref::<IosSurface>() {
            let (lossless, mask) = match overlay {
                Some(ov) => {
                    let _ = ov.validate_and_count(w, h)?;
                    (
                        Some(ov.lossless_rgba),
                        Some((ov.tile_mask_r8, ov.mask_cols, ov.mask_rows, ov.tile_size)),
                    )
                }
                None => (None, None),
            };
            self.handle.present_hybrid(
                &ios_surf.handle,
                lossless,
                rects_slice,
                mask,
                sharpness,
                &uniforms,
            )
        } else {
            // Fallback for CPU/synthetic surfaces.
            let needed = PixelFormat::bgra_byte_len(w, h)?;
            if self.scratch_rgba.len() != needed {
                self.scratch_rgba.resize(needed, 0);
            }
            video_surface.read_rgba_into(&mut self.scratch_rgba)?;
            self.handle
                .present_rgba_dirty(&self.scratch_rgba, w, h, rects_slice, &uniforms)
        }?;

        self.last_src_w = w;
        self.last_src_h = h;
        Ok(result)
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
                "IosMetalPresenter is detached; GPU submit blocked".to_owned(),
            ));
        }
        let reallocated = self.last_src_w != width || self.last_src_h != height;
        let plan = plan_dirty_rect_upload(width, height, dirty_rects, reallocated);
        let rects_slice: &[DirtyRect] = match &plan {
            DirtyUploadPlan::FullFrame => &[],
            DirtyUploadPlan::SubRects(v) => v.as_slice(),
        };
        let uniforms = self.build_viewport_uniforms(width, height);
        let timing = self
            .handle
            .present_rgba_dirty(rgba, width, height, rects_slice, &uniforms)?;
        self.last_src_w = width;
        self.last_src_h = height;
        Ok(timing)
    }

    fn read_last_frame_bgra_into(&mut self, dst: &mut [u8]) -> HwResult<(u32, u32)> {
        self.handle.read_last_bgra_into(dst)
    }

    fn is_attached(&self) -> bool {
        self.attached
    }

    fn detach_sync(&mut self) {
        self.attached = false;
        self.handle.detach_sync();
    }
}

/// Low-latency native iOS `AudioQueue` output sink (`48 kHz` stereo `i16`, lock-free SPSC ring
/// with 45 ms low-latency auto-trim, zero Swift boundary copy).
pub struct IosAudioRenderSink {
    handle: Option<ffi::IosAudioOutHandle>,
    muted: AtomicBool,
}

impl fmt::Debug for IosAudioRenderSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IosAudioRenderSink")
            .field("running", &self.handle.is_some())
            .field("muted", &self.muted.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for IosAudioRenderSink {
    fn default() -> Self {
        Self::new()
    }
}

impl IosAudioRenderSink {
    /// Creates an idle iOS `AudioQueue` sink (call [`AudioRenderSink::start`] before writing).
    pub const fn new() -> Self {
        Self {
            handle: None,
            muted: AtomicBool::new(false),
        }
    }
}

impl AudioRenderSink for IosAudioRenderSink {
    fn start(&mut self) -> HwResult<()> {
        if self.handle.is_some() {
            return Ok(());
        }
        let h = ffi::IosAudioOutHandle::create()?;
        if self.muted.load(Ordering::Acquire) {
            h.set_muted(true);
        }
        self.handle = Some(h);
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.handle.take();
        Ok(())
    }

    fn write_pcm(&mut self, pcm_i16: &[i16], channels: u8, sample_rate_hz: u32) -> HwResult<()> {
        if channels != 2 || sample_rate_hz != 48_000 || self.muted.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(ref h) = self.handle {
            h.write(pcm_i16);
        }
        Ok(())
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
        if let Some(ref h) = self.handle {
            h.set_muted(muted);
        }
    }
}

/// Real iOS 60/120 Hz `ProMotion` hardware `VBlank` tracker backed by `CADisplayLink`.
pub struct IosDisplayLinkVblank {
    handle: ffi::IosDisplayLinkHandle,
}

impl fmt::Debug for IosDisplayLinkVblank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IosDisplayLinkVblank")
            .finish_non_exhaustive()
    }
}

impl IosDisplayLinkVblank {
    /// Starts a live `CADisplayLink` tracking iOS `ProMotion` `VBlank`s.
    pub fn new() -> HwResult<Self> {
        Ok(Self {
            handle: ffi::IosDisplayLinkHandle::create()?,
        })
    }

    /// Predicts the next hardware `VBlank` anchored to [`monotonic_now_us`].
    pub fn predict_next_vblank_us(&self) -> VsyncSample {
        let (is_live, delta_us, period_us) = self.handle.next_vblank_delta_and_period_us();
        let clamped_period = period_us.clamp(4_167, 41_667);
        let refresh_hz =
            ((1_000_000u64 + clamped_period / 2) / clamped_period).clamp(24, 240) as u32;
        VsyncSample {
            is_live,
            next_vblank_ts_us: monotonic_now_us().saturating_add(delta_us),
            period_us: clamped_period,
            refresh_hz,
        }
    }
}

/// Verified 64x64 8-bit HEVC Main444 (`chroma_format_idc == 3`) IDR sample for runtime probing.
const STATIC_HEVC_444_PROBE_VPS: &[u8] = &[
    0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0xBE, 0x08, 0x00, 0x00,
    0x03, 0x00, 0x00, 0x1E, 0x17, 0x02, 0x40,
];
const STATIC_HEVC_444_PROBE_SPS: &[u8] = &[
    0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0xBE, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00,
    0x1E, 0x90, 0x02, 0x84, 0x08, 0x38, 0x18, 0x7C, 0x40, 0xBD, 0xC8, 0xB2, 0x29, 0x7F, 0xE5, 0xCF,
    0xE2, 0x7F, 0x44,
];
const STATIC_HEVC_444_PROBE_PPS: &[u8] = &[0x44, 0x01, 0xC0, 0x72, 0xF4, 0x53, 0x64];
const STATIC_HEVC_444_PROBE_IDR_NALU: &[u8] = &[
    0x28, 0x01, 0xAF, 0x10, 0x89, 0x10, 0xE9, 0x58, 0x34, 0x05, 0x0F, 0xE5, 0x83, 0x9A, 0x70, 0x91,
    0x77, 0xED, 0x8D, 0xC1, 0x22, 0xBB, 0x68,
];

fn probe_ios_hevc_444_decoder() -> bool {
    let mut annex_b = Vec::with_capacity(128);
    for nalu in [
        STATIC_HEVC_444_PROBE_VPS,
        STATIC_HEVC_444_PROBE_SPS,
        STATIC_HEVC_444_PROBE_PPS,
        STATIC_HEVC_444_PROBE_IDR_NALU,
    ] {
        annex_b.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        annex_b.extend_from_slice(nalu);
    }
    let ps = ParameterSets {
        vps: Some(STATIC_HEVC_444_PROBE_VPS.to_vec()),
        sps: STATIC_HEVC_444_PROBE_SPS.to_vec(),
        pps: STATIC_HEVC_444_PROBE_PPS.to_vec(),
    };
    let slice = EncodedSlice {
        frame_id: 0,
        slice_id: 0,
        slice_count: 1,
        codec: VideoCodec::Hevc,
        format: BitstreamFormat::AnnexB,
        is_keyframe: true,
        is_ltr: false,
        capture_ts_us: 0,
        encode_done_ts_us: 0,
        encode_latency_us: 0,
        payload: annex_b,
        parameter_sets: Some(ps),
    };
    let mut dec_cfg = DecodeConfig::low_latency(64, 64, VideoCodec::Hevc);
    dec_cfg.output_format = PixelFormat::Nv12;
    dec_cfg.chroma_format = ChromaFormat::Yuv444;
    dec_cfg.bit_depth = BitDepth::Bit8;
    let Ok(mut dec) = IosVideoToolboxDecoder::new(dec_cfg) else {
        return false;
    };
    dec.decode_slice(&slice)
        .ok()
        .flatten()
        .is_some_and(|decoded| {
            decoded
                .surface
                .as_any()
                .downcast_ref::<IosSurface>()
                .is_some_and(|s| {
                    matches!(
                        s.cv_pixel_format_fourcc(),
                        0x3434_3476 | 0x3434_3466 | 0x7834_3434 | 0x7866_3434 | 0x4247_5241
                    )
                })
        })
        && dec.is_hardware_accelerated()
}

/// Probes and caches real iOS hardware decode, Metal Hybrid+CAS, audio, and display capabilities.
pub fn probe_hardware_capabilities() -> HardwareCapabilities {
    static CAPS: OnceLock<HardwareCapabilities> = OnceLock::new();
    *CAPS.get_or_init(|| {
        let raw = ffi::probe_capabilities();
        let hevc_decode = raw.hevc_decode != 0;
        let hevc_444_decode = hevc_decode && probe_ios_hevc_444_decoder();
        let metal = raw.metal_available != 0;
        HardwareCapabilities {
            backend_name: "iOS VideoToolbox + Metal",
            h264_decode: raw.h264_decode != 0,
            hevc_decode,
            hevc_main10_decode: raw.hevc_main10_decode != 0,
            hevc_444_decode,
            h264_encode: false,
            hevc_encode: false,
            hevc_444_encode: false,
            low_latency_audio: true,
            gpu_hybrid_cas: metal,
            hardware_cursor_overlay: metal,
            max_decode_width: if raw.h264_decode != 0 || hevc_decode {
                4096
            } else {
                0
            },
            max_decode_height: if raw.h264_decode != 0 || hevc_decode {
                2160
            } else {
                0
            },
            display_refresh_hz: raw.display_refresh_hz.clamp(24, 240),
        }
    })
}

/// Probes whether iOS has hardware video decoding for `codec`.
pub fn has_hardware_video_decoder(codec: VideoCodec) -> bool {
    let caps = probe_hardware_capabilities();
    match codec {
        VideoCodec::H264 => caps.h264_decode,
        VideoCodec::Hevc => caps.hevc_decode,
        VideoCodec::Av1 => false,
    }
}

/// Probes whether iOS supports hardware HEVC 4:4:4 decoding.
pub fn has_hardware_hevc_444_decoder() -> bool {
    probe_hardware_capabilities().hevc_444_decode
}

/// Returns the iOS primary display nominal refresh rate in Hz (`60` or `120` on `ProMotion`).
pub fn display_refresh_hz() -> u32 {
    ffi::display_refresh_hz().clamp(24, 240)
}
