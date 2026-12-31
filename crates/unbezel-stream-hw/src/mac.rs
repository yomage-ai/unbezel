//! Real macOS hardware capture (`ScreenCaptureKit`), encode (`VTCompressionSession`),
//! decode (`VTDecompressionSession`), and zero-copy `CVPixelBuffer` / `IOSurface` backend.
//!
//! All `unsafe` FFI calls and raw handle ownership are strictly encapsulated inside the private
//! `ffi` submodule; every public type and method in this module is 100% safe Rust.

use std::any::Any;
use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use raw_window_handle::{RawWindowHandle, WindowHandle};

use crate::error::{HwError, HwResult};
use crate::nalu::{avcc_to_annex_b, parse_annex_b_to_avcc};
use crate::traits::{
    AudioRenderSink, CursorCaptureSource, HardwareVideoDecoder, HardwareVideoEncoder,
    VideoCaptureSource,
};
use crate::types::{
    BitDepth, BitstreamFormat, CaptureConfig, CapturedFrame, ChromaFormat, CursorCaptureConfig,
    CursorSnapshot, DecodeConfig, DecodedFrame, DirtyRect, EncodeConfig, EncodedSlice,
    FrameSurface, GpuComposeTiming, GpuPresentTiming, NativeSurfaceHandle, ParameterSets,
    PixelFormat, VideoCodec, monotonic_now_us,
};

#[allow(unsafe_code)]
mod ffi {
    use core::ffi::{c_char, c_void};
    use core::ptr::{self, NonNull};
    use core::slice;

    use crate::error::{HwError, HwResult};
    use crate::types::{
        BitDepth, ChromaFormat, DirtyRect, GpuComposeTiming, GpuPresentTiming, ParameterSets,
        PixelFormat, VideoCodec,
    };

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {}

    const K_CV_RETURN_SUCCESS: i32 = 0;
    const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    const K_CV_PIXEL_FORMAT_TYPE_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferLockBaseAddress(pb: *mut OpaqueCvPixelBuffer, lock_flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(pb: *mut OpaqueCvPixelBuffer, unlock_flags: u64) -> i32;
        fn CVPixelBufferGetPixelFormatType(pb: *mut OpaqueCvPixelBuffer) -> u32;
        fn CVPixelBufferGetWidth(pb: *mut OpaqueCvPixelBuffer) -> usize;
        fn CVPixelBufferGetHeight(pb: *mut OpaqueCvPixelBuffer) -> usize;
        fn CVPixelBufferGetBaseAddress(pb: *mut OpaqueCvPixelBuffer) -> *mut c_void;
        fn CVPixelBufferGetBytesPerRow(pb: *mut OpaqueCvPixelBuffer) -> usize;
    }

    /// RAII guard balancing `CVPixelBufferLockBaseAddress(..., kCVPixelBufferLock_ReadOnly)`.
    struct CvPixelBufferReadLockGuard(*mut OpaqueCvPixelBuffer);

    impl Drop for CvPixelBufferReadLockGuard {
        fn drop(&mut self) {
            // SAFETY: Balances the read-only lock acquired on this retained `CVPixelBufferRef`.
            unsafe {
                let _ = CVPixelBufferUnlockBaseAddress(self.0, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
            }
        }
    }

    pub(super) const UNBEZEL_VT_OK: i32 = 0;
    const UNBEZEL_VT_UNAVAILABLE: i32 = 1;
    const UNBEZEL_VT_PERMISSION_DENIED: i32 = 2;
    const UNBEZEL_VT_TIMEOUT: i32 = 3;
    const UNBEZEL_VT_INVALID_ARG: i32 = 4;
    const UNBEZEL_VT_CODEC_ERROR: i32 = 6;
    pub(super) const UNBEZEL_VT_NO_FRAME: i32 = 7;

    const UNBEZEL_CODEC_HEVC: u32 = 0;
    const UNBEZEL_CODEC_H264: u32 = 1;
    const UNBEZEL_CODEC_AV1: u32 = 2;

    const UNBEZEL_PIXFMT_BGRA8: u32 = 0;
    const UNBEZEL_PIXFMT_NV12: u32 = 1;
    const UNBEZEL_PIXFMT_P010: u32 = 2;

    const UNBEZEL_CHROMA_420: u32 = 0;
    const UNBEZEL_CHROMA_444: u32 = 1;

    const UNBEZEL_BITDEPTH_8: u32 = 8;
    const UNBEZEL_BITDEPTH_10: u32 = 10;

    const UNBEZEL_SCK_MAX_DIRTY_RECTS: usize = 64;

    #[repr(C)]
    pub(super) struct OpaqueCvPixelBuffer {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueVtEncoder {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueVtDecoder {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueMetalPresenter {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueMacVideoLayerHost {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct OpaqueDisplayLinkVblank {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RawVtRect {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    }

    #[repr(C)]
    struct RawEncodedPacket {
        avcc_data: *mut u8,
        avcc_len: usize,
        nal_length_size: u8,
        is_keyframe: u8,
        frame_dropped: u8,
        has_ltr_token: u8,
        _pad: u32,
        ltr_token: i64,
        encode_latency_us: u64,
        vps: *mut u8,
        vps_len: usize,
        sps: *mut u8,
        sps_len: usize,
        pps: *mut u8,
        pps_len: usize,
    }

    impl Default for RawEncodedPacket {
        fn default() -> Self {
            Self {
                avcc_data: ptr::null_mut(),
                avcc_len: 0,
                nal_length_size: 4,
                is_keyframe: 0,
                frame_dropped: 0,
                has_ltr_token: 0,
                _pad: 0,
                ltr_token: 0,
                encode_latency_us: 0,
                vps: ptr::null_mut(),
                vps_len: 0,
                sps: ptr::null_mut(),
                sps_len: 0,
                pps: ptr::null_mut(),
                pps_len: 0,
            }
        }
    }

