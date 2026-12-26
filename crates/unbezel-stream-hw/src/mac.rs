//! Real macOS hardware capture (`ScreenCaptureKit`), encode (`VTCompressionSession`),
//! decode (`VTDecompressionSession`), and zero-copy `CVPixelBuffer` / `IOSurface` backend.
//!
//! All `unsafe` FFI calls and raw handle ownership are strictly encapsulated inside the private
//! `ffi` submodule; every public type and method in this module is 100% safe Rust.

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::error::{HwError, HwResult};
use crate::nalu::{avcc_to_annex_b, parse_annex_b_to_avcc};
use crate::traits::{HardwareVideoDecoder, HardwareVideoEncoder, VideoCaptureSource};
use crate::types::{
    BitstreamFormat, CaptureConfig, CapturedFrame, DecodeConfig, DecodedFrame, EncodeConfig,
    EncodedSlice, FrameSurface, NativeSurfaceHandle, ParameterSets, PixelFormat, VideoCodec,
    monotonic_now_us,
};

#[allow(unsafe_code)]
mod ffi {
    use core::ffi::{c_char, c_void};
    use core::ptr::{self, NonNull};
    use core::slice;

    use crate::error::{HwError, HwResult};
    use crate::types::{DirtyRect, ParameterSets, PixelFormat, VideoCodec};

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
        _pad: u8,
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
                _pad: 0,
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
        fn unbezel_vt_pixel_buffer_read_bgra(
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
            out_enc: *mut *mut OpaqueVtEncoder,
            out_is_hardware: *mut u8,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_encoder_set_bitrate(
            enc: *mut OpaqueVtEncoder,
            bitrate_bps: u32,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_vt_encoder_encode(
            enc: *mut OpaqueVtEncoder,
            pixel_buffer: *mut OpaqueCvPixelBuffer,
            frame_index: u64,
            force_keyframe: u8,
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
            queue_depth: u32,
            out_handle: *mut *mut c_void,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_sck_stream_next_frame(
            handle: *mut c_void,
            timeout_ms: u32,
            out_frame: *mut RawSckFrameOut,
            err_buf: *mut c_char,
            err_buf_len: usize,
        ) -> i32;
        fn unbezel_sck_stream_stop_and_destroy(handle: *mut c_void);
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
    }

    pub(super) struct EncodedRawFrame {
        pub(super) avcc_data: Vec<u8>,
        pub(super) nal_length_size: u8,
        pub(super) is_keyframe: bool,
        pub(super) frame_dropped: bool,
        pub(super) encode_latency_us: u64,
        pub(super) parameter_sets: Option<ParameterSets>,
    }

    pub(super) struct VtEncoderHandle {
        ptr: NonNull<OpaqueVtEncoder>,
        is_hardware: bool,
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
        pub(super) fn create(
            codec: VideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
            low_latency: bool,
            max_keyframe_interval: u32,
        ) -> HwResult<Self> {
            let mut raw: *mut OpaqueVtEncoder = ptr::null_mut();
            let mut is_hw = 0u8;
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
                    &raw mut raw,
                    &raw mut is_hw,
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
            })
        }

        pub(super) const fn is_hardware(&self) -> bool {
            self.is_hardware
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
        ) -> HwResult<EncodedRawFrame> {
            let mut raw_pkt = RawEncodedPacket::default();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: `self.ptr` and `pb` are live; `raw_pkt` receives owned heap pointers
            // wrapped immediately in `EncodedPacketGuard` so they are freed on every exit path.
            let status = unsafe {
                unbezel_vt_encoder_encode(
                    self.ptr.as_ptr(),
                    pb.as_raw(),
                    frame_index,
                    u8::from(force_keyframe),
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
        ) -> HwResult<Self> {
            let mut raw: *mut OpaqueVtDecoder = ptr::null_mut();
            let mut err_buf = [0 as c_char; 512];
            // SAFETY: Output pointers are valid for this synchronous FFI call.
            let status = unsafe {
                unbezel_vt_decoder_create(
                    codec_to_id(codec),
                    pixfmt_to_id(output_format),
                    u8::from(low_latency),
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

    impl SckStreamHandle {
        pub(super) fn start(
            display_index: u32,
            req_width: u32,
            req_height: u32,
            fps: u32,
            pixel_format: PixelFormat,
            show_cursor: bool,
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
            Ok(SckRawFrame {
                pixel_buffer,
                capture_ts_us: raw.capture_ts_us,
                width: raw.width,
                height: raw.height,
                dirty_rects,
            })
        }
    }
}

/// Safe zero-copy macOS GPU surface retaining an `IOSurface`-backed `CVPixelBuffer`.
///
/// Can be passed directly into [`MacVideoToolboxEncoder::encode_frame`] with zero CPU copy,
/// or bridged to Wave 2 `CAMetalLayer` / `MTLTexture` rendering via [`FrameSurface::iosurface_id`].
#[derive(Clone)]
pub struct MacSurface {
    handle: ffi::CvPixelBufferHandle,
}

impl fmt::Debug for MacSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacSurface")
            .field("width", &self.handle.width())
            .field("height", &self.handle.height())
            .field("pixel_format", &self.handle.pixel_format())
            .field("iosurface_id", &self.handle.iosurface_id())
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
        Ok(Self { handle })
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
        Ok(Self { handle })
    }

    fn from_handle(handle: ffi::CvPixelBufferHandle) -> Self {
        Self { handle }
    }

    /// Global `IOSurfaceID` for zero-copy Metal / `CAMetalLayer` texture binding.
    pub const fn surface_id(&self) -> u32 {
        self.handle.iosurface_id()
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

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Real Apple Silicon / macOS hardware low-latency video encoder (`VTCompressionSession`).
pub struct MacVideoToolboxEncoder {
    config: EncodeConfig,
    handle: ffi::VtEncoderHandle,
    frame_counter: u64,
    force_next_keyframe: bool,
    scratch_bgra: Vec<u8>,
}

impl fmt::Debug for MacVideoToolboxEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacVideoToolboxEncoder")
            .field("config", &self.config)
            .field("is_hardware", &self.handle.is_hardware())
            .field("frame_counter", &self.frame_counter)
            .field("force_next_keyframe", &self.force_next_keyframe)
            .finish_non_exhaustive()
    }
}

impl MacVideoToolboxEncoder {
    /// Creates and prepares a hardware-accelerated low-latency `VideoToolbox` compression session.
    pub fn new(config: EncodeConfig) -> HwResult<Self> {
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
        )?;
        Ok(Self {
            config,
            handle,
            frame_counter: 0,
            force_next_keyframe: true,
            scratch_bgra: Vec::new(),
        })
    }
}

impl HardwareVideoEncoder for MacVideoToolboxEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        self.handle.is_hardware()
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

    fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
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
            let needed = PixelFormat::bgra_byte_len(frame.width, frame.height)?;
            if self.scratch_bgra.len() != needed {
                self.scratch_bgra.resize(needed, 0);
            }
            frame.surface.read_bgra_into(&mut self.scratch_bgra)?;
            uploaded =
                ffi::CvPixelBufferHandle::from_bgra(frame.width, frame.height, &self.scratch_bgra)?;
            &uploaded
        };

        let force_idr = self.force_next_keyframe;
        self.force_next_keyframe = false;

        let idx = self.frame_counter;
        self.frame_counter = self.frame_counter.saturating_add(1);

        let raw = self
            .handle
            .encode(self.config.codec, pb_handle, idx, force_idr)?;
        if raw.frame_dropped || raw.avcc_data.is_empty() {
            return Ok(Vec::new());
        }

        let annex_b = avcc_to_annex_b(
            &raw.avcc_data,
            raw.nal_length_size,
            raw.parameter_sets.as_ref(),
        )?;

        Ok(vec![EncodedSlice {
            frame_id: frame.frame_id,
            slice_id: 0,
            slice_count: 1,
            codec: self.config.codec,
            format: BitstreamFormat::AnnexB,
            is_keyframe: raw.is_keyframe,
            is_ltr: raw.is_keyframe,
            capture_ts_us: frame.capture_ts_us,
            encode_done_ts_us: monotonic_now_us(),
            encode_latency_us: raw.encode_latency_us,
            payload: annex_b,
            parameter_sets: raw.parameter_sets,
        }])
    }

    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        self.handle.flush();
        Ok(Vec::new())
    }
}

/// Real Apple Silicon / macOS hardware low-latency video decoder (`VTDecompressionSession`).
pub struct MacVideoToolboxDecoder {
    config: DecodeConfig,
    handle: ffi::VtDecoderHandle,
    configured_ps: Option<ParameterSets>,
}

impl fmt::Debug for MacVideoToolboxDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacVideoToolboxDecoder")
            .field("config", &self.config)
            .field("is_hardware", &self.handle.is_hardware())
            .field("configured", &self.configured_ps.is_some())
            .finish()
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
        let handle =
            ffi::VtDecoderHandle::create(config.codec, config.output_format, config.low_latency)?;
        Ok(Self {
            config,
            handle,
            configured_ps: None,
        })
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

        if avcc_payload.is_empty() {
            return Ok(None);
        }

        let Some((pb, decode_latency_us)) =
            self.handle.decode(&avcc_payload, slice.capture_ts_us)?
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

    fn is_running(&self) -> bool {
        self.handle.is_some()
    }
}