    #[repr(C)]
    #[derive(Default)]
    struct RawMetalPresentOut {
        bind_latency_us: u64,
        width: u32,
        height: u32,
        pixfmt: u32,
        iosurface_id: u32,
        plane0_width: u32,
        plane0_height: u32,
        plane1_width: u32,
        plane1_height: u32,
        plane0_mtl_format: u32,
        plane1_mtl_format: u32,
        plane_count: u8,
        zero_copy: u8,
        _pad0: u16,
        _pad1: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct RawMetalComposeOut {
        bind_latency_us: u64,
        gpu_compose_us: u64,
        readback_us: u64,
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

    /// RAII guard guaranteeing heap buffers allocated in `mac_vt.m` are freed exactly once.
    struct EncodedPacketGuard(RawEncodedPacket);

    impl Drop for EncodedPacketGuard {
        fn drop(&mut self) {
            // SAFETY: Each non-null pointer was allocated by `malloc` in `mac_vt.m` and
            // ownership was transferred to this guard.
            unsafe {
                if !self.0.avcc_data.is_null() {
                    unbezel_vt_free(self.0.avcc_data.cast::<c_void>());
                }
                if !self.0.vps.is_null() {
                    unbezel_vt_free(self.0.vps.cast::<c_void>());
                }
                if !self.0.sps.is_null() {
                    unbezel_vt_free(self.0.sps.cast::<c_void>());
                }
                if !self.0.pps.is_null() {
                    unbezel_vt_free(self.0.pps.cast::<c_void>());
                }
            }
        }
    }

    #[repr(C)]
    struct RawSckFrameOut {
        pixel_buffer: *mut OpaqueCvPixelBuffer,
        capture_ts_us: u64,
        width: u32,
        height: u32,
        dirty_rect_count: u32,
        dirty_rects: [RawVtRect; UNBEZEL_SCK_MAX_DIRTY_RECTS],
    }

    impl Default for RawSckFrameOut {
        fn default() -> Self {
            Self {
                pixel_buffer: ptr::null_mut(),
                capture_ts_us: 0,
                width: 0,
                height: 0,
                dirty_rect_count: 0,
                dirty_rects: [RawVtRect::default(); UNBEZEL_SCK_MAX_DIRTY_RECTS],
            }
        }
    }

    unsafe extern "C" {
        fn unbezel_vt_free(ptr: *mut c_void);

        fn unbezel_vt_pixel_buffer_create_bgra(
            width: u32,
            height: u32,
            bgra: *const u8,
            bgra_len: usize,
            out_pb: *mut *mut OpaqueCvPixelBuffer,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_pixel_buffer_create_nv12_from_bgra(
            width: u32,
            height: u32,
            bgra: *const u8,
            bgra_len: usize,
            out_pb: *mut *mut OpaqueCvPixelBuffer,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_pixel_buffer_create_p010_from_bgra(
            width: u32,
            height: u32,
            bgra: *const u8,
            bgra_len: usize,
            hdr: u8,
            out_pb: *mut *mut OpaqueCvPixelBuffer,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_pixel_buffer_create_yuv444_from_bgra(
            width: u32,
            height: u32,
            bgra: *const u8,
            bgra_len: usize,
            bit_depth: u32,
            hdr: u8,
            out_pb: *mut *mut OpaqueCvPixelBuffer,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_pixel_buffer_retain(pb: *mut OpaqueCvPixelBuffer)
        -> *mut OpaqueCvPixelBuffer;
        fn unbezel_vt_pixel_buffer_release(pb: *mut OpaqueCvPixelBuffer);
        fn unbezel_vt_pixel_buffer_info(
            pb: *mut OpaqueCvPixelBuffer,
            out_width: *mut u32,
            out_height: *mut u32,
            out_pixfmt: *mut u32,
            out_iosurface_id: *mut u32,
        ) -> i32;
        fn unbezel_vt_pixel_buffer_cv_fourcc(pb: *mut OpaqueCvPixelBuffer) -> u32;
        fn unbezel_vt_pixel_buffer_read_bgra(
            pb: *mut OpaqueCvPixelBuffer,
            dst: *mut u8,
            dst_len: usize,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_pixel_buffer_read_rgba(
            pb: *mut OpaqueCvPixelBuffer,
            dst: *mut u8,
            dst_len: usize,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;

        fn unbezel_vt_encoder_create(
            codec_id: u32,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
            low_latency: u8,
            max_keyframe_interval: u32,
            chroma_format: u32,
            bit_depth: u32,
            hdr: u8,
            slice_count: u8,
            enable_ltr: u8,
            out_enc: *mut *mut OpaqueVtEncoder,
            out_is_hardware: *mut u8,
            out_ltr_enabled: *mut u8,
            out_actual_chroma: *mut u32,
            out_actual_bit_depth: *mut u32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_encoder_set_bitrate(
            enc: *mut OpaqueVtEncoder,
            bitrate_bps: u32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_encoder_data_rate_limits_applied(enc: *const OpaqueVtEncoder) -> u8;
        fn unbezel_vt_encoder_encode(
            enc: *mut OpaqueVtEncoder,
            pixel_buffer: *mut OpaqueCvPixelBuffer,
            frame_index: u64,
            force_keyframe: u8,
            force_ltr_refresh: u8,
            has_ack_ltr_token: u8,
            ack_ltr_token: i64,
            out_pkt: *mut RawEncodedPacket,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_encoder_flush(enc: *mut OpaqueVtEncoder);
        fn unbezel_vt_encoder_destroy(enc: *mut OpaqueVtEncoder);

        fn unbezel_vt_decoder_create(
            codec_id: u32,
            output_pixfmt: u32,
            low_latency: u8,
            chroma_format: u32,
            bit_depth: u32,
            hdr: u8,
            out_dec: *mut *mut OpaqueVtDecoder,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_decoder_configure_hevc(
            dec: *mut OpaqueVtDecoder,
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
        fn unbezel_vt_decoder_configure_h264(
            dec: *mut OpaqueVtDecoder,
            sps: *const u8,
            sps_len: usize,
            pps: *const u8,
            pps_len: usize,
            out_is_hardware: *mut u8,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_decoder_decode(
            dec: *mut OpaqueVtDecoder,
            avcc_data: *const u8,
            avcc_len: usize,
            pts_us: u64,
            out_pb: *mut *mut OpaqueCvPixelBuffer,
            out_decode_latency_us: *mut u64,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_decoder_flush(dec: *mut OpaqueVtDecoder);
        fn unbezel_vt_decoder_destroy(dec: *mut OpaqueVtDecoder);

        fn unbezel_sck_has_permission() -> u8;
        fn unbezel_sck_stream_start(
            display_index: u32,
            req_width: u32,
            req_height: u32,
            fps: u32,
            pixfmt: u32,
            show_cursor: u8,
            capture_audio: u8,
            queue_depth: u32,
            out_handle: *mut *mut c_void,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_sck_stream_drain_audio(
            handle: *mut c_void,
            out_pcm: *mut i16,
            max_samples: usize,
        ) -> usize;
        fn unbezel_mac_audio_out_create(out_handle: *mut *mut c_void) -> i32;
        fn unbezel_mac_audio_out_write(handle: *mut c_void, pcm: *const i16, sample_count: usize);
        fn unbezel_mac_audio_out_set_muted(handle: *mut c_void, muted: u8);
        fn unbezel_mac_audio_out_destroy(handle: *mut c_void);
        fn unbezel_mac_cursor_capture(
            last_shape_id: u64,
            out_meta: *mut RawMacCursorOut,
            out_bgra_buf: *mut u8,
            out_bgra_cap: usize,
        ) -> u8;
        fn unbezel_vt_monotonic_now_us() -> u64;
        fn unbezel_sck_stream_next_frame(
            handle: *mut c_void,
            timeout_ms: u32,
            out_frame: *mut RawSckFrameOut,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_sck_stream_stop_and_destroy(handle: *mut c_void);

        fn unbezel_metal_presenter_create(
            out_presenter: *mut *mut OpaqueMetalPresenter,
            device_name_buf: *mut c_char,
            device_name_buf_len: usize,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_metal_presenter_present(
            presenter: *mut OpaqueMetalPresenter,
            pb: *mut OpaqueCvPixelBuffer,
            out_info: *mut RawMetalPresentOut,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn unbezel_metal_presenter_compose_hybrid_cas(
            presenter: *mut OpaqueMetalPresenter,
            pb: *mut OpaqueCvPixelBuffer,
            lossless_rgba: *const u8,
            lossless_rgba_len: usize,
            tile_mask_r8: *const u8,
            mask_cols: u32,
            mask_rows: u32,
            tile_size: u32,
            cas_sharpness: f32,
            dst_rgba: *mut u8,
            dst_rgba_len: usize,
            out_info: *mut RawMetalComposeOut,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn unbezel_metal_presenter_compose_to_surface(
            presenter: *mut OpaqueMetalPresenter,
            pb: *mut OpaqueCvPixelBuffer,
            lossless_rgba: *const u8,
            lossless_rgba_len: usize,
            tile_mask_r8: *const u8,
            mask_cols: u32,
            mask_rows: u32,
            tile_size: u32,
            cas_sharpness: f32,
            expected_ring_gen: u64,
            busy_mask: u32,
            out_surface_pb: *mut *mut OpaqueCvPixelBuffer,
            out_ring_gen: *mut u64,
            out_slot_index: *mut u32,
            out_info: *mut RawMetalComposeOut,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn unbezel_metal_presenter_upload_bgra_to_surface(
            presenter: *mut OpaqueMetalPresenter,
            bgra: *const u8,
            bgra_len: usize,
            width: u32,
            height: u32,
            expected_ring_gen: u64,
            busy_mask: u32,
            out_surface_pb: *mut *mut OpaqueCvPixelBuffer,
            out_ring_gen: *mut u64,
            out_slot_index: *mut u32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        #[cfg(test)]
        fn unbezel_iosurface_id_is_in_use(surface_id: u32) -> u8;
        #[cfg(test)]
        fn unbezel_iosurface_id_inc_use_count(surface_id: u32);
        #[cfg(test)]
        fn unbezel_iosurface_id_dec_use_count(surface_id: u32);
        fn unbezel_metal_presenter_flush(presenter: *mut OpaqueMetalPresenter);
        fn unbezel_metal_presenter_destroy(presenter: *mut OpaqueMetalPresenter);

        fn unbezel_macos_video_layer_create(
            out_host: *mut *mut OpaqueMacVideoLayerHost,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn unbezel_macos_video_layer_sync(
            host: *mut OpaqueMacVideoLayerHost,
            raw_ns_view: *mut c_void,
            stage_x: f64,
            stage_y: f64,
            stage_w: f64,
            stage_h: f64,
            vid_x: f64,
            vid_y: f64,
            vid_w: f64,
            vid_h: f64,
            backing_scale: f64,
            pb: *mut OpaqueCvPixelBuffer,
            backdrop_rgb: u32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_macos_video_layer_hide(host: *mut OpaqueMacVideoLayerHost);
        fn unbezel_macos_video_layer_destroy(host: *mut OpaqueMacVideoLayerHost);

        fn unbezel_macos_main_display_refresh_hz() -> u32;
        fn unbezel_macos_display_link_create(
            out_dl: *mut *mut OpaqueDisplayLinkVblank,
        ) -> i32;
        fn unbezel_macos_display_link_next_vblank(
            dl: *mut OpaqueDisplayLinkVblank,
            out_delta_us: *mut u64,
            out_period_us: *mut u64,
        ) -> u8;
        fn unbezel_macos_display_link_destroy(dl: *mut OpaqueDisplayLinkVblank);
    }

    fn chroma_to_id(chroma: ChromaFormat) -> u32 {
        match chroma {
            ChromaFormat::Yuv420 => UNBEZEL_CHROMA_420,
            ChromaFormat::Yuv444 => UNBEZEL_CHROMA_444,
        }
    }

    fn id_to_chroma(id: u32) -> ChromaFormat {
        match id {
            UNBEZEL_CHROMA_444 => ChromaFormat::Yuv444,
            _ => ChromaFormat::Yuv420,
        }
    }

    fn bit_depth_to_id(bit_depth: BitDepth) -> u32 {
        match bit_depth {
            BitDepth::Bit8 => UNBEZEL_BITDEPTH_8,
            BitDepth::Bit10 => UNBEZEL_BITDEPTH_10,
        }
    }

    fn id_to_bit_depth(id: u32) -> BitDepth {
        match id {
            UNBEZEL_BITDEPTH_10 => BitDepth::Bit10,
            _ => BitDepth::Bit8,
        }
    }

    fn codec_to_id(codec: VideoCodec) -> u32 {
        match codec {
            VideoCodec::Hevc => UNBEZEL_CODEC_HEVC,
            VideoCodec::H264 => UNBEZEL_CODEC_H264,
            VideoCodec::Av1 => UNBEZEL_CODEC_AV1,
        }
    }

    fn pixfmt_to_id(fmt: PixelFormat) -> u32 {
        match fmt {
            PixelFormat::Bgra8 => UNBEZEL_PIXFMT_BGRA8,
            PixelFormat::Nv12 => UNBEZEL_PIXFMT_NV12,
            PixelFormat::P010 => UNBEZEL_PIXFMT_P010,
        }
    }

    fn id_to_pixfmt(id: u32) -> PixelFormat {
        match id {
            UNBEZEL_PIXFMT_NV12 => PixelFormat::Nv12,
            UNBEZEL_PIXFMT_P010 => PixelFormat::P010,
            _ => PixelFormat::Bgra8,
        }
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
            UNBEZEL_VT_PERMISSION_DENIED => HwError::PermissionDenied(msg),
            UNBEZEL_VT_UNAVAILABLE => HwError::Unsupported(msg),
            UNBEZEL_VT_TIMEOUT => HwError::Timeout(msg),
            UNBEZEL_VT_INVALID_ARG => HwError::InvalidInput(msg),
            UNBEZEL_VT_CODEC_ERROR => HwError::Codec(msg),
            _ => HwError::Backend {
                code: status,
                message: msg,
            },
        }
    }

    fn copy_opt_slice(ptr: *mut u8, len: usize) -> Option<Vec<u8>> {
        if ptr.is_null() || len == 0 {
            return None;
        }
        // SAFETY: `mac_vt.m` returned a valid non-null `malloc` buffer of `len` bytes, still
        // owned by `EncodedPacketGuard` during this copy.
        let bytes = unsafe { slice::from_raw_parts(ptr, len) };
        Some(bytes.to_vec())
    }

    /// Safe reference-counted owner of a macOS `CVPixelBufferRef` (`IOSurface`-backed).
    pub(super) struct CvPixelBufferHandle {
        ptr: NonNull<OpaqueCvPixelBuffer>,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        iosurface_id: u32,
    }

    // SAFETY: CoreVideo `CVPixelBufferRef` reference counting (`CVPixelBufferRetain` /
    // `CVPixelBufferRelease`) is thread-safe, and our wrapper only exposes read-only locks
    // and immutable metadata after construction.
    unsafe impl Send for CvPixelBufferHandle {}
    // SAFETY: Same invariant — immutable surface with thread-safe retain/release and read locks.
    unsafe impl Sync for CvPixelBufferHandle {}

    impl Clone for CvPixelBufferHandle {
        fn clone(&self) -> Self {
            // SAFETY: `self.ptr` is a live retained `CVPixelBufferRef`.
            let retained = unsafe { unbezel_vt_pixel_buffer_retain(self.ptr.as_ptr()) };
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

    impl Drop for CvPixelBufferHandle {
        fn drop(&mut self) {
            // SAFETY: Releases the exact +1 retain owned by this handle.
            unsafe { unbezel_vt_pixel_buffer_release(self.ptr.as_ptr()) };
        }
    }

    impl CvPixelBufferHandle {
        pub(super) fn from_bgra(width: u32, height: u32, bgra: &[u8]) -> HwResult<Self> {
            let mut raw_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `bgra` is valid for `bgra.len()` bytes; `raw_pb` receives an owned +1
            // `CVPixelBufferRef` on success.
            let status = unsafe {
                unbezel_vt_pixel_buffer_create_bgra(
                    width,
                    height,
                    bgra.as_ptr(),
                    bgra.len(),
                    &raw mut raw_pb,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to create IOSurface CVPixelBuffer",
                ));
            }
            Self::from_owned_raw(raw_pb)
        }

        pub(super) fn from_bgra_as_nv12(width: u32, height: u32, bgra: &[u8]) -> HwResult<Self> {
            let mut raw_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `bgra` is valid for `bgra.len()` bytes; `raw_pb` receives an owned +1
            // NV12 `IOSurface`-backed `CVPixelBufferRef` on success.
            let status = unsafe {
                unbezel_vt_pixel_buffer_create_nv12_from_bgra(
                    width,
                    height,
                    bgra.as_ptr(),
                    bgra.len(),
                    &raw mut raw_pb,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to create NV12 IOSurface CVPixelBuffer",
                ));
            }
            Self::from_owned_raw(raw_pb)
        }

        pub(super) fn from_bgra_as_p010(
            width: u32,
            height: u32,
            bgra: &[u8],
            hdr: bool,
        ) -> HwResult<Self> {
            let mut raw_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `bgra` is valid for `bgra.len()` bytes; `raw_pb` receives an owned +1
            // P010 (`x420`) `IOSurface`-backed `CVPixelBufferRef` on success.
            let status = unsafe {
                unbezel_vt_pixel_buffer_create_p010_from_bgra(
                    width,
                    height,
                    bgra.as_ptr(),
                    bgra.len(),
                    u8::from(hdr),
                    &raw mut raw_pb,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to create P010 IOSurface CVPixelBuffer",
                ));
            }
            Self::from_owned_raw(raw_pb)
        }

        pub(super) fn from_bgra_as_yuv444(
            width: u32,
            height: u32,
            bgra: &[u8],
            bit_depth: BitDepth,
            hdr: bool,
        ) -> HwResult<Self> {
            let mut raw_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `bgra` is valid for `bgra.len()` bytes; `raw_pb` receives an owned +1
            // YUV444 (`444v` or `x444`) `IOSurface`-backed `CVPixelBufferRef` on success.
            let status = unsafe {
                unbezel_vt_pixel_buffer_create_yuv444_from_bgra(
                    width,
                    height,
                    bgra.as_ptr(),
                    bgra.len(),
                    bit_depth_to_id(bit_depth),
                    u8::from(hdr),
                    &raw mut raw_pb,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to create YUV444 IOSurface CVPixelBuffer",
                ));
            }
            Self::from_owned_raw(raw_pb)
        }

        fn from_owned_raw(raw_pb: *mut OpaqueCvPixelBuffer) -> HwResult<Self> {
            let Some(ptr) = NonNull::new(raw_pb) else {
                return Err(HwError::Surface("received null CVPixelBuffer".to_owned()));
            };
            let mut width = 0u32;
            let mut height = 0u32;
            let mut pixfmt_id = 0u32;
            let mut iosurface_id = 0u32;
            // SAFETY: `ptr` is a live `CVPixelBufferRef`; all output pointers are valid.
            let info_st = unsafe {
                unbezel_vt_pixel_buffer_info(
                    ptr.as_ptr(),
                    &raw mut width,
                    &raw mut height,
                    &raw mut pixfmt_id,
                    &raw mut iosurface_id,
                )
            };
            if info_st != UNBEZEL_VT_OK {
                // SAFETY: Release owned +1 ref before returning error.
                unsafe { unbezel_vt_pixel_buffer_release(ptr.as_ptr()) };
                return Err(HwError::Surface(
                    "failed to query CVPixelBuffer metadata".to_owned(),
                ));
            }
            Ok(Self {
                ptr,
                width,
                height,
                pixel_format: id_to_pixfmt(pixfmt_id),
                iosurface_id,
            })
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

        pub(super) const fn as_raw(&self) -> *mut OpaqueCvPixelBuffer {
            self.ptr.as_ptr()
        }

        pub(super) fn cv_fourcc(&self) -> u32 {
            // SAFETY: `self.ptr` is a live retained `CVPixelBufferRef`.
            unsafe { unbezel_vt_pixel_buffer_cv_fourcc(self.ptr.as_ptr()) }
        }

        pub(super) fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `self.ptr` is live and `dst` is writable for `dst.len()` bytes; the C shim
            // locks with `kCVPixelBufferLock_ReadOnly` and always unlocks before returning.
            let status = unsafe {
                unbezel_vt_pixel_buffer_read_bgra(
                    self.ptr.as_ptr(),
                    dst.as_mut_ptr(),
                    dst.len(),
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to read BGRA pixels from CVPixelBuffer",
                ));
            }
            Ok(())
        }

        pub(super) fn read_bgra_rects_into(
            &self,
            dst: &mut [u8],
            rects: &[DirtyRect],
        ) -> HwResult<()> {
            let expected = PixelFormat::bgra_byte_len(self.width, self.height)?;
            if dst.len() < expected {
                return Err(HwError::InvalidInput(format!(
                    "destination buffer too small: need {expected}, got {}",
                    dst.len()
                )));
            }
            if rects.is_empty() {
                return Ok(());
            }

            let mut non_empty = false;
            let mut dirty_area = 0u64;
            for rect in rects {
                if let Some(clamped) = rect.clamp_to(self.width, self.height) {
                    non_empty = true;
                    dirty_area = dirty_area.saturating_add(clamped.area());
                }
            }
            if !non_empty {
                return Ok(());
            }

            let frame_area = u64::from(self.width) * u64::from(self.height);
            // SAFETY: `self.ptr` is a live retained `CVPixelBufferRef`.
            let cv_fmt = unsafe { CVPixelBufferGetPixelFormatType(self.ptr.as_ptr()) };
            if self.pixel_format != PixelFormat::Bgra8
                || cv_fmt != K_CV_PIXEL_FORMAT_TYPE_32BGRA
                || dirty_area.saturating_mul(4) >= frame_area.saturating_mul(3)
            {
                return self.read_bgra_into(&mut dst[..expected]);
            }

            let pb = self.ptr.as_ptr();
            // SAFETY: `pb` is live and retained; read-only lock is unconditionally released by `_lock`.
            let lock_ret =
                unsafe { CVPixelBufferLockBaseAddress(pb, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
            if lock_ret != K_CV_RETURN_SUCCESS {
                return Err(HwError::Backend {
                    code: lock_ret,
                    message: format!("CVPixelBufferLockBaseAddress failed (CVReturn={lock_ret})"),
                });
            }
            let _lock = CvPixelBufferReadLockGuard(pb);

            // SAFETY: Base address, width, height, and row stride are valid while read-locked.
            let (cv_w, cv_h, src_stride, base_ptr) = unsafe {
                (
                    CVPixelBufferGetWidth(pb),
                    CVPixelBufferGetHeight(pb),
                    CVPixelBufferGetBytesPerRow(pb),
                    CVPixelBufferGetBaseAddress(pb),
                )
            };
            let width_px = self.width as usize;
            let height_px = self.height as usize;
            let dst_stride = width_px * 4;
            if base_ptr.is_null()
                || cv_w != width_px
                || cv_h != height_px
                || src_stride < dst_stride
            {
                return Err(HwError::Surface(
                    "invalid locked BGRA CVPixelBuffer base address, dimensions, or stride"
                        .to_owned(),
                ));
            }
            let src_len = height_px.checked_mul(src_stride).ok_or_else(|| {
                HwError::Surface("locked CVPixelBuffer byte length overflow".to_owned())
            })?;
            // SAFETY: Locked BGRA pixel buffer exposes `height_px * src_stride` readable bytes.
            let src_bytes = unsafe { slice::from_raw_parts(base_ptr.cast::<u8>(), src_len) };

            for rect in rects {
                let Some(clamped) = rect.clamp_to(self.width, self.height) else {
                    continue;
                };
                let x_bytes = (clamped.x as usize) * 4;
                let row_bytes = (clamped.width as usize) * 4;
                let y_start = clamped.y as usize;
                let y_end = y_start + (clamped.height as usize);
                for y in y_start..y_end {
                    let src_off = y * src_stride + x_bytes;
                    let dst_off = y * dst_stride + x_bytes;
                    dst[dst_off..dst_off + row_bytes]
                        .copy_from_slice(&src_bytes[src_off..src_off + row_bytes]);
                }
            }
            Ok(())
        }

        pub(super) fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `self.ptr` is live and `dst` is writable for `dst.len()` bytes; the C shim
            // locks with `kCVPixelBufferLock_ReadOnly`, writes RGBA8 in one pass, and always unlocks.
            let status = unsafe {
                unbezel_vt_pixel_buffer_read_rgba(
                    self.ptr.as_ptr(),
                    dst.as_mut_ptr(),
                    dst.len(),
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to read RGBA pixels from CVPixelBuffer",
                ));
            }
            Ok(())
        }
    }

    pub(super) struct EncodedRawFrame {
        pub(super) avcc_data: Vec<u8>,
        pub(super) nal_length_size: u8,
        pub(super) is_keyframe: bool,
        pub(super) frame_dropped: bool,
        pub(super) ltr_token: Option<i64>,
        pub(super) encode_latency_us: u64,
        pub(super) parameter_sets: Option<ParameterSets>,
    }

    pub(super) struct VtEncoderHandle {
        ptr: NonNull<OpaqueVtEncoder>,
        is_hardware: bool,
        ltr_enabled: bool,
        actual_chroma: ChromaFormat,
        actual_bit_depth: BitDepth,
    }

    // SAFETY: `VtEncoderHandle` has unique ownership and all mutating operations require `&mut self`,
    // so only one thread invokes VideoToolbox session operations at a time.
    unsafe impl Send for VtEncoderHandle {}

    impl Drop for VtEncoderHandle {
        fn drop(&mut self) {
            // SAFETY: Flushes, invalidates, and releases the `VTCompressionSession` before freeing.
            unsafe { unbezel_vt_encoder_destroy(self.ptr.as_ptr()) };
        }
    }

    impl VtEncoderHandle {
        #[allow(clippy::too_many_arguments)]
        pub(super) fn create(
            codec: VideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
            low_latency: bool,
            max_keyframe_interval: u32,
            chroma_format: ChromaFormat,
            bit_depth: BitDepth,
            hdr: bool,
            slice_count: u8,
            enable_ltr: bool,
        ) -> HwResult<Self> {
            let mut raw: *mut OpaqueVtEncoder = ptr::null_mut();
            let mut is_hw = 0u8;
            let mut ltr_enabled = 0u8;
            let mut actual_chroma = UNBEZEL_CHROMA_420;
            let mut actual_bit_depth = UNBEZEL_BITDEPTH_8;
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Output pointers and `err_buf` are valid for the synchronous FFI call.
            let status = unsafe {
                unbezel_vt_encoder_create(
                    codec_to_id(codec),
                    width,
                    height,
                    fps,
                    bitrate_bps,
                    u8::from(low_latency),
                    max_keyframe_interval,
                    chroma_to_id(chroma_format),
                    bit_depth_to_id(bit_depth),
                    u8::from(hdr),
                    slice_count,
                    u8::from(enable_ltr),
                    &raw mut raw,
                    &raw mut is_hw,
                    &raw mut ltr_enabled,
                    &raw mut actual_chroma,
                    &raw mut actual_bit_depth,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to create VideoToolbox encoder",
                ));
            }
            let ptr = NonNull::new(raw)
                .ok_or_else(|| HwError::Codec("encoder_create returned null handle".to_owned()))?;
            Ok(Self {
                ptr,
                is_hardware: is_hw != 0,
                ltr_enabled: ltr_enabled != 0,
                actual_chroma: id_to_chroma(actual_chroma),
                actual_bit_depth: id_to_bit_depth(actual_bit_depth),
            })
        }

        pub(super) const fn is_hardware(&self) -> bool {
            self.is_hardware
        }

        pub(super) const fn is_ltr_enabled(&self) -> bool {
            self.ltr_enabled
        }

        pub(super) const fn actual_chroma(&self) -> ChromaFormat {
            self.actual_chroma
        }

        pub(super) const fn actual_bit_depth(&self) -> BitDepth {
            self.actual_bit_depth
        }

        pub(super) fn data_rate_limits_applied(&self) -> bool {
            // SAFETY: `self.ptr` is live and read-only.
            unsafe { unbezel_vt_encoder_data_rate_limits_applied(self.ptr.as_ptr()) != 0 }
        }

        pub(super) fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `self.ptr` is uniquely owned and live for the duration of the call.
            let status = unsafe {
                unbezel_vt_encoder_set_bitrate(
                    self.ptr.as_ptr(),
                    bitrate_bps,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to update VideoToolbox encoder bitrate",
                ));
            }
            Ok(())
        }

        pub(super) fn encode(
            &mut self,
            codec: VideoCodec,
            pb: &CvPixelBufferHandle,
            frame_index: u64,
            force_keyframe: bool,
            force_ltr_refresh: bool,
            ack_ltr_token: Option<i64>,
        ) -> HwResult<EncodedRawFrame> {
            let mut raw_pkt = RawEncodedPacket::default();
            let mut err_buf = [0 as c_char; 512];
            let (has_ack, ack_val) = match ack_ltr_token {
                Some(tok) => (1u8, tok),
                None => (0u8, 0i64),
            };
            // SAFETY: `self.ptr` and `pb` are live; `raw_pkt` receives owned heap pointers
            // wrapped immediately in `EncodedPacketGuard` so they are freed on every exit path.
            let status = unsafe {
                unbezel_vt_encoder_encode(
                    self.ptr.as_ptr(),
                    pb.as_raw(),
                    frame_index,
                    u8::from(force_keyframe),
                    u8::from(force_ltr_refresh),
                    has_ack,
                    ack_val,
                    &raw mut raw_pkt,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            let guard = EncodedPacketGuard(raw_pkt);
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "VideoToolbox hardware encode failed",
                ));
            }

            let avcc_data = copy_opt_slice(guard.0.avcc_data, guard.0.avcc_len).unwrap_or_default();
            let vps = copy_opt_slice(guard.0.vps, guard.0.vps_len);
            let sps = copy_opt_slice(guard.0.sps, guard.0.sps_len);
            let pps = copy_opt_slice(guard.0.pps, guard.0.pps_len);

            let parameter_sets = match codec {
                VideoCodec::Hevc => match (vps, sps, pps) {
                    (Some(v), Some(s), Some(p)) => Some(ParameterSets {
                        vps: Some(v),
                        sps: s,
                        pps: p,
                    }),
                    _ => None,
                },
                VideoCodec::H264 => match (sps, pps) {
                    (Some(s), Some(p)) => Some(ParameterSets {
                        vps: None,
                        sps: s,
                        pps: p,
                    }),
                    _ => None,
                },
                VideoCodec::Av1 => None,
            };

            Ok(EncodedRawFrame {
                avcc_data,
                nal_length_size: guard.0.nal_length_size,
                is_keyframe: guard.0.is_keyframe != 0,
                frame_dropped: guard.0.frame_dropped != 0,
                ltr_token: (guard.0.has_ltr_token != 0).then_some(guard.0.ltr_token),
                encode_latency_us: guard.0.encode_latency_us,
                parameter_sets,
            })
        }

        pub(super) fn flush(&mut self) {
            // SAFETY: `self.ptr` is uniquely owned and live.
            unsafe { unbezel_vt_encoder_flush(self.ptr.as_ptr()) };
        }
    }

    pub(super) struct VtDecoderHandle {
        ptr: NonNull<OpaqueVtDecoder>,
        is_hardware: bool,
    }

    // SAFETY: Unique ownership with `&mut self` synchronization on all mutating calls.
    unsafe impl Send for VtDecoderHandle {}

    impl Drop for VtDecoderHandle {
        fn drop(&mut self) {
            // SAFETY: Waits for async frames, invalidates, and releases session before freeing.
            unsafe { unbezel_vt_decoder_destroy(self.ptr.as_ptr()) };
        }
    }

    impl VtDecoderHandle {
        pub(super) fn create(
            codec: VideoCodec,
            output_format: PixelFormat,
            low_latency: bool,
            chroma_format: ChromaFormat,
            bit_depth: BitDepth,
            hdr: bool,
        ) -> HwResult<Self> {
            let mut raw: *mut OpaqueVtDecoder = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Output pointers are valid for this synchronous FFI call.
            let status = unsafe {
                unbezel_vt_decoder_create(
                    codec_to_id(codec),
                    pixfmt_to_id(output_format),
                    u8::from(low_latency),
                    chroma_to_id(chroma_format),
                    bit_depth_to_id(bit_depth),
                    u8::from(hdr),
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to create VideoToolbox decoder",
                ));
            }
            let ptr = NonNull::new(raw)
                .ok_or_else(|| HwError::Codec("decoder_create returned null handle".to_owned()))?;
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
            let status = match codec {
                VideoCodec::Hevc => {
                    let vps = ps.vps.as_deref().ok_or_else(|| {
                        HwError::InvalidInput("HEVC parameter sets missing VPS".to_owned())
                    })?;
                    // SAFETY: All parameter set byte slices remain valid during synchronous call.
                    unsafe {
                        unbezel_vt_decoder_configure_hevc(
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
                    // SAFETY: SPS and PPS slices remain valid during synchronous call.
                    unsafe {
                        unbezel_vt_decoder_configure_h264(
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
                        "VideoToolbox decoder wrapper supports HEVC and H.264".to_owned(),
                    ));
                }
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to configure VideoToolbox decoder format description",
                ));
            }
            self.is_hardware = is_hw != 0;
            Ok(())
        }

        pub(super) fn decode(
            &mut self,
            avcc_data: &[u8],
            pts_us: u64,
        ) -> HwResult<Option<(CvPixelBufferHandle, u64)>> {
            let mut raw_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut decode_latency_us = 0u64;
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `self.ptr` is live, `avcc_data` is readable for `avcc_data.len()` bytes,
            // and `raw_pb` receives an owned +1 `CVPixelBufferRef` on `UNBEZEL_VT_OK`.
            let status = unsafe {
                unbezel_vt_decoder_decode(
                    self.ptr.as_ptr(),
                    avcc_data.as_ptr(),
                    avcc_data.len(),
                    pts_us,
                    &raw mut raw_pb,
                    &raw mut decode_latency_us,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status == UNBEZEL_VT_NO_FRAME {
                return Ok(None);
            }
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "VideoToolbox hardware decode failed",
                ));
            }
            let pb = CvPixelBufferHandle::from_owned_raw(raw_pb)?;
            Ok(Some((pb, decode_latency_us)))
        }

        pub(super) fn flush(&mut self) {
            // SAFETY: `self.ptr` is uniquely owned and live.
            unsafe { unbezel_vt_decoder_flush(self.ptr.as_ptr()) };
        }
    }

    pub(super) fn sck_has_permission() -> bool {
        // SAFETY: `CGPreflightScreenCaptureAccess` is a read-only OS permission query.
        unsafe { unbezel_sck_has_permission() != 0 }
    }

    pub(super) struct SckRawFrame {
        pub(super) pixel_buffer: CvPixelBufferHandle,
        pub(super) capture_ts_us: u64,
        pub(super) width: u32,
        pub(super) height: u32,
        pub(super) dirty_rects: Vec<DirtyRect>,
    }

    pub(super) struct SckStreamHandle {
        ptr: NonNull<c_void>,
    }

    // SAFETY: The ObjC `UnbezelSckCaptureHandle` uses internal mutex synchronization across the
    // SCK callback queue and Rust consumer thread, and Rust holds unique ownership.
    unsafe impl Send for SckStreamHandle {}

    impl Drop for SckStreamHandle {
        fn drop(&mut self) {
            // SAFETY: Stops the stream, drains retained buffers, and balances `CFBridgingRetain`.
            unsafe { unbezel_sck_stream_stop_and_destroy(self.ptr.as_ptr()) };
        }
    }

    #[repr(C)]
    #[derive(Default)]
    pub(super) struct RawMacCursorOut {
        pub(super) global_x: f64,
        pub(super) global_y: f64,
        pub(super) visible: u8,
        pub(super) has_pixels: u8,
        pub(super) width: u16,
        pub(super) height: u16,
        pub(super) hotspot_x: u16,
        pub(super) hotspot_y: u16,
        pub(super) shape_id: u64,
    }

    pub(super) struct MacAudioOutHandle {
        ptr: NonNull<c_void>,
    }

    // SAFETY: Underlying C struct synchronizes ring buffer access via pthread_mutex and atomics.
    unsafe impl Send for MacAudioOutHandle {}
    // SAFETY: `set_muted` uses an atomic bool; `write` locks its internal mutex.
    unsafe impl Sync for MacAudioOutHandle {}

    impl Drop for MacAudioOutHandle {
        fn drop(&mut self) {
            // SAFETY: Synchronously stops and disposes the AudioQueue handle.
            unsafe { unbezel_mac_audio_out_destroy(self.ptr.as_ptr()) };
        }
    }

    impl MacAudioOutHandle {
        pub(super) fn create() -> HwResult<Self> {
            let mut raw: *mut c_void = ptr::null_mut();
            // SAFETY: Writes an owned handle pointer on status == 0.
            let st = unsafe { unbezel_mac_audio_out_create(&raw mut raw) };
            if st != 0 {
                return Err(HwError::Backend {
                    code: st,
                    message: format!("macOS AudioQueue output init failed (OSStatus {st})"),
                });
            }
            let ptr = NonNull::new(raw).ok_or_else(|| HwError::Backend {
                code: -1,
                message: "macOS AudioQueue output returned null handle".to_owned(),
            })?;
            Ok(Self { ptr })
        }

        pub(super) fn write(&self, pcm: &[i16]) {
            if pcm.is_empty() {
                return;
            }
            // SAFETY: `self.ptr` is live and `pcm` is valid for `pcm.len()` elements.
            unsafe { unbezel_mac_audio_out_write(self.ptr.as_ptr(), pcm.as_ptr(), pcm.len()) };
        }

        pub(super) fn set_muted(&self, muted: bool) {
            // SAFETY: `self.ptr` is live; updates atomic mute flag.
            unsafe { unbezel_mac_audio_out_set_muted(self.ptr.as_ptr(), u8::from(muted)) };
        }
    }

    pub(super) fn capture_mac_cursor(
        last_shape_id: u64,
        scratch: &mut [u8],
    ) -> Option<(RawMacCursorOut, usize)> {
        let mut meta = RawMacCursorOut::default();
        // SAFETY: `meta` and `scratch` are valid for the duration of the FFI call.
        let ok = unsafe {
            unbezel_mac_cursor_capture(
                last_shape_id,
                &raw mut meta,
                scratch.as_mut_ptr(),
                scratch.len(),
            )
        };
        if ok == 0 {
            return None;
        }
        let byte_len = if meta.has_pixels != 0 {
            usize::from(meta.width) * usize::from(meta.height) * 4
        } else {
            0
        };
        Some((meta, byte_len.min(scratch.len())))
    }

    impl SckStreamHandle {
        #[allow(clippy::too_many_arguments)]
        pub(super) fn start(
            display_index: u32,
            req_width: u32,
            req_height: u32,
            fps: u32,
            pixel_format: PixelFormat,
            show_cursor: bool,
            capture_audio: bool,
            queue_depth: u32,
        ) -> HwResult<Self> {
            let mut raw: *mut c_void = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Output pointers and `err_buf` are valid for the synchronous FFI start call.
            let status = unsafe {
                unbezel_sck_stream_start(
                    display_index,
                    req_width,
                    req_height,
                    fps,
                    pixfmt_to_id(pixel_format),
                    u8::from(show_cursor),
                    u8::from(capture_audio),
                    queue_depth,
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to start ScreenCaptureKit stream",
                ));
            }
            let ptr = NonNull::new(raw).ok_or_else(|| {
                HwError::Capture("sck_stream_start returned null handle".to_owned())
            })?;
            Ok(Self { ptr })
        }

        pub(super) fn drain_audio(&mut self, out_pcm: &mut Vec<i16>) -> usize {
            let mut tmp = [0i16; 3_840];
            // SAFETY: `self.ptr` is live and `tmp` has capacity 3840 i16 samples.
            let n = unsafe {
                unbezel_sck_stream_drain_audio(self.ptr.as_ptr(), tmp.as_mut_ptr(), tmp.len())
            };
            if n > 0 {
                out_pcm.extend_from_slice(&tmp[..n]);
            }
            n
        }

        pub(super) fn next_frame(&mut self, timeout_ms: u32) -> HwResult<SckRawFrame> {
            let mut raw = RawSckFrameOut::default();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `self.ptr` is live; `raw.pixel_buffer` receives an owned +1 retain on OK.
            let status = unsafe {
                unbezel_sck_stream_next_frame(
                    self.ptr.as_ptr(),
                    timeout_ms,
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to receive ScreenCaptureKit frame",
                ));
            }
            let pixel_buffer = CvPixelBufferHandle::from_owned_raw(raw.pixel_buffer)?;
            let count = usize::try_from(raw.dirty_rect_count)
                .unwrap_or(0)
                .min(UNBEZEL_SCK_MAX_DIRTY_RECTS);
            let mut dirty_rects = Vec::with_capacity(count);
            for rect in &raw.dirty_rects[..count] {
                dirty_rects.push(DirtyRect::new(rect.x, rect.y, rect.width, rect.height));
            }
            // Re-anchor SCK's `CLOCK_UPTIME_RAW` timestamp into the process-local
            // `monotonic_now_us()` clock domain used by `UspSender` (`SettleRefine`,
            // `HybridFrameView`, and `SendTimestampTracker`).
            // SAFETY: Pure read-only monotonic clock query with no pointers or side effects.
            let sck_now_us = unsafe { unbezel_vt_monotonic_now_us() };
            let capture_ts_us = super::sck_uptime_ts_to_monotonic_us(
                raw.capture_ts_us,
                sck_now_us,
                crate::monotonic_now_us(),
            );
            Ok(SckRawFrame {
                pixel_buffer,
                capture_ts_us,
                width: raw.width,
                height: raw.height,
                dirty_rects,
            })
        }
    }

    pub(super) struct MetalPresenterHandle {
        ptr: NonNull<OpaqueMetalPresenter>,
        device_name: String,
    }

    // SAFETY: `UnbezelMetalPresenter` protects all texture-cache operations and retained plane
    // handles with an internal `pthread_mutex_t`, and Metal device/texture-cache APIs are safe
    // to call from any thread while serialized.
    unsafe impl Send for MetalPresenterHandle {}
    // SAFETY: Same internal mutex serialization invariant across shared `&self` calls.
    unsafe impl Sync for MetalPresenterHandle {}

    impl Drop for MetalPresenterHandle {
        fn drop(&mut self) {
            // SAFETY: Releases active CVMetalTexture planes, flushes and releases the
            // CVMetalTextureCache, releases the retained MTLDevice, and frees the struct.
            unsafe { unbezel_metal_presenter_destroy(self.ptr.as_ptr()) };
        }
    }

    impl MetalPresenterHandle {
        pub(super) fn create() -> HwResult<Self> {
            let mut raw: *mut OpaqueMetalPresenter = ptr::null_mut();
            let mut dev_buf = [0 as c_char; 128];
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: All output buffers are valid for the synchronous FFI call.
            let status = unsafe {
                unbezel_metal_presenter_create(
                    &raw mut raw,
                    dev_buf.as_mut_ptr(),
                    dev_buf.len(),
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to initialize Metal surface presenter",
                ));
            }
            let ptr = NonNull::new(raw).ok_or_else(|| {
                HwError::Surface("metal_presenter_create returned null handle".to_owned())
            })?;
            Ok(Self {
                ptr,
                device_name: c_buf_to_string(&dev_buf),
            })
        }

        pub(super) fn device_name(&self) -> &str {
            &self.device_name
        }

        pub(super) fn present(&self, pb: &CvPixelBufferHandle) -> HwResult<GpuPresentTiming> {
            let mut raw = RawMetalPresentOut::default();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `self.ptr` and `pb` are live; `unbezel_metal_presenter_present` locks its
            // internal mutex and validates `pb`'s backing `IOSurface`.
            let status = unsafe {
                unbezel_metal_presenter_present(
                    self.ptr.as_ptr(),
                    pb.as_raw(),
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to bind IOSurface CVPixelBuffer into Metal texture cache",
                ));
            }
            Ok(GpuPresentTiming {
                bind_latency_us: raw.bind_latency_us,
                plane_count: raw.plane_count,
                width: raw.width,
                height: raw.height,
                pixel_format: id_to_pixfmt(raw.pixfmt),
                surface_id: raw.iosurface_id,
                zero_copy: raw.zero_copy != 0,
                plane0_width: raw.plane0_width,
                plane0_height: raw.plane0_height,
                plane1_width: raw.plane1_width,
                plane1_height: raw.plane1_height,
                plane0_mtl_pixel_format: raw.plane0_mtl_format,
                plane1_mtl_pixel_format: raw.plane1_mtl_format,
            })
        }

        pub(super) fn compose_hybrid_cas(
            &self,
            pb: &CvPixelBufferHandle,
            lossless_rgba: Option<&[u8]>,
            tile_mask_r8: Option<(&[u8], u32, u32, u32)>,
            cas_sharpness: f32,
            dst_rgba: Option<&mut [u8]>,
        ) -> HwResult<GpuComposeTiming> {
            let (lossless_ptr, lossless_len, mask_ptr, mask_cols, mask_rows, tile_size) = match (
                lossless_rgba,
                tile_mask_r8,
            ) {
                (Some(rgba), Some((mask, cols, rows, tsz))) => {
                    let expected_mask = (cols as usize).saturating_mul(rows as usize);
                    if cols == 0 || rows == 0 || tsz == 0 || mask.len() < expected_mask {
                        return Err(HwError::InvalidInput(format!(
                            "invalid R8UI tile mask: len={} cols={cols} rows={rows} tile_size={tsz}",
                            mask.len()
                        )));
                    }
                    (rgba.as_ptr(), rgba.len(), mask.as_ptr(), cols, rows, tsz)
                }
                (None, None) => (ptr::null(), 0, ptr::null(), 0, 0, 0),
                _ => {
                    return Err(HwError::InvalidInput(
                        "lossless_rgba and tile_mask_r8 must either both be Some or both be None"
                            .to_owned(),
                    ));
                }
            };
            let (dst_ptr, dst_len) = match dst_rgba {
                Some(buf) => (buf.as_mut_ptr(), buf.len()),
                None => (ptr::null_mut(), 0),
            };

            let mut raw = RawMetalComposeOut::default();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: All pointers and lengths are validated above and remain live for the
            // synchronous Metal compute call; `UnbezelMetalPresenter` serializes internally.
            let status = unsafe {
                unbezel_metal_presenter_compose_hybrid_cas(
                    self.ptr.as_ptr(),
                    pb.as_raw(),
                    lossless_ptr,
                    lossless_len,
                    mask_ptr,
                    mask_cols,
                    mask_rows,
                    tile_size,
                    cas_sharpness,
                    dst_ptr,
                    dst_len,
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "Metal hybrid mask + CAS GPU compose failed",
                ));
            }
            Ok(GpuComposeTiming {
                bind_latency_us: raw.bind_latency_us,
                gpu_compose_us: raw.gpu_compose_us,
                readback_us: raw.readback_us,
                total_us: raw.total_us,
                width: raw.width,
                height: raw.height,
                surface_id: raw.iosurface_id,
                zero_copy: raw.zero_copy != 0,
                cas_applied: raw.cas_applied != 0,
                hybrid_mask_applied: raw.hybrid_mask_applied != 0,
                sharp_tiles: raw.sharp_tiles,
                video_tiles: raw.video_tiles,
            })
        }

        pub(super) fn compose_to_surface(
            &self,
            pb: &CvPixelBufferHandle,
            lossless_rgba: Option<&[u8]>,
            tile_mask_r8: Option<(&[u8], u32, u32, u32)>,
            cas_sharpness: f32,
            expected_ring_gen: u64,
            busy_mask: u32,
        ) -> HwResult<(CvPixelBufferHandle, u64, u32, GpuComposeTiming)> {
            let (lossless_ptr, lossless_len, mask_ptr, mask_cols, mask_rows, tile_size) = match (
                lossless_rgba,
                tile_mask_r8,
            ) {
                (Some(rgba), Some((mask, cols, rows, tsz))) => {
                    let expected_mask = (cols as usize).saturating_mul(rows as usize);
                    if cols == 0 || rows == 0 || tsz == 0 || mask.len() < expected_mask {
                        return Err(HwError::InvalidInput(format!(
                            "invalid R8UI tile mask: len={} cols={cols} rows={rows} tile_size={tsz}",
                            mask.len()
                        )));
                    }
                    (rgba.as_ptr(), rgba.len(), mask.as_ptr(), cols, rows, tsz)
                }
                (None, None) => (ptr::null(), 0, ptr::null(), 0, 0, 0),
                _ => {
                    return Err(HwError::InvalidInput(
                        "lossless_rgba and tile_mask_r8 must either both be Some or both be None"
                            .to_owned(),
                    ));
                }
            };

            let mut out_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut out_ring_gen: u64 = 0;
            let mut out_slot_index: u32 = 0;
            let mut raw = RawMetalComposeOut::default();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: All pointers and lengths are validated above and remain live for the
            // synchronous Metal compute call; `out_pb` receives a +1 retained `CVPixelBufferRef`.
            let status = unsafe {
                unbezel_metal_presenter_compose_to_surface(
                    self.ptr.as_ptr(),
                    pb.as_raw(),
                    lossless_ptr,
                    lossless_len,
                    mask_ptr,
                    mask_cols,
                    mask_rows,
                    tile_size,
                    cas_sharpness,
                    expected_ring_gen,
                    busy_mask,
                    &raw mut out_pb,
                    &raw mut out_ring_gen,
                    &raw mut out_slot_index,
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "Metal zero-copy compose_to_surface failed",
                ));
            }
            let surface_pb = CvPixelBufferHandle::from_owned_raw(out_pb)?;
            let timing = GpuComposeTiming {
                bind_latency_us: raw.bind_latency_us,
                gpu_compose_us: raw.gpu_compose_us,
                readback_us: raw.readback_us,
                total_us: raw.total_us,
                width: raw.width,
                height: raw.height,
                surface_id: raw.iosurface_id,
                zero_copy: raw.zero_copy != 0,
                cas_applied: raw.cas_applied != 0,
                hybrid_mask_applied: raw.hybrid_mask_applied != 0,
                sharp_tiles: raw.sharp_tiles,
                video_tiles: raw.video_tiles,
            };
            Ok((surface_pb, out_ring_gen, out_slot_index, timing))
        }

        pub(super) fn upload_bgra_to_surface(
            &self,
            bgra: &[u8],
            width: u32,
            height: u32,
            expected_ring_gen: u64,
            busy_mask: u32,
        ) -> HwResult<(CvPixelBufferHandle, u64, u32)> {
            let expected = PixelFormat::bgra_byte_len(width, height)?;
            if bgra.len() < expected {
                return Err(HwError::InvalidInput(format!(
                    "expected at least {expected} BGRA bytes for {width}x{height}, got {}",
                    bgra.len()
                )));
            }
            let mut out_pb: *mut OpaqueCvPixelBuffer = ptr::null_mut();
            let mut out_ring_gen: u64 = 0;
            let mut out_slot_index: u32 = 0;
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `bgra` has at least `width * height * 4` bytes and lives for the synchronous
            // FFI call; `out_pb` receives a +1 retained `CVPixelBufferRef` backed by the ring slot.
            let status = unsafe {
                unbezel_metal_presenter_upload_bgra_to_surface(
                    self.ptr.as_ptr(),
                    bgra.as_ptr(),
                    bgra.len(),
                    width,
                    height,
                    expected_ring_gen,
                    busy_mask,
                    &raw mut out_pb,
                    &raw mut out_ring_gen,
                    &raw mut out_slot_index,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "Metal BGRA upload_to_surface failed",
                ));
            }
            let surface_pb = CvPixelBufferHandle::from_owned_raw(out_pb)?;
            Ok((surface_pb, out_ring_gen, out_slot_index))
        }

        #[cfg(test)]
        pub(super) fn iosurface_id_is_in_use(surface_id: u32) -> bool {
            // SAFETY: Safe CoreFoundation `IOSurfaceLookup` by global ID.
            unsafe { unbezel_iosurface_id_is_in_use(surface_id) != 0 }
        }

        #[cfg(test)]
        pub(super) fn iosurface_id_inc_use_count(surface_id: u32) {
            // SAFETY: Safe CoreFoundation `IOSurfaceLookup` by global ID.
            unsafe { unbezel_iosurface_id_inc_use_count(surface_id) };
        }

        #[cfg(test)]
        pub(super) fn iosurface_id_dec_use_count(surface_id: u32) {
            // SAFETY: Safe CoreFoundation `IOSurfaceLookup` by global ID.
            unsafe { unbezel_iosurface_id_dec_use_count(surface_id) };
        }

        pub(super) fn flush(&self) {
            // SAFETY: `self.ptr` is live and internally mutex-synchronized.
            unsafe { unbezel_metal_presenter_flush(self.ptr.as_ptr()) };
        }
    }

    pub(super) struct MacVideoLayerHostHandle {
        ptr: NonNull<OpaqueMacVideoLayerHost>,
    }

    impl Drop for MacVideoLayerHostHandle {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` was allocated by `unbezel_macos_video_layer_create` and is
            // freed exactly once here (detaches CALayer safely on main thread).
            unsafe { unbezel_macos_video_layer_destroy(self.ptr.as_ptr()) };
        }
    }

    impl MacVideoLayerHostHandle {
        pub(super) fn create() -> HwResult<Self> {
            let mut raw: *mut OpaqueMacVideoLayerHost = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `raw` and `err_buf` are valid out pointers on the main thread.
            let status = unsafe {
                unbezel_macos_video_layer_create(
                    &raw mut raw,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to create macOS CALayer video host",
                ));
            }
            let ptr = NonNull::new(raw).ok_or_else(|| {
                HwError::Surface("video_layer_create returned OK with null handle".to_owned())
            })?;
            Ok(Self { ptr })
        }

        #[allow(clippy::too_many_arguments)]
        pub(super) fn sync(
            &mut self,
            raw_ns_view: *mut c_void,
            stage_rect: (f64, f64, f64, f64),
            video_rect: (f64, f64, f64, f64),
            backing_scale: f64,
            pb: &CvPixelBufferHandle,
            backdrop_rgb: u32,
        ) -> HwResult<()> {
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Caller supplies a live main-thread `NSView` pointer from `RawWindowHandle::AppKit`,
            // and `pb` is a valid retained `CVPixelBufferRef`.
            let status = unsafe {
                unbezel_macos_video_layer_sync(
                    self.ptr.as_ptr(),
                    raw_ns_view,
                    stage_rect.0,
                    stage_rect.1,
                    stage_rect.2,
                    stage_rect.3,
                    video_rect.0,
                    video_rect.1,
                    video_rect.2,
                    video_rect.3,
                    backing_scale,
                    pb.as_raw(),
                    backdrop_rgb,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if status != UNBEZEL_VT_OK {
                return Err(map_status(
                    status,
                    &err_buf,
                    "failed to sync macOS CALayer video surface",
                ));
            }
            Ok(())
        }

        pub(super) fn hide(&mut self) {
            // SAFETY: `self.ptr` is live; Objective-C implementation guards main thread.
            unsafe { unbezel_macos_video_layer_hide(self.ptr.as_ptr()) };
        }
    }

    pub(super) struct MacDisplayLinkHandle {
        ptr: NonNull<OpaqueDisplayLinkVblank>,
    }

    // SAFETY: `UnbezelDisplayLinkVblank` uses atomic loads/stores for snapshot reads and stops
    // the CVDisplayLink synchronously in `Drop`.
    unsafe impl Send for MacDisplayLinkHandle {}
    // SAFETY: Snapshot reads are lock-free atomics.
    unsafe impl Sync for MacDisplayLinkHandle {}

    impl Drop for MacDisplayLinkHandle {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` was allocated by `unbezel_macos_display_link_create`.
            unsafe { unbezel_macos_display_link_destroy(self.ptr.as_ptr()) };
        }
    }

    impl MacDisplayLinkHandle {
        pub(super) fn create() -> HwResult<Self> {
            let mut raw: *mut OpaqueDisplayLinkVblank = ptr::null_mut();
            // SAFETY: Valid out-pointer.
            let status = unsafe { unbezel_macos_display_link_create(&raw mut raw) };
            if status != UNBEZEL_VT_OK {
                return Err(HwError::Unsupported(format!(
                    "CVDisplayLink unavailable (status={status})"
                )));
            }
            let ptr = NonNull::new(raw).ok_or_else(|| {
                HwError::Surface("display_link_create returned null handle".to_owned())
            })?;
            Ok(Self { ptr })
        }

        pub(super) fn next_vblank_delta_and_period_us(&self) -> (bool, u64, u64) {
            let mut delta_us = 0u64;
            let mut period_us = 16_667u64;
            // SAFETY: `self.ptr` is live and snapshot uses lock-free atomics.
            let live = unsafe {
                unbezel_macos_display_link_next_vblank(
                    self.ptr.as_ptr(),
                    &raw mut delta_us,
                    &raw mut period_us,
                )
            };
            (live != 0, delta_us, period_us.max(2_000))
        }
    }

    pub(super) fn main_display_refresh_hz() -> u32 {
        // SAFETY: Pure CoreGraphics query returning display refresh rate in Hz.
        unsafe { unbezel_macos_main_display_refresh_hz() }
    }
}

/// Exclusive lease for one Metal output ring slot; releases its busy bit when the last
/// `Arc<MetalOutSlotLease>` owner drops (lock-free, safe during panic unwind).
struct MetalOutSlotLease {
    mask: Arc<AtomicU8>,
    bit: u8,
}

impl Drop for MetalOutSlotLease {
    fn drop(&mut self) {
        self.mask.fetch_and(!self.bit, Ordering::Release);
    }
}

/// Safe zero-copy macOS GPU surface retaining an `IOSurface`-backed `CVPixelBuffer`.
///
/// Can be passed directly into [`MacVideoToolboxEncoder::encode_frame`] with zero CPU copy,
/// or bridged to Wave 2 `CAMetalLayer` / `MTLTexture` rendering via [`FrameSurface::iosurface_id`].
#[derive(Clone)]
pub struct MacSurface {
    handle: ffi::CvPixelBufferHandle,
    out_lease: Option<Arc<MetalOutSlotLease>>,
}

impl fmt::Debug for MacSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacSurface")
            .field("width", &self.handle.width())
            .field("height", &self.handle.height())
            .field("pixel_format", &self.handle.pixel_format())
            .field("iosurface_id", &self.handle.iosurface_id())
            .field("leased_output_slot", &self.out_lease.is_some())
            .finish()
    }
}

impl MacSurface {
    /// Allocates a new `IOSurface`-backed `CVPixelBuffer` initialized from packed BGRA8 pixels.
    pub fn from_bgra(width: u32, height: u32, bgra: &[u8]) -> HwResult<Self> {
        let expected = PixelFormat::bgra_byte_len(width, height)?;
        if bgra.len() < expected {
            return Err(HwError::InvalidInput(format!(
                "expected at least {expected} BGRA bytes for {width}x{height}, got {}",
                bgra.len()
            )));
        }
        let handle = ffi::CvPixelBufferHandle::from_bgra(width, height, bgra)?;
        Ok(Self {
            handle,
            out_lease: None,
        })
    }

    /// Allocates a new `IOSurface`-backed NV12 (`420v`) `CVPixelBuffer` converted from BGRA8,
    /// matching native `ScreenCaptureKit` NV12 zero-copy input to `VTCompressionSession`.
    pub fn from_bgra_as_nv12(width: u32, height: u32, bgra: &[u8]) -> HwResult<Self> {
        let expected = PixelFormat::bgra_byte_len(width, height)?;
        if bgra.len() < expected {
            return Err(HwError::InvalidInput(format!(
                "expected at least {expected} BGRA bytes for {width}x{height}, got {}",
                bgra.len()
            )));
        }
        let handle = ffi::CvPixelBufferHandle::from_bgra_as_nv12(width, height, bgra)?;
        Ok(Self {
            handle,
            out_lease: None,
        })
    }

    /// Allocates a new `IOSurface`-backed 10-bit P010 (`x420`) `CVPixelBuffer` converted from
    /// BGRA8 with BT.709 (SDR) or Rec.2020/PQ (`hdr == true`) color attachments.
    pub fn from_bgra_as_p010(width: u32, height: u32, bgra: &[u8], hdr: bool) -> HwResult<Self> {
        let expected = PixelFormat::bgra_byte_len(width, height)?;
        if bgra.len() < expected {
            return Err(HwError::InvalidInput(format!(
                "expected at least {expected} BGRA bytes for {width}x{height}, got {}",
                bgra.len()
            )));
        }
        let handle = ffi::CvPixelBufferHandle::from_bgra_as_p010(width, height, bgra, hdr)?;
        Ok(Self {
            handle,
            out_lease: None,
        })
    }

    /// Allocates a new `IOSurface`-backed YUV 4:4:4 bi-planar (`444v` for 8-bit or `x444` for
    /// 10-bit) `CVPixelBuffer` converted from BGRA8 with full-resolution chroma.
    pub fn from_bgra_as_yuv444(
        width: u32,
        height: u32,
        bgra: &[u8],
        bit_depth: BitDepth,
        hdr: bool,
    ) -> HwResult<Self> {
        let expected = PixelFormat::bgra_byte_len(width, height)?;
        if bgra.len() < expected {
            return Err(HwError::InvalidInput(format!(
                "expected at least {expected} BGRA bytes for {width}x{height}, got {}",
                bgra.len()
            )));
        }
        let handle =
            ffi::CvPixelBufferHandle::from_bgra_as_yuv444(width, height, bgra, bit_depth, hdr)?;
        Ok(Self {
            handle,
            out_lease: None,
        })
    }

    fn from_handle(handle: ffi::CvPixelBufferHandle) -> Self {
        Self {
            handle,
            out_lease: None,
        }
    }

    fn from_handle_with_lease(
        handle: ffi::CvPixelBufferHandle,
        lease: MetalOutSlotLease,
    ) -> Self {
        Self {
            handle,
            out_lease: Some(Arc::new(lease)),
        }
    }

    /// Global `IOSurfaceID` for zero-copy Metal / `CAMetalLayer` texture binding.
    pub const fn surface_id(&self) -> u32 {
        self.handle.iosurface_id()
    }

    /// Underlying `CoreVideo` `OSType` `FourCC` pixel format code (e.g. `'BGRA'`, `'420v'`,
    /// `'x420'`, `'444v'`, `'x444'`).
    pub fn cv_pixel_format_fourcc(&self) -> u32 {
        self.handle.cv_fourcc()
    }
}

impl FrameSurface for MacSurface {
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
        NativeSurfaceHandle::MacOs {
            iosurface_id: self.handle.iosurface_id(),
            has_cv_pixel_buffer: true,
        }
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
        let expected = PixelFormat::bgra_byte_len(self.width(), self.height())?;
        if dst.len() < expected {
            return Err(HwError::InvalidInput(format!(
                "destination buffer too small: need {expected}, got {}",
                dst.len()
            )));
        }
        self.handle.read_bgra_into(dst)
    }

    fn read_bgra_rects_into(&self, dst: &mut [u8], rects: &[DirtyRect]) -> HwResult<()> {
        self.handle.read_bgra_rects_into(dst, rects)
    }

    fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
        let expected = PixelFormat::bgra_byte_len(self.width(), self.height())?;
        if dst.len() < expected {
            return Err(HwError::InvalidInput(format!(
                "destination buffer too small: need {expected}, got {}",
                dst.len()
            )));
        }
        self.handle.read_rgba_into(dst)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Zero-copy macOS Metal surface presenter binding `IOSurface`-backed `CVPixelBuffer` planes
/// directly into GPU `MTLTexture`s via `CVMetalTextureCache` with zero CPU pixel copy.
pub struct MacMetalSurfacePresenter {
    handle: ffi::MetalPresenterHandle,
    presented_frames: AtomicU64,
    out_ring_leases: Mutex<(u64, Arc<AtomicU8>)>,
}

impl fmt::Debug for MacMetalSurfacePresenter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacMetalSurfacePresenter")
            .field("device_name", &self.handle.device_name())
            .field("presented_frames", &self.presented_frames())
            .finish_non_exhaustive()
    }
}

impl MacMetalSurfacePresenter {
    /// Initializes a Metal zero-copy presenter against `MTLCreateSystemDefaultDevice()` and
    /// creates a `CVMetalTextureCache` for zero-copy `IOSurface` plane binding.
    pub fn new() -> HwResult<Self> {
        let handle = ffi::MetalPresenterHandle::create()?;
        Ok(Self {
            handle,
            presented_frames: AtomicU64::new(0),
            out_ring_leases: Mutex::new((0, Arc::new(AtomicU8::new(0)))),
        })
    }

    /// Name of the active Metal GPU device (e.g. `"Apple M4 Pro"`).
    pub fn device_name(&self) -> &str {
        self.handle.device_name()
    }

    /// Zero-copy binds `surface`'s `IOSurface` planes (`BGRA8` 1-plane or `NV12`/`P010`/`YUV444`
    /// 2-plane) into live Metal `MTLTexture`s via `CVMetalTextureCacheCreateTextureFromImage`.
    pub fn present_surface(&self, surface: &dyn FrameSurface) -> HwResult<GpuPresentTiming> {
        let Some(mac_surface) = surface.as_any().downcast_ref::<MacSurface>() else {
            return Err(HwError::Unsupported(
                "MacMetalSurfacePresenter requires an IOSurface-backed MacSurface for zero-copy Metal binding"
                    .to_owned(),
            ));
        };
        let timing = self.handle.present(&mac_surface.handle)?;
        self.presented_frames.fetch_add(1, Ordering::Relaxed);
        Ok(timing)
    }

    /// Executes single-pass GPU compositing directly over `video_surface`'s zero-copy `IOSurface`
    /// planes (`BGRA8`, `NV12`, `P010`, `YUV444-8`, `YUV444-10`):
    /// - Optionally composites crisp lossless `Compositor` pixels (`lossless_rgba`) wherever
    ///   `tile_mask_r8` is `0`, preserving pixel-exact text/UI with zero blur.
    /// - Runs BT.709/BT.2020 YUV->RGB + AMD `FidelityFX` Contrast-Adaptive Sharpening (`cas_sharpness`
    ///   in `0.0..=1.0`) on video tiles (`mask != 0` or pure video mode).
    /// - Keeps the composed `RGBA8Unorm` result in unified Metal memory (and optionally copies into
    ///   `dst_rgba` when supplied).
    pub fn compose_hybrid_cas(
        &self,
        video_surface: &dyn FrameSurface,
        lossless_rgba: Option<&[u8]>,
        tile_mask_r8: Option<(&[u8], u32, u32, u32)>,
        cas_sharpness: f32,
        dst_rgba: Option<&mut [u8]>,
    ) -> HwResult<GpuComposeTiming> {
        let Some(mac_surface) = video_surface.as_any().downcast_ref::<MacSurface>() else {
            return Err(HwError::Unsupported(
                "MacMetalSurfacePresenter::compose_hybrid_cas requires an IOSurface-backed MacSurface"
                    .to_owned(),
            ));
        };
        let timing = self.handle.compose_hybrid_cas(
            &mac_surface.handle,
            lossless_rgba,
            tile_mask_r8,
            cas_sharpness,
            dst_rgba,
        )?;
        self.presented_frames.fetch_add(1, Ordering::Relaxed);
        Ok(timing)
    }

    /// Zero-copy Metal GPU compositing (YUV->RGB with hardware bilinear 4:2:0 chroma upsampling,
    /// optional R8UI hybrid lossless tile overlay, optional `FidelityFX` CAS) directly into a
    /// lease-tracked sRGB BGRA8 `IOSurface`-backed [`MacSurface`] with **zero CPU pixel readback**.
    ///
    /// Refuses to overwrite any slot currently leased by a live [`MacSurface`] or in use by
    /// `WindowServer` (`IOSurfaceIsInUse`), returning `Err(HwError::Unsupported(_))` so callers
    /// can cleanly fall back to CPU composition instead of tearing/corrupting displayed frames.
    pub fn compose_hybrid_cas_to_surface(
        &self,
        video_surface: &dyn FrameSurface,
        lossless_rgba: Option<&[u8]>,
        tile_mask_r8: Option<(&[u8], u32, u32, u32)>,
        cas_sharpness: f32,
    ) -> HwResult<(MacSurface, GpuComposeTiming)> {
        let Some(mac_surface) = video_surface.as_any().downcast_ref::<MacSurface>() else {
            return Err(HwError::Unsupported(
                "MacMetalSurfacePresenter::compose_hybrid_cas_to_surface requires an IOSurface-backed MacSurface"
                    .to_owned(),
            ));
        };
        let mut guard = self
            .out_ring_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expected_gen = guard.0;
        let busy_mask = u32::from(guard.1.load(Ordering::Acquire));
        // Only commit a new ring generation AFTER native composition succeeds, so a failed call
        // (e.g. invalid mask during a resize attempt) can never wipe live leases for the active ring.
        let (out_pb, actual_gen, slot_idx, timing) = self.handle.compose_to_surface(
            &mac_surface.handle,
            lossless_rgba,
            tile_mask_r8,
            cas_sharpness,
            expected_gen,
            busy_mask,
        )?;
        if guard.0 != actual_gen {
            *guard = (actual_gen, Arc::new(AtomicU8::new(0)));
        }
        let lease_mask = Arc::clone(&guard.1);
        let bit = 1u8.checked_shl(slot_idx).unwrap_or(0);
        lease_mask.fetch_or(bit, Ordering::AcqRel);
        drop(guard);
        self.presented_frames.fetch_add(1, Ordering::Relaxed);
        Ok((
            MacSurface::from_handle_with_lease(
                out_pb,
                MetalOutSlotLease {
                    mask: lease_mask,
                    bit,
                },
            ),
            timing,
        ))
    }

    /// Uploads packed BGRA8 lossless desktop compositor pixels straight into the same
    /// lease-tracked sRGB BGRA8 `IOSurface` output ring used by [`Self::compose_hybrid_cas_to_surface`],
    /// so hybrid desktop/settle frames stay on the native macOS `CALayer` without toggling back to
    /// CPU `cpui` presentation (eliminating `GPU <-> CPU` flicker).
    pub fn present_bgra_to_surface(
        &self,
        bgra: &[u8],
        width: u32,
        height: u32,
    ) -> HwResult<MacSurface> {
        let mut guard = self
            .out_ring_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expected_gen = guard.0;
        let busy_mask = u32::from(guard.1.load(Ordering::Acquire));
        let (out_pb, actual_gen, slot_idx) =
            self.handle
                .upload_bgra_to_surface(bgra, width, height, expected_gen, busy_mask)?;
        if guard.0 != actual_gen {
            *guard = (actual_gen, Arc::new(AtomicU8::new(0)));
        }
        let lease_mask = Arc::clone(&guard.1);
        let bit = 1u8.checked_shl(slot_idx).unwrap_or(0);
        lease_mask.fetch_or(bit, Ordering::AcqRel);
        drop(guard);
        self.presented_frames.fetch_add(1, Ordering::Relaxed);
        Ok(MacSurface::from_handle_with_lease(
            out_pb,
            MetalOutSlotLease {
                mask: lease_mask,
                bit,
            },
        ))
    }

    /// Releases currently bound frame textures and flushes unused `CVMetalTextureCache` entries.
    pub fn flush(&self) {
        self.handle.flush();
    }

    /// Total frames bound through this presenter since creation.
    pub fn presented_frames(&self) -> u64 {
        self.presented_frames.load(Ordering::Relaxed)
    }
}

const LTR_SLOT_COUNT: usize = 16;

/// Splits an AVCC/HVCC access unit into Annex-B `EncodedSlice` payloads when the hardware encoder
/// produced multiple VCL slice NALUs and `requested_slices > 1`.
fn split_avcc_nalus_into_slices(
    codec: VideoCodec,
    avcc: &[u8],
    nal_length_size: u8,
    param_sets: Option<&ParameterSets>,
    requested_slices: u8,
) -> HwResult<Vec<Vec<u8>>> {
    if requested_slices <= 1 {
        return Ok(vec![avcc_to_annex_b(avcc, nal_length_size, param_sets)?]);
    }
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return Err(HwError::InvalidInput(format!(
            "unsupported NAL length size {nal_length_size}"
        )));
    }

    let len_size = usize::from(nal_length_size);
    let mut non_vcl: Vec<&[u8]> = Vec::new();
    let mut vcl: Vec<&[u8]> = Vec::new();
    let mut offset = 0usize;

    while offset < avcc.len() {
        let end_hdr = offset.checked_add(len_size).ok_or_else(|| {
            HwError::InvalidInput("AVCC length header offset overflow".to_owned())
        })?;
        if end_hdr > avcc.len() {
            return Err(HwError::InvalidInput(
                "truncated AVCC NAL length header".to_owned(),
            ));
        }
        let nal_len = match nal_length_size {
            1 => usize::from(avcc[offset]),
            2 => usize::from(u16::from_be_bytes([avcc[offset], avcc[offset + 1]])),
            4 => usize::try_from(u32::from_be_bytes([
                avcc[offset],
                avcc[offset + 1],
                avcc[offset + 2],
                avcc[offset + 3],
            ]))
            .map_err(|_| HwError::InvalidInput("NAL unit length overflows usize".to_owned()))?,
            _ => unreachable!(),
        };
        offset = end_hdr;
        let end_nal = offset
            .checked_add(nal_len)
            .ok_or_else(|| HwError::InvalidInput("AVCC NAL payload offset overflow".to_owned()))?;
        if end_nal > avcc.len() {
            return Err(HwError::InvalidInput(
                "truncated AVCC NAL payload".to_owned(),
            ));
        }
        if nal_len > 0 {
            let nal = &avcc[offset..end_nal];
            let is_vcl = match codec {
                VideoCodec::Hevc => nal.len() >= 2 && ((nal[0] >> 1) & 0x3F) < 32,
                VideoCodec::H264 => {
                    let t = nal[0] & 0x1F;
                    (1..=5).contains(&t)
                }
                VideoCodec::Av1 => true,
            };
            if is_vcl {
                vcl.push(nal);
            } else {
                non_vcl.push(nal);
            }
        }
        offset = end_nal;
    }

    if vcl.len() <= 1 {
        return Ok(vec![avcc_to_annex_b(avcc, nal_length_size, param_sets)?]);
    }

    let out_count = vcl.len().min(usize::from(requested_slices));
    let mut payloads = Vec::with_capacity(out_count);
    let base_per = vcl.len() / out_count;
    let extra = vcl.len() % out_count;
    let mut cursor = 0usize;

    for slice_idx in 0..out_count {
        let take = base_per + usize::from(slice_idx < extra);
        let group = &vcl[cursor..cursor + take];
        cursor += take;

        let mut buf = Vec::new();
        if slice_idx == 0 {
            if let Some(ps) = param_sets {
                buf.extend_from_slice(&ps.to_annex_b());
            }
            for nal in &non_vcl {
                buf.extend_from_slice(&[0, 0, 0, 1]);
                buf.extend_from_slice(nal);
            }
        }
        for nal in group {
            buf.extend_from_slice(&[0, 0, 0, 1]);
            buf.extend_from_slice(nal);
        }
        payloads.push(buf);
    }

    Ok(payloads)
}

/// Tracks `VideoToolbox` per-slot LTR acknowledgement tokens with strict hardware confirmation.
///
/// Only stores a token and claims `is_ltr = true` when `VideoToolbox` actually emits
/// `kVTSampleAttachmentKey_RequireLTRAcknowledgementToken`. When an in-range mark request
/// receives no hardware confirmation token, the requested slot is invalidated (`None`) so no
/// stale previous anchor survives.
#[derive(Debug, Clone)]
struct VtLtrTracker {
    ltr_slot_tokens: [Option<i64>; LTR_SLOT_COUNT],
    require_verified_idr: bool,
}

impl VtLtrTracker {
    const fn new() -> Self {
        Self {
            ltr_slot_tokens: [None; LTR_SLOT_COUNT],
            require_verified_idr: false,
        }
    }

    fn clear(&mut self) {
        self.ltr_slot_tokens.fill(None);
    }

    const fn requires_verified_idr(&self) -> bool {
        self.require_verified_idr
    }

    const fn resolve_directive(
        &self,
        ltr_enabled: bool,
        force_next_keyframe: bool,
        recover_ltr_slot: Option<u8>,
    ) -> (bool, bool, Option<i64>) {
        let mut force_idr = force_next_keyframe || self.require_verified_idr;
        let mut force_ltr_refresh = false;
        let mut ack_ltr_token: Option<i64> = None;

        if let Some(slot) = recover_ltr_slot {
            let slot_idx = slot as usize;
            if ltr_enabled && !force_idr && slot_idx < LTR_SLOT_COUNT {
                if let Some(token) = self.ltr_slot_tokens[slot_idx] {
                    force_ltr_refresh = true;
                    ack_ltr_token = Some(token);
                } else {
                    force_idr = true;
                }
            } else {
                force_idr = true;
            }
        }

        (force_idr, force_ltr_refresh, ack_ltr_token)
    }

    /// Commits a `VideoToolbox` encoded frame outcome, returning `(is_ltr_marked, idr_verified)`.
    fn commit_output(
        &mut self,
        ltr_enabled: bool,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        actual_is_idr: bool,
        emitted_token: Option<i64>,
    ) -> (bool, bool) {
        if actual_is_idr {
            self.ltr_slot_tokens.fill(None);
            self.require_verified_idr = false;
        } else if force_idr {
            self.require_verified_idr = true;
            if let Some(slot) = mark_ltr_slot
                && let Some(entry) = self.ltr_slot_tokens.get_mut(usize::from(slot))
            {
                *entry = None;
            }
            return (false, false);
        }

        let Some(slot_idx) = mark_ltr_slot.map(usize::from).filter(|&i| i < LTR_SLOT_COUNT) else {
            return (false, true);
        };

        if ltr_enabled && let Some(tok) = emitted_token {
            self.ltr_slot_tokens[slot_idx] = Some(tok);
            (true, true)
        } else {
            // Hardware did not return an LTR acknowledgement token for this requested mark:
            // invalidate any stale token previously in `slot_idx` and report `is_ltr = false`.
            self.ltr_slot_tokens[slot_idx] = None;
            (false, true)
        }
    }
}

/// Re-anchors a `ScreenCaptureKit` `CLOCK_UPTIME_RAW` microsecond timestamp into the process-local
/// [`monotonic_now_us`] clock domain used by `UspSender` (`SettleRefine`, `HybridFrameView`, and
/// `SendTimestampTracker`). Clamps queue age to `500 ms` so sleep/wake discontinuities cannot
/// inject multi-second OWD spikes.
fn sck_uptime_ts_to_monotonic_us(sck_capture_ts_us: u64, sck_now_us: u64, rust_now_us: u64) -> u64 {
    const MAX_SCK_QUEUE_AGE_US: u64 = 500_000;
    let queue_age_us = sck_now_us
        .saturating_sub(sck_capture_ts_us)
        .min(MAX_SCK_QUEUE_AGE_US);
    rust_now_us.saturating_sub(queue_age_us)
}

/// Real Apple Silicon / macOS hardware low-latency video encoder (`VTCompressionSession`).
pub struct MacVideoToolboxEncoder {
    config: EncodeConfig,
    handle: ffi::VtEncoderHandle,
    frame_counter: u64,
    force_next_keyframe: bool,
    last_clean_rate_control_drop: bool,
    scratch_bgra: Vec<u8>,
    ltr: VtLtrTracker,
}

impl fmt::Debug for MacVideoToolboxEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacVideoToolboxEncoder")
            .field("config", &self.config)
            .field("is_hardware", &self.handle.is_hardware())
            .field("ltr_enabled", &self.handle.is_ltr_enabled())
            .field("effective_chroma", &self.handle.actual_chroma())
            .field("effective_bit_depth", &self.handle.actual_bit_depth())
            .field("frame_counter", &self.frame_counter)
            .field("force_next_keyframe", &self.force_next_keyframe)
            .finish_non_exhaustive()
    }
}

impl MacVideoToolboxEncoder {
    /// Creates and prepares a hardware-accelerated low-latency `VideoToolbox` compression session.
    pub fn new(config: EncodeConfig) -> HwResult<Self> {
        Self::new_inner(config, false)
    }

    /// Creates a hardware-accelerated `VideoToolbox` compression session with Apple Silicon
    /// Long-Term Reference (`EnableLowLatencyRateControl` + `EnableLTR`) enabled up front.
    pub fn new_with_hardware_ltr(config: EncodeConfig) -> HwResult<Self> {
        Self::new_inner(config, true)
    }

    fn new_inner(config: EncodeConfig, enable_ltr: bool) -> HwResult<Self> {
        config.validate()?;
        if config.codec == VideoCodec::Av1 {
            return Err(HwError::Unsupported(
                "VideoToolbox hardware encoder supports HEVC and H.264 (AV1 encode is unavailable)"
                    .to_owned(),
            ));
        }
        let handle = ffi::VtEncoderHandle::create(
            config.codec,
            config.width,
            config.height,
            config.fps,
            config.bitrate_bps,
            config.low_latency,
            config.max_keyframe_interval,
            config.chroma_format,
            config.bit_depth,
            config.hdr,
            config.slice_count,
            enable_ltr,
        )?;
        let mut config = config;
        config.chroma_format = handle.actual_chroma();
        config.bit_depth = handle.actual_bit_depth();
        if config.bit_depth != BitDepth::Bit10 {
            config.hdr = false;
        }
        Ok(Self {
            config,
            handle,
            frame_counter: 0,
            force_next_keyframe: true,
            last_clean_rate_control_drop: false,
            scratch_bgra: Vec::new(),
            ltr: VtLtrTracker::new(),
        })
    }

    /// Transparently upgrades an unused session (before frame 0) to Apple Silicon hardware LTR
    /// mode when the caller invokes [`HardwareVideoEncoder::encode_frame_with_ltr`] with a
    /// `mark_ltr_slot`.
    fn maybe_upgrade_to_hardware_ltr(&mut self) {
        if self.frame_counter != 0 || self.handle.is_ltr_enabled() {
            return;
        }
        if let Ok(upgraded) = ffi::VtEncoderHandle::create(
            self.config.codec,
            self.config.width,
            self.config.height,
            self.config.fps,
            self.config.bitrate_bps,
            self.config.low_latency,
            self.config.max_keyframe_interval,
            self.config.chroma_format,
            self.config.bit_depth,
            self.config.hdr,
            self.config.slice_count,
            true,
        ) && upgraded.is_ltr_enabled()
            && upgraded.actual_chroma() == self.handle.actual_chroma()
            && upgraded.actual_bit_depth() == self.handle.actual_bit_depth()
            && (self.config.hdr && upgraded.actual_bit_depth() == BitDepth::Bit10)
                == self.config.hdr
        {
            self.handle = upgraded;
        }
    }

    /// Returns `true` when `VideoToolbox` hardware Long-Term Reference (`EnableLTR`) is active.
    pub const fn is_ltr_enabled(&self) -> bool {
        self.handle.is_ltr_enabled()
    }

    /// Returns the effective chroma format active on the underlying `VTCompressionSession`
    /// (may fall back from `Yuv444` to `Yuv420` on older hardware/macOS).
    pub const fn effective_chroma_format(&self) -> ChromaFormat {
        self.handle.actual_chroma()
    }

    /// Returns the effective component bit depth active on the underlying `VTCompressionSession`
    /// (may fall back from `Bit10` to `Bit8` on legacy hardware lacking `Main10`).
    pub const fn effective_bit_depth(&self) -> BitDepth {
        self.handle.actual_bit_depth()
    }

    /// Returns `true` when `kVTCompressionPropertyKey_DataRateLimits` was accepted by the
    /// active `VTCompressionSession` rate controller.
    pub fn data_rate_limits_applied(&self) -> bool {
        self.handle.data_rate_limits_applied()
    }

    fn resolve_ltr_encode_directive(
        &mut self,
        recover_ltr_slot: Option<u8>,
    ) -> (bool, bool, Option<i64>) {
        let was_forced = self.force_next_keyframe;
        self.force_next_keyframe = false;
        self.ltr
            .resolve_directive(self.handle.is_ltr_enabled(), was_forced, recover_ltr_slot)
    }

    fn upload_cpu_frame_to_pixel_buffer(
        &mut self,
        frame: &CapturedFrame,
    ) -> HwResult<ffi::CvPixelBufferHandle> {
        let needed = PixelFormat::bgra_byte_len(frame.width, frame.height)?;
        if self.scratch_bgra.len() != needed {
            self.scratch_bgra.resize(needed, 0);
        }
        frame.surface.read_bgra_into(&mut self.scratch_bgra)?;
        if self.handle.actual_bit_depth() == BitDepth::Bit10
            && self.handle.actual_chroma() == ChromaFormat::Yuv420
        {
            ffi::CvPixelBufferHandle::from_bgra_as_p010(
                frame.width,
                frame.height,
                &self.scratch_bgra,
                self.config.hdr,
            )
        } else {
            ffi::CvPixelBufferHandle::from_bgra(frame.width, frame.height, &self.scratch_bgra)
        }
    }

    fn encode_frame_inner(
        &mut self,
        frame: &CapturedFrame,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Vec<EncodedSlice>> {
        self.last_clean_rate_control_drop = false;
        if mark_ltr_slot.is_some() {
            self.maybe_upgrade_to_hardware_ltr();
        }
        if frame.width != self.config.width || frame.height != self.config.height {
            return Err(HwError::InvalidInput(format!(
                "frame dimensions {}x{} do not match encoder {}x{}",
                frame.width, frame.height, self.config.width, self.config.height
            )));
        }
        if frame.surface.width() != frame.width || frame.surface.height() != frame.height {
            return Err(HwError::InvalidInput(format!(
                "surface dimensions {}x{} do not match frame metadata {}x{}",
                frame.surface.width(),
                frame.surface.height(),
                frame.width,
                frame.height
            )));
        }

        // Fast zero-copy path when the surface is already an IOSurface-backed `MacSurface`.
        let uploaded;
        let pb_handle = if let Some(mac_surface) =
            frame.surface.as_any().downcast_ref::<MacSurface>()
        {
            &mac_surface.handle
        } else {
            uploaded = self.upload_cpu_frame_to_pixel_buffer(frame)?;
            &uploaded
        };

        let (force_idr, force_ltr_refresh, ack_ltr_token) =
            self.resolve_ltr_encode_directive(recover_ltr_slot);

        let idx = self.frame_counter;
        self.frame_counter = self.frame_counter.saturating_add(1);

        let raw = self.handle.encode(
            self.config.codec,
            pb_handle,
            idx,
            force_idr,
            force_ltr_refresh,
            ack_ltr_token,
        )?;
        if raw.frame_dropped || raw.avcc_data.is_empty() {
            // A clean rate-control drop (`kVTEncodeInfo_FrameDropped`) on a normal non-IDR,
            // non-recovery frame leaves the VideoToolbox DPB and LTR reference slots intact.
            // If an IDR was forced (or IDR verification is pending), keep `force_next_keyframe`
            // armed and report `last_clean_rate_control_drop = false` so the sender escalates.
            if force_idr {
                self.force_next_keyframe = true;
            }
            self.last_clean_rate_control_drop = raw.frame_dropped
                && !force_idr
                && recover_ltr_slot.is_none()
                && !self.ltr.requires_verified_idr();
            return Ok(Vec::new());
        }

        let slice_payloads = split_avcc_nalus_into_slices(
            self.config.codec,
            &raw.avcc_data,
            raw.nal_length_size,
            raw.parameter_sets.as_ref(),
            self.config.slice_count,
        )?;
        let actual_is_idr = raw.is_keyframe
            && slice_payloads
                .iter()
                .any(|p| crate::nalu::annex_b_has_strict_idr(self.config.codec, p));
        let (is_ltr, idr_verified) = self.ltr.commit_output(
            self.handle.is_ltr_enabled(),
            force_idr,
            mark_ltr_slot,
            actual_is_idr,
            raw.ltr_token,
        );
        self.force_next_keyframe = self.ltr.requires_verified_idr();
        if !idr_verified && recover_ltr_slot.is_some() {
            return Ok(Vec::new());
        }

        let slice_count = u8::try_from(slice_payloads.len()).unwrap_or(u8::MAX);
        let encode_done_ts_us = monotonic_now_us();
        let mut param_sets = raw.parameter_sets;

        let slices = slice_payloads
            .into_iter()
            .enumerate()
            .map(|(slice_idx, payload)| EncodedSlice {
                frame_id: frame.frame_id,
                slice_id: slice_idx as u8,
                slice_count,
                codec: self.config.codec,
                format: BitstreamFormat::AnnexB,
                is_keyframe: actual_is_idr,
                is_ltr,
                capture_ts_us: frame.capture_ts_us,
                encode_done_ts_us,
                encode_latency_us: raw.encode_latency_us,
                payload,
                parameter_sets: if slice_idx == 0 {
                    param_sets.take()
                } else {
                    None
                },
            })
            .collect();

        Ok(slices)
    }
}

impl HardwareVideoEncoder for MacVideoToolboxEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        self.handle.is_hardware()
    }

    fn effective_chroma_format(&self) -> ChromaFormat {
        self.handle.actual_chroma()
    }

    fn effective_bit_depth(&self) -> BitDepth {
        self.handle.actual_bit_depth()
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
        if bitrate_bps < 100_000 {
            return Err(HwError::InvalidConfig(format!(
                "bitrate_bps must be >= 100_000, got {bitrate_bps}"
            )));
        }
        self.handle.set_bitrate(bitrate_bps)?;
        self.config.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn force_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn reconfigure_resolution(&mut self, width: u32, height: u32) -> HwResult<()> {
        if width == self.config.width && height == self.config.height {
            return Ok(());
        }
        let mut next_config = self.config.clone();
        next_config.width = width;
        next_config.height = height;
        next_config.validate()?;

        // Create the replacement `VTCompressionSession` before swapping so any failure leaves
        // the current active session intact.
        let enable_ltr = self.handle.is_ltr_enabled();
        let new_handle = ffi::VtEncoderHandle::create(
            next_config.codec,
            next_config.width,
            next_config.height,
            next_config.fps,
            next_config.bitrate_bps,
            next_config.low_latency,
            next_config.max_keyframe_interval,
            next_config.chroma_format,
            next_config.bit_depth,
            next_config.hdr,
            next_config.slice_count,
            enable_ltr,
        )?;
        let new_hdr = next_config.hdr && new_handle.actual_bit_depth() == BitDepth::Bit10;
        if new_handle.actual_chroma() != self.handle.actual_chroma()
            || new_handle.actual_bit_depth() != self.handle.actual_bit_depth()
            || new_hdr != self.config.hdr
        {
            return Err(HwError::Codec(format!(
                "VideoToolbox resize to {width}x{height} changed negotiated contract: ({:?}, {:?}, hdr={}) -> ({:?}, {:?}, hdr={})",
                self.handle.actual_chroma(),
                self.handle.actual_bit_depth(),
                self.config.hdr,
                new_handle.actual_chroma(),
                new_handle.actual_bit_depth(),
                new_hdr,
            )));
        }
        next_config.chroma_format = new_handle.actual_chroma();
        next_config.bit_depth = new_handle.actual_bit_depth();
        next_config.hdr = new_hdr;
        self.handle.flush();
        self.handle = new_handle;
        self.config = next_config;
        self.frame_counter = 0;
        self.force_next_keyframe = true;
        self.last_clean_rate_control_drop = false;
        self.scratch_bgra.clear();
        self.ltr.clear();
        Ok(())
    }

    fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
        self.encode_frame_inner(frame, None, None)
    }

    fn supports_native_ltr(&self) -> bool {
        self.handle.is_ltr_enabled()
    }

    fn max_ltr_slots(&self) -> usize {
        if self.handle.is_ltr_enabled() {
            LTR_SLOT_COUNT
        } else {
            0
        }
    }

    fn encode_frame_with_ltr(
        &mut self,
        frame: &CapturedFrame,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Vec<EncodedSlice>> {
        self.encode_frame_inner(frame, mark_ltr_slot, recover_ltr_slot)
    }

    fn last_encode_dropped_cleanly(&self) -> bool {
        self.last_clean_rate_control_drop
    }

    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        self.handle.flush();
        self.ltr.clear();
        self.force_next_keyframe = true;
        self.last_clean_rate_control_drop = false;
        Ok(Vec::new())
    }
}

/// Real Apple Silicon / macOS hardware low-latency video decoder (`VTDecompressionSession`).
pub struct MacVideoToolboxDecoder {
    config: DecodeConfig,
    handle: ffi::VtDecoderHandle,
    configured_ps: Option<ParameterSets>,
    pending_frame_id: Option<u64>,
    pending_slice_count: u8,
    pending_slices: Vec<Option<Vec<u8>>>,
    received_slice_count: u8,
}

impl fmt::Debug for MacVideoToolboxDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacVideoToolboxDecoder")
            .field("config", &self.config)
            .field("is_hardware", &self.handle.is_hardware())
            .field("configured", &self.configured_ps.is_some())
            .finish_non_exhaustive()
    }
}

impl MacVideoToolboxDecoder {
    /// Creates a new hardware `VideoToolbox` decompression wrapper.
    ///
    /// The underlying `VTDecompressionSession` is created lazily upon receiving the first keyframe
    /// carrying VPS/SPS/PPS parameter sets and reused across compatible format descriptions.
    pub fn new(config: DecodeConfig) -> HwResult<Self> {
        config.validate()?;
        if config.codec == VideoCodec::Av1 {
            return Err(HwError::Unsupported(
                "VideoToolbox decoder wrapper supports HEVC and H.264".to_owned(),
            ));
        }
        let handle = ffi::VtDecoderHandle::create(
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

impl HardwareVideoDecoder for MacVideoToolboxDecoder {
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
        let surface = Arc::new(MacSurface::from_handle(pb));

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

/// Real macOS continuous low-latency display capture source backed by `ScreenCaptureKit` (`SCStream`).
pub struct MacSckCaptureSource {
    config: CaptureConfig,
    handle: Option<ffi::SckStreamHandle>,
    next_frame_id: u64,
}

impl fmt::Debug for MacSckCaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacSckCaptureSource")
            .field("config", &self.config)
            .field("running", &self.handle.is_some())
            .field("next_frame_id", &self.next_frame_id)
            .finish()
    }
}

impl MacSckCaptureSource {
    /// Creates a new `ScreenCaptureKit` continuous capture source (call [`VideoCaptureSource::start`]
    /// to open the stream).
    pub fn new(config: CaptureConfig) -> HwResult<Self> {
        config.validate()?;
        Ok(Self {
            config,
            handle: None,
            next_frame_id: 0,
        })
    }

    /// Read-only check for macOS Screen Recording TCC permission (`CGPreflightScreenCaptureAccess`).
    pub fn has_screen_recording_permission() -> bool {
        ffi::sck_has_permission()
    }
}

impl VideoCaptureSource for MacSckCaptureSource {
    fn start(&mut self) -> HwResult<()> {
        if self.handle.is_some() {
            return Ok(());
        }
        let stream = ffi::SckStreamHandle::start(
            self.config.display_index,
            self.config.width.unwrap_or(0),
            self.config.height.unwrap_or(0),
            self.config.fps,
            self.config.pixel_format,
            self.config.show_cursor,
            self.config.capture_audio,
            self.config.queue_depth,
        )?;
        self.handle = Some(stream);
        self.next_frame_id = 0;
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.handle.take();
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
        let Some(handle) = self.handle.as_mut() else {
            return Err(HwError::Capture(
                "MacSckCaptureSource is not started".to_owned(),
            ));
        };
        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let raw = handle.next_frame(timeout_ms)?;
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.saturating_add(1);

        let pixel_format = raw.pixel_buffer.pixel_format();
        let surface = Arc::new(MacSurface::from_handle(raw.pixel_buffer));

        Ok(CapturedFrame {
            frame_id,
            capture_ts_us: raw.capture_ts_us,
            width: raw.width,
            height: raw.height,
            pixel_format,
            dirty_rects: raw.dirty_rects,
            move_rects: Vec::new(),
            surface,
            is_idle: false,
        })
    }

    fn drain_audio_pcm(&mut self, out_pcm_i16: &mut Vec<i16>) -> usize {
        self.handle
            .as_mut()
            .map_or(0, |h| h.drain_audio(out_pcm_i16))
    }

    fn is_running(&self) -> bool {
        self.handle.is_some()
    }
}

/// Native macOS `CoreGraphics` + `AppKit` hardware cursor position & shape capturer.
pub struct MacCursorCaptureSource {
    cfg: CursorCaptureConfig,
    scratch: Vec<u8>,
}

impl fmt::Debug for MacCursorCaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacCursorCaptureSource")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

impl MacCursorCaptureSource {
    /// Creates a macOS hardware cursor capturer mapped onto `cfg`.
    pub fn new(cfg: CursorCaptureConfig) -> Self {
        Self {
            cfg,
            scratch: vec![0u8; 64 * 64 * 4],
        }
    }
}

impl CursorCaptureSource for MacCursorCaptureSource {
    fn capture(&mut self, last_shape_id: u64) -> Option<CursorSnapshot> {
        let (meta, byte_len) = ffi::capture_mac_cursor(last_shape_id, &mut self.scratch)?;
        let logical_w = self.cfg.logical_width.max(1) as f64;
        let logical_h = self.cfg.logical_height.max(1) as f64;
        let rel_x = meta.global_x - f64::from(self.cfg.display_origin_x);
        let rel_y = meta.global_y - f64::from(self.cfg.display_origin_y);
        let on_display = rel_x >= 0.0 && rel_x <= logical_w && rel_y >= 0.0 && rel_y <= logical_h;
        let stream_x = ((rel_x / logical_w).clamp(0.0, 1.0)
            * f64::from(self.cfg.stream_width.saturating_sub(1)))
        .round() as i32;
        let stream_y = ((rel_y / logical_h).clamp(0.0, 1.0)
            * f64::from(self.cfg.stream_height.saturating_sub(1)))
        .round() as i32;
        let bgra_pixels = if byte_len > 0 {
            Some(self.scratch[..byte_len].to_vec())
        } else {
            None
        };
        Some(CursorSnapshot {
            x: stream_x,
            y: stream_y,
            visible: meta.visible != 0 && on_display,
            shape_id: meta.shape_id,
            width: meta.width,
            height: meta.height,
            hotspot_x: meta.hotspot_x,
            hotspot_y: meta.hotspot_y,
            bgra_pixels,
        })
    }
}

/// Low-latency native macOS `AudioToolbox` output sink (`48 kHz` stereo `i16`).
pub struct MacAudioRenderSink {
    handle: Option<ffi::MacAudioOutHandle>,
    muted: std::sync::atomic::AtomicBool,
}

impl fmt::Debug for MacAudioRenderSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacAudioRenderSink")
            .field("running", &self.handle.is_some())
            .field("muted", &self.muted.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for MacAudioRenderSink {
    fn default() -> Self {
        Self::new()
    }
}

impl MacAudioRenderSink {
    /// Creates an idle macOS `AudioQueue` output sink (call [`AudioRenderSink::start`] before writing).
    pub const fn new() -> Self {
        Self {
            handle: None,
            muted: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl AudioRenderSink for MacAudioRenderSink {
    fn start(&mut self) -> HwResult<()> {
        if self.handle.is_some() {
            return Ok(());
        }
        let h = ffi::MacAudioOutHandle::create()?;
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
        if let Some(h) = self.handle.as_ref() {
            h.write(pcm_i16);
        }
        Ok(())
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
        if let Some(h) = self.handle.as_ref() {
            h.set_muted(muted);
        }
    }
}

/// Verified 64x64 8-bit HEVC Main444 (`chroma_format_idc == 3`) IDR access unit generated by
/// `VideoToolbox` so hardware 4:4:4 decode capability can be probed independently of local encode.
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

fn probe_hardware_hevc_444_encoder() -> bool {
    const PROBE_W: u32 = 256;
    const PROBE_H: u32 = 144;
    let mut enc_cfg = EncodeConfig::low_latency(PROBE_W, PROBE_H, 60, VideoCodec::Hevc);
    enc_cfg.chroma_format = ChromaFormat::Yuv444;
    enc_cfg.bit_depth = BitDepth::Bit8;
    enc_cfg.bitrate_bps = 4_000_000;
    let Ok(mut enc) = MacVideoToolboxEncoder::new(enc_cfg) else {
        return false;
    };
    if enc.effective_chroma_format() != ChromaFormat::Yuv444 || !enc.is_hardware_accelerated() {
        return false;
    }
    let bgra = vec![0x80u8; (PROBE_W * PROBE_H * 4) as usize];
    let Ok(surf) = MacSurface::from_bgra(PROBE_W, PROBE_H, &bgra) else {
        return false;
    };
    let frame = CapturedFrame {
        frame_id: 0,
        capture_ts_us: 0,
        width: PROBE_W,
        height: PROBE_H,
        pixel_format: PixelFormat::Bgra8,
        dirty_rects: Vec::new(),
        move_rects: Vec::new(),
        surface: Arc::new(surf),
        is_idle: false,
    };
    let Ok(slices) = enc.encode_frame(&frame) else {
        return false;
    };
    slices.first().is_some_and(|slice| {
        slice
            .parameter_sets
            .as_ref()
            .and_then(|ps| crate::nalu::hevc_sps_chroma_format_idc(&ps.sps))
            == Some(3)
    })
}

fn probe_hardware_hevc_444_decoder() -> bool {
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
    let Ok(mut dec) = MacVideoToolboxDecoder::new(dec_cfg) else {
        return false;
    };
    dec.decode_slice(&slice)
        .ok()
        .flatten()
        .is_some_and(|decoded| {
            decoded
                .surface
                .as_any()
                .downcast_ref::<MacSurface>()
                .is_some_and(|ms| {
                    // Accept 8/10-bit bi-planar 4:4:4 (`444v`/`444f`/`x444`/`xf44`) or `BGRA`.
                    matches!(
                        ms.cv_pixel_format_fourcc(),
                        0x3434_3476 | 0x3434_3466 | 0x7834_3434 | 0x7866_3434 | 0x4247_5241
                    )
                })
        })
        && dec.is_hardware_accelerated()
}

fn probe_hardware_hevc_444_caps() -> (bool, bool) {
    static CAPS: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    *CAPS.get_or_init(|| {
        (
            probe_hardware_hevc_444_encoder(),
            probe_hardware_hevc_444_decoder(),
        )
    })
}

/// Probes whether this Mac supports hardware-accelerated `VideoToolbox` HEVC Main444 encoding.
pub fn has_hardware_hevc_444_encoder() -> bool {
    probe_hardware_hevc_444_caps().0
}

/// Probes whether this Mac supports hardware-accelerated `VideoToolbox` HEVC Main444 decoding.
pub fn has_hardware_hevc_444_decoder() -> bool {
    probe_hardware_hevc_444_caps().1
}

/// Returns the main macOS display's nominal refresh rate in Hz (clamped to `24..=240`, default `60`).
pub fn main_display_refresh_hz() -> u32 {
    ffi::main_display_refresh_hz().clamp(24, 240)
}

/// Native macOS `CALayer` sublayer presenter displaying zero-copy `IOSurface` frames directly via
/// `WindowServer` behind a transparent `cpui` UI overlay layer (`zPosition = -1.0`), avoiding all
/// GPU->CPU readback, CPU bitmap downscaling, and CPU canvas blits.
///
/// Must be created and used on the macOS `AppKit` main thread.
pub struct MacVideoLayerHost {
    handle: ffi::MacVideoLayerHostHandle,
    /// Keeps the currently presented surface's ring-slot lease alive while `CALayer.contents`
    /// references its `IOSurface`. Declared after `handle` so layer teardown runs first on drop.
    displayed_surface: Option<MacSurface>,
}

impl fmt::Debug for MacVideoLayerHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacVideoLayerHost")
            .field("has_displayed_surface", &self.displayed_surface.is_some())
            .finish_non_exhaustive()
    }
}

impl MacVideoLayerHost {
    /// Allocates a hidden `CALayer` sublayer host on the macOS main thread.
    pub fn new() -> HwResult<Self> {
        Ok(Self {
            handle: ffi::MacVideoLayerHostHandle::create()?,
            displayed_surface: None,
        })
    }

    /// Attaches (if needed) to the `AppKit` `NSView` from `window_handle`, sizes the opaque dark
    /// backdrop (`stage_rect`) and zero-copy `IOSurface` layer (`video_rect`) in top-left logical
    /// points, and swaps `surface`'s `IOSurface` directly into `CoreAnimation` with implicit
    /// animations off.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_surface(
        &mut self,
        window_handle: WindowHandle<'_>,
        stage_rect: (f64, f64, f64, f64),
        video_rect: (f64, f64, f64, f64),
        backing_scale: f64,
        surface: &dyn FrameSurface,
        backdrop_rgb: u32,
    ) -> HwResult<()> {
        let RawWindowHandle::AppKit(appkit) = window_handle.as_raw() else {
            return Err(HwError::Unsupported(
                "MacVideoLayerHost::sync_surface requires an AppKit WindowHandle".to_owned(),
            ));
        };
        let Some(mac_surface) = surface.as_any().downcast_ref::<MacSurface>() else {
            return Err(HwError::Unsupported(
                "MacVideoLayerHost::sync_surface requires an IOSurface-backed MacSurface"
                    .to_owned(),
            ));
        };
        self.handle.sync(
            appkit.ns_view.as_ptr(),
            stage_rect,
            video_rect,
            backing_scale,
            &mac_surface.handle,
            backdrop_rgb,
        )?;
        self.displayed_surface = Some(mac_surface.clone());
        Ok(())
    }

    /// Hides the video sublayer and releases its displayed `IOSurface` reference.
    pub fn hide(&mut self) {
        self.handle.hide();
        self.displayed_surface = None;
    }
}

/// Real macOS hardware display `VBlank` tracker backed by `CVDisplayLink`.
///
/// Supplies microsecond-accurate next-`VBlank` predictions aligned to [`crate::monotonic_now_us`]
/// for closed-loop `VsyncPll` phase locking.
pub struct MacDisplayLinkVblank {
    handle: ffi::MacDisplayLinkHandle,
}

impl fmt::Debug for MacDisplayLinkVblank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacDisplayLinkVblank").finish_non_exhaustive()
    }
}

impl MacDisplayLinkVblank {
    /// Starts a live `CVDisplayLink` callback tracking hardware display `VBlanks`.
    pub fn new() -> HwResult<Self> {
        Ok(Self {
            handle: ffi::MacDisplayLinkHandle::create()?,
        })
    }

    /// Returns `(has_live_vblank, next_vblank_ts_us, period_us)` in the exact
    /// [`crate::monotonic_now_us`] clock epoch.
    pub fn predict_next_vblank_us(&self) -> (bool, u64, u64) {
        let (live, delta_us, period_us) = self.handle.next_vblank_delta_and_period_us();
        let now_us = crate::monotonic_now_us();
        (live, now_us.saturating_add(delta_us), period_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metal_output_ring_respects_system_wide_iosurface_in_use_after_rust_drop() {
        let presenter = MacMetalSurfacePresenter::new().expect("Metal presenter");
        let bgra = vec![0x44u8; 160 * 96 * 4];
        let src = MacSurface::from_bgra_as_nv12(160, 96, &bgra).expect("src nv12");

        // Lease all 6 ring slots. Each returned `MacSurface` owns a `CVPixelBufferCreateWithIOSurface`
        // wrapper so `IOSurfaceIsInUse` is true while live and returns to false once dropped.
        let mut retained = Vec::with_capacity(6);
        for _ in 0..6 {
            let (surf, _) = presenter
                .compose_hybrid_cas_to_surface(&src, None, None, 0.0)
                .expect("acquire slot");
            assert!(
                ffi::MetalPresenterHandle::iosurface_id_is_in_use(surf.surface_id()),
                "live CVPixelBuffer-backed output surface must report IOSurfaceIsInUse == true"
            );
            retained.push(surf);
        }

        // Simulate WindowServer holding the 6th IOSurface for scanout even AFTER Rust drops its
        // `MacSurface` (and its `CVPixelBuffer` wrapper + `MetalOutSlotLease`):
        let surf_id = retained.last().expect("6th surface").surface_id();
        ffi::MetalPresenterHandle::iosurface_id_inc_use_count(surf_id);
        let _ = retained.pop(); // Releases Rust lease AND destroys the per-frame CVPixelBuffer!
        assert!(
            ffi::MetalPresenterHandle::iosurface_id_is_in_use(surf_id),
            "externally held IOSurface must still report IOSurfaceIsInUse == true after Rust drop"
        );

        // Although Rust's busy_mask now has slot 5 cleared, `IOSurfaceIsInUse()` MUST still block
        // overwriting that surface while WindowServer holds it (both video compose and BGRA upload).
        assert!(
            presenter
                .compose_hybrid_cas_to_surface(&src, None, None, 0.0)
                .is_err(),
            "Metal output ring must refuse to overwrite an IOSurface still in use by WindowServer"
        );
        assert!(
            presenter.present_bgra_to_surface(&bgra, 160, 96).is_err(),
            "BGRA upload must share the exact same ring lease and IOSurfaceIsInUse guard"
        );

        // Once WindowServer finishes scanout (`IOSurfaceDecrementUseCount`), IOSurfaceIsInUse drops
        // to false and reuse succeeds cleanly via `present_bgra_to_surface`!
        ffi::MetalPresenterHandle::iosurface_id_dec_use_count(surf_id);
        assert!(
            !ffi::MetalPresenterHandle::iosurface_id_is_in_use(surf_id),
            "dropped and externally released ring IOSurface must report IOSurfaceIsInUse == false"
        );
        let mut bgra_zero_alpha = vec![0u8; 160 * 96 * 4];
        for px in bgra_zero_alpha.as_chunks_mut::<4>().0 {
            *px = [0x12, 0x34, 0x56, 0x00]; // B, G, R, A=0 (Windows DXGI zero-alpha test)
        }
        let reused_desktop = presenter
            .present_bgra_to_surface(&bgra_zero_alpha, 160, 96)
            .expect("released IOSurface must become reusable by present_bgra_to_surface");
        let rgba = reused_desktop
            .read_rgba()
            .expect("read uploaded desktop surface");
        assert_eq!(
            &rgba[0..4],
            &[0x56, 0x34, 0x12, 0xFF],
            "BGRA desktop upload must preserve RGB and normalize alpha to 0xFF"
        );
    }

    #[test]
    fn static_hevc_444_probe_sample_has_444_sps_and_independent_decode_probe() {
        assert_eq!(
            crate::nalu::hevc_sps_chroma_format_idc(STATIC_HEVC_444_PROBE_SPS),
            Some(3),
            "static HEVC 4:4:4 probe SPS must declare chroma_format_idc == 3"
        );
        // Independent decode probe runs cleanly without depending on local encoder availability.
        let _dec_ok = probe_hardware_hevc_444_decoder();
    }

    #[test]
    fn vt_ltr_tracker_rejects_unconfirmed_mark_clears_stale_token_and_forces_idr() {
        let mut tracker = VtLtrTracker::new();

        // 1. Confirmed mark on IDR stores hardware token and reports `is_ltr = true`.
        let (is_ltr0, idr_ok0) = tracker.commit_output(true, true, Some(0), true, Some(42));
        assert!(is_ltr0 && idr_ok0);
        assert_eq!(
            tracker.resolve_directive(true, false, Some(0)),
            (false, true, Some(42))
        );

        // 2. Promoting a newer P-frame into slot 0 when hardware emits NO ack token (`None`):
        //    must return `is_ltr = false` AND invalidate stale token `42` in slot 0!
        let (is_ltr1, idr_ok1) = tracker.commit_output(true, false, Some(0), false, None);
        assert!(!is_ltr1);
        assert!(idr_ok1);
        assert_eq!(
            tracker.resolve_directive(true, false, Some(0)),
            (true, false, None),
            "subsequent recovery targeting invalidated slot 0 must force IDR instead of reusing stale token"
        );

        // 3. Re-establish slot 0 (token 99); out-of-range mark (slot 16) must not claim LTR or
        //    clobber confirmed slot 0.
        let (is_ltr2, _) = tracker.commit_output(true, true, Some(0), true, Some(99));
        assert!(is_ltr2);
        let (is_ltr_oob, _) = tracker.commit_output(true, false, Some(16), false, Some(100));
        assert!(!is_ltr_oob);
        assert_eq!(
            tracker.resolve_directive(true, false, Some(0)),
            (false, true, Some(99))
        );

        // 4. Ignored force-IDR (hardware emitted non-IDR) must report `idr_verified = false` and
        //    keep `requires_verified_idr() == true` until an actual strict IDR is emitted.
        let (is_ltr_no_idr, idr_verified) =
            tracker.commit_output(true, true, Some(0), false, Some(101));
        assert!(!is_ltr_no_idr);
        assert!(!idr_verified);
        assert!(tracker.requires_verified_idr());
        assert_eq!(
            tracker.resolve_directive(true, false, Some(0)),
            (true, false, None)
        );
        let (_, idr_ok_final) = tracker.commit_output(true, true, None, true, None);
        assert!(idr_ok_final);
        assert!(!tracker.requires_verified_idr());
    }

    #[test]
    fn sck_uptime_timestamp_reanchors_into_rust_monotonic_clock_domain() {
        // Simulate a Mac that has been up for 3.5 days (~302 billion us) while the Rust process
        // started 12 seconds ago (12_000_000 us), with a 4.5 ms SCK ring queue age.
        let uptime_now = 302_400_000_000u64;
        let sck_cap = uptime_now - 4_500;
        let rust_now = 12_000_000u64;
        assert_eq!(
            sck_uptime_ts_to_monotonic_us(sck_cap, uptime_now, rust_now),
            rust_now - 4_500
        );

        // Extreme stale queue age (e.g. system wake discontinuity) clamps cleanly to 500 ms.
        assert_eq!(
            sck_uptime_ts_to_monotonic_us(uptime_now - 5_000_000, uptime_now, rust_now),
            rust_now - 500_000
        );

        // Future timestamp (clock skew) saturates queue age to 0 instead of underflowing.
        assert_eq!(
            sck_uptime_ts_to_monotonic_us(uptime_now + 10_000, uptime_now, rust_now),
            rust_now
        );
    }

    #[test]
    fn hardware_ltr_low_bitrate_does_not_drop_clean_scrolling_frames_into_idr_spiral() {
        let cfg = EncodeConfig {
            codec: VideoCodec::H264,
            width: 2560,
            height: 1654,
            fps: 60,
            bitrate_bps: 2_000_000,
            low_latency: true,
            max_keyframe_interval: 0,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: BitDepth::Bit8,
            hdr: false,
            slice_count: 1,
            intra_refresh: false,
        };
        let Ok(mut enc) = MacVideoToolboxEncoder::new_with_hardware_ltr(cfg) else {
            return;
        };
        let mut bgra = vec![24u8; 2560 * 1654 * 4];
        let mut emitted = 0usize;
        let mut clean_drops = 0usize;
        let mut unexpected_empty = 0usize;
        for idx in 0u64..30 {
            let y0 = 120 + (idx as usize * 8) % 600;
            for y in y0..(y0 + 160).min(1654) {
                let row = &mut bgra[y * 2560 * 4..(y + 1) * 2560 * 4];
                for x in 400..1600 {
                    let v = (((x + y + idx as usize * 5) % 29) * 8) as u8;
                    row[x * 4] = v;
                    row[x * 4 + 1] = v;
                    row[x * 4 + 2] = v;
                    row[x * 4 + 3] = 255;
                }
            }
            let frame = CapturedFrame {
                frame_id: idx,
                capture_ts_us: monotonic_now_us(),
                width: 2560,
                height: 1654,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: Vec::new(),
                move_rects: Vec::new(),
                surface: Arc::new(
                    crate::CpuFrameSurface::from_bgra(2560, 1654, bgra.clone()).unwrap(),
                ),
                is_idle: false,
            };
            let slices = enc.encode_frame(&frame).unwrap();
            if slices.is_empty() {
                if enc.last_encode_dropped_cleanly() {
                    clean_drops += 1;
                } else {
                    unexpected_empty += 1;
                }
            } else {
                assert!(!enc.last_encode_dropped_cleanly());
                emitted += 1;
            }
        }
        assert_eq!(
            unexpected_empty, 0,
            "unexpected non-VBV empty encode outputs"
        );
        assert!(
            emitted >= 24,
            "LLRC at 2560x1654@2Mbps must keep smooth FPS (emitted={emitted}, clean_drops={clean_drops})"
        );
    }
}
