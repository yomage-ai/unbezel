//! Direct NVIDIA NVENC hardware encoder backend loaded dynamically from `nvEncodeAPI64.dll`.
//!
//! Zero link-time CUDA or NVIDIA Video Codec SDK dependency: `nvEncodeAPI64.dll` is loaded at
//! runtime via `LoadLibraryW` / `GetProcAddress` (`NvEncodeAPIGetMaxSupportedVersion` +
//! `NvEncodeAPICreateInstance`). When the DLL is absent (AMD/Intel/VM hosts) or initialization
//! fails, callers transparently fall back to the Media Foundation hardware MFT backend.
//!
//! All `unsafe` Win32/COM/D3D11/NVENC FFI code is strictly confined to the private `ffi`
//! submodule; everything outside `ffi` is 100% safe Rust.

use crate::error::{HwError, HwResult};
use crate::nalu::{ensure_annex_b_keyframe_parameter_sets, split_annex_b};
use crate::types::{
    BitstreamFormat, EncodeConfig, EncodedSlice, ParameterSets, VideoCodec, monotonic_now_us,
};

use super::ffi::D3d11SurfaceInner;

/// Color subsampling and bit-depth profile for Direct NVENC sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct NvencColorProfile {
    /// `true` selects YUV 4:4:4 (`chromaFormatIDC = 3`) using zero-copy D3D11 BGRA8 input.
    pub(super) chroma_444: bool,
    /// `true` selects 10-bit HEVC (`pixelBitDepthMinus8 = 2`, `DXGI_FORMAT_P010` / 10-bit input).
    pub(super) bit_depth_10: bool,
    /// `true` tags Rec.2020 + SMPTE ST 2084 (PQ) HDR VUI colorimetry.
    pub(super) hdr: bool,
}

/// Encoded access unit output returned by [`DirectNvencBackend`].
#[derive(Debug)]
pub(super) struct NvencEncodedUnit {
    pub(super) payload: Vec<u8>,
    pub(super) encode_latency_us: u64,
    pub(super) is_idr: bool,
    pub(super) is_ltr_marked: bool,
    pub(super) recovery_verified: bool,
}

/// Safe wrapper over a live Direct NVENC D3D11 zero-copy encoding session.
pub(super) struct DirectNvencBackend {
    inner: ffi::NvencSessionInner,
    color_profile: NvencColorProfile,
    slice_count: u8,
}

impl std::fmt::Debug for DirectNvencBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectNvencBackend")
            .field("driver_api_major", &self.inner.driver_api_major())
            .field("driver_api_minor", &self.inner.driver_api_minor())
            .field("input_format", &self.inner.input_format_name())
            .field("slice_count", &self.slice_count)
            .field("ltr_enabled", &self.inner.ltr_enabled())
            .field("rfi_supported", &self.inner.rfi_supported())
            .field("color_profile", &self.color_profile)
            .finish()
    }
}

impl DirectNvencBackend {
    /// Attempts to load `nvEncodeAPI64.dll` and initialize a zero-copy D3D11 NVENC session.
    ///
    /// Returns `Err` cleanly on non-NVIDIA GPUs, missing driver DLLs, unsupported codecs (e.g.
    /// AV1), or driver version mismatches so the caller can fall back to Media Foundation.
    pub(super) fn try_new(
        config: &EncodeConfig,
        color_profile: NvencColorProfile,
    ) -> HwResult<Self> {
        if config.codec == VideoCodec::Av1 {
            return Err(HwError::Unsupported(
                "direct NVENC backend currently targets H.264 and HEVC".to_owned(),
            ));
        }
        if color_profile.bit_depth_10 && config.codec != VideoCodec::Hevc {
            return Err(HwError::Unsupported(
                "10-bit Direct NVENC encoding requires VideoCodec::Hevc".to_owned(),
            ));
        }
        let inner = ffi::NvencSessionInner::create(config, color_profile)?;
        Ok(Self {
            inner,
            color_profile,
            slice_count: config.slice_count.max(1),
        })
    }

    pub(super) const fn color_profile(&self) -> NvencColorProfile {
        self.color_profile
    }

    pub(super) fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
        self.inner.set_bitrate(bitrate_bps)
    }

    pub(super) const fn supports_ltr(&self) -> bool {
        self.inner.ltr_enabled()
    }

    pub(super) const fn max_ltr_slots(&self) -> usize {
        self.inner.max_ltr_slots()
    }

    pub(super) const fn requires_verified_idr(&self) -> bool {
        self.inner.requires_verified_idr()
    }

    pub(super) fn request_intra_refresh(&mut self, refresh_frames: u32) -> bool {
        self.inner.request_intra_refresh(refresh_frames)
    }

    pub(super) fn invalidate_ref_frame(&mut self, timestamp_us: u64) -> HwResult<()> {
        self.inner.invalidate_ref_frame(timestamp_us)
    }

    pub(super) fn encode_texture_or_bgra(
        &mut self,
        d3d_surface: Option<&D3d11SurfaceInner>,
        bgra: Option<&[u8]>,
        timestamp_us: u64,
        force_idr: bool,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Option<NvencEncodedUnit>> {
        self.inner.encode_texture_or_bgra(
            d3d_surface,
            bgra,
            timestamp_us,
            force_idr,
            mark_ltr_slot,
            recover_ltr_slot,
        )
    }

    pub(super) fn flush(&mut self) {
        self.inner.reset_ltr_state();
    }
}

/// Returns `true` when `nal` is a VCL slice NAL unit for H.264 or HEVC.
fn is_vcl_slice_nal(codec: VideoCodec, nal: &[u8]) -> bool {
    if nal.is_empty() {
        return false;
    }
    match codec {
        VideoCodec::H264 => {
            let nal_type = nal[0] & 0x1F;
            matches!(nal_type, 1..=5)
        }
        VideoCodec::Hevc => {
            if nal.len() < 2 {
                return false;
            }
            let nal_type = (nal[0] >> 1) & 0x3F;
            nal_type <= 31
        }
        VideoCodec::Av1 => false,
    }
}

/// Splits an Annex-B encoded access unit into [`EncodedSlice`] items matching multi-slice VCL
/// NALU boundaries when `requested_slices > 1`.
///
/// Ensures keyframe parameter sets (VPS/SPS/PPS) are cached and prepended via
/// [`ensure_annex_b_keyframe_parameter_sets`] before slicing, keeping all leading non-VCL NALUs
/// (VPS/SPS/PPS/SEI) attached to slice `0`.
#[allow(clippy::too_many_arguments)]
pub(super) fn package_annex_b_slices(
    codec: VideoCodec,
    mut payload: Vec<u8>,
    cached_param_sets: &mut Option<ParameterSets>,
    was_forced_keyframe: bool,
    requested_slices: u8,
    frame_id: u64,
    capture_ts_us: u64,
    encode_latency_us: u64,
    is_ltr_marked: bool,
) -> (bool, Vec<EncodedSlice>) {
    let (is_keyframe, parameter_sets) = ensure_annex_b_keyframe_parameter_sets(
        codec,
        &mut payload,
        cached_param_sets,
        was_forced_keyframe,
    );
    let encode_done_ts_us = monotonic_now_us();
    let is_ltr = is_ltr_marked;

    if requested_slices <= 1 || codec == VideoCodec::Av1 {
        return (
            is_keyframe,
            vec![EncodedSlice {
                frame_id,
                slice_id: 0,
                slice_count: 1,
                codec,
                format: BitstreamFormat::AnnexB,
                is_keyframe,
                is_ltr,
                capture_ts_us,
                encode_done_ts_us,
                encode_latency_us,
                payload,
                parameter_sets,
            }],
        );
    }

    let nalus = split_annex_b(&payload);
    let vcl_count = nalus
        .iter()
        .filter(|nal| is_vcl_slice_nal(codec, nal))
        .count();
    if vcl_count <= 1 {
        return (
            is_keyframe,
            vec![EncodedSlice {
                frame_id,
                slice_id: 0,
                slice_count: 1,
                codec,
                format: BitstreamFormat::AnnexB,
                is_keyframe,
                is_ltr,
                capture_ts_us,
                encode_done_ts_us,
                encode_latency_us,
                payload,
                parameter_sets,
            }],
        );
    }

    // Group non-VCL prefix NALUs (AUD/VPS/SPS/PPS/SEI) with VCL slice 0, then emit each
    // subsequent VCL slice (and any trailing SEI/filler attached to it) as its own `EncodedSlice`.
    let max_slices = usize::from(u8::MAX);
    let mut slice_bufs: Vec<Vec<u8>> = Vec::with_capacity(vcl_count.min(max_slices));
    let mut current = Vec::new();
    let mut seen_vcl = 0usize;

    for nal in nalus {
        if is_vcl_slice_nal(codec, nal) {
            if seen_vcl > 0 && slice_bufs.len() + 1 < max_slices {
                slice_bufs.push(std::mem::take(&mut current));
            }
            seen_vcl += 1;
        }
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(nal);
    }
    if !current.is_empty() {
        slice_bufs.push(current);
    }

    let slice_count = u8::try_from(slice_bufs.len()).unwrap_or(u8::MAX).max(1);
    let mut out = Vec::with_capacity(slice_bufs.len());
    for (idx, slice_payload) in slice_bufs.into_iter().enumerate() {
        let slice_id = u8::try_from(idx).unwrap_or(u8::MAX);
        out.push(EncodedSlice {
            frame_id,
            slice_id,
            slice_count,
            codec,
            format: BitstreamFormat::AnnexB,
            is_keyframe,
            is_ltr,
            capture_ts_us,
            encode_done_ts_us,
            encode_latency_us,
            payload: slice_payload,
            parameter_sets: if slice_id == 0 {
                parameter_sets.clone()
            } else {
                None
            },
        });
    }
    (is_keyframe, out)
}

#[allow(unsafe_code)]
mod ffi {
    use std::ffi::c_void;
    use std::mem::{ManuallyDrop, zeroed};
    use std::ptr;
    use std::slice;
    use std::time::Instant;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
        ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
        ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_RATIONAL,
        DXGI_SAMPLE_DESC,
    };
    use windows_core::{GUID, Interface};

    use crate::error::{HwError, HwResult};
    use crate::mf_ltr::{MAX_NVENC_LTR_SLOTS, NvencLtrTracker};
    use crate::types::{EncodeConfig, PixelFormat, VideoCodec};

    use super::{NvencColorProfile, NvencEncodedUnit};
    use crate::win::ffi::{
        D3d11SurfaceInner, create_d3d11_device, ensure_thread_com_initialized, map_win_err,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    // -------------------------------------------------------------------------
    // NVENC API v12.0 / v12.x / v13.x exact C ABI constants, GUIDs, and structs
    // -------------------------------------------------------------------------

    type NvencStatus = u32;

    const NV_ENC_SUCCESS: NvencStatus = 0;
    const NV_ENC_ERR_UNSUPPORTED_PARAM: NvencStatus = 12;
    const NV_ENC_ERR_INVALID_VERSION: NvencStatus = 15;
    const NV_ENC_ERR_NEED_MORE_INPUT: NvencStatus = 17;

    /// Target NVENC API 12.0 (`major = 12, minor = 0`) which NVIDIA drivers guarantee backward
    /// ABI compatibility for across all v12.0, v12.1, v12.2, and v13.x driver releases.
    const NVENC_TARGET_MAJOR: u32 = 12;
    const NVENC_TARGET_MINOR: u32 = 0;
    const NVENC_API_VERSION_12_0: u32 = NVENC_TARGET_MAJOR | (NVENC_TARGET_MINOR << 24);

    const fn nvenc_struct_version(api_ver: u32, struct_ver: u32) -> u32 {
        api_ver | (struct_ver << 16) | (0x7 << 28)
    }

    const fn nvenc_struct_version_ext(api_ver: u32, struct_ver: u32) -> u32 {
        nvenc_struct_version(api_ver, struct_ver) | (1 << 31)
    }

    // Device & resource types
    const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0x0;
    const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0x0;

    // Buffer formats (`NV_ENC_BUFFER_FORMAT`)
    const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
    const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x0001_0000;
    const NV_ENC_BUFFER_FORMAT_ARGB: u32 = 0x0100_0000;
    const NV_ENC_BUFFER_FORMAT_ABGR10: u32 = 0x2000_0000;

    // Tuning info (`NV_ENC_TUNING_INFO`)
    const NV_ENC_TUNING_INFO_LOW_LATENCY: u32 = 2;
    const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;

    // Rate control & multi-pass
    const NV_ENC_PARAMS_RC_VBR: u32 = 0x1;
    const NV_ENC_MULTI_PASS_DISABLED: u32 = 0x0;
    const NV_ENC_TWO_PASS_QUARTER_RESOLUTION: u32 = 0x1;
    const NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME: u32 = 0x1;

    // Picture flags, structs, and types
    const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x02;
    const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x04;
    const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
    const NV_ENC_PIC_TYPE_IDR: u32 = 0x03;

    // Capabilities (`NV_ENC_CAPS`)
    const NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION: u32 = 28;
    const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
    const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
    const NV_ENC_CAPS_NUM_MAX_LTR_FRAMES: u32 = 40;

    // Infinite GOP marker (`NVENC_INFINITE_GOPLENGTH`)
    const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;

    // Codec GUIDs
    const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_values(
        0x6bc8_2762,
        0x4e63,
        0x4ca4,
        [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
    );
    const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_values(
        0x790c_dc88,
        0x4522,
        0x4d7b,
        [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
    );

    // Performance Preset P1 (fastest fallback) & P3 (high-quality low-latency streaming default)
    const NV_ENC_PRESET_P1_GUID: GUID = GUID::from_values(
        0xfc0a_8d3e,
        0x45f8,
        0x4cf8,
        [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
    );
    const NV_ENC_PRESET_P3_GUID: GUID = GUID::from_values(
        0x3685_0110,
        0x3a07,
        0x441f,
        [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
    );

    // Profile GUIDs
    const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: GUID = GUID::from_values(
        0xbfd6_f8e7,
        0x233c,
        0x4341,
        [0x8b, 0x3e, 0x48, 0x18, 0x52, 0x38, 0x03, 0xf4],
    );
    const NV_ENC_H264_PROFILE_HIGH_444_GUID: GUID = GUID::from_values(
        0x7ac6_63cb,
        0xa598,
        0x4960,
        [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
    );
    const NV_ENC_HEVC_PROFILE_MAIN_GUID: GUID = GUID::from_values(
        0xb514_c39a,
        0xb55b,
        0x40fa,
        [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
    );
    const NV_ENC_HEVC_PROFILE_MAIN10_GUID: GUID = GUID::from_values(
        0xfa4d_2b6c,
        0x3a5b,
        0x411a,
        [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
    );
    const NV_ENC_HEVC_PROFILE_FREXT_GUID: GUID = GUID::from_values(
        0x51ec_32b5,
        0x1b4c,
        0x453c,
        [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
    );

    // Entry point function signatures in `nvEncodeAPI64.dll`
    type PfnNvEncodeApiGetMaxSupportedVersion = unsafe extern "system" fn(*mut u32) -> NvencStatus;
    type PfnNvEncodeApiCreateInstance =
        unsafe extern "system" fn(*mut NvEncodeApiFunctionList) -> NvencStatus;

    // Function pointer types in `NV_ENCODE_API_FUNCTION_LIST`
    type PfnNvEncOpenEncodeSessionEx = unsafe extern "system" fn(
        *mut NvEncOpenEncodeSessionExParams,
        *mut *mut c_void,
    ) -> NvencStatus;
    type PfnNvEncGetEncodeCaps =
        unsafe extern "system" fn(*mut c_void, GUID, *mut NvEncCapsParam, *mut i32) -> NvencStatus;
    type PfnNvEncGetEncodePresetConfigEx = unsafe extern "system" fn(
        *mut c_void,
        GUID,
        GUID,
        u32,
        *mut NvEncPresetConfig,
    ) -> NvencStatus;
    type PfnNvEncInitializeEncoder =
        unsafe extern "system" fn(*mut c_void, *mut NvEncInitializeParams) -> NvencStatus;
    type PfnNvEncCreateBitstreamBuffer =
        unsafe extern "system" fn(*mut c_void, *mut NvEncCreateBitstreamBuffer) -> NvencStatus;
    type PfnNvEncDestroyBitstreamBuffer =
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> NvencStatus;
    type PfnNvEncEncodePicture =
        unsafe extern "system" fn(*mut c_void, *mut NvEncPicParams) -> NvencStatus;
    type PfnNvEncLockBitstream =
        unsafe extern "system" fn(*mut c_void, *mut NvEncLockBitstream) -> NvencStatus;
    type PfnNvEncUnlockBitstream =
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> NvencStatus;
    type PfnNvEncMapInputResource =
        unsafe extern "system" fn(*mut c_void, *mut NvEncMapInputResource) -> NvencStatus;
    type PfnNvEncUnmapInputResource =
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> NvencStatus;
    type PfnNvEncDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> NvencStatus;
    type PfnNvEncInvalidateRefFrames = unsafe extern "system" fn(*mut c_void, u64) -> NvencStatus;
    type PfnNvEncRegisterResource =
        unsafe extern "system" fn(*mut c_void, *mut NvEncRegisterResource) -> NvencStatus;
    type PfnNvEncUnregisterResource =
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> NvencStatus;
    type PfnNvEncReconfigureEncoder =
        unsafe extern "system" fn(*mut c_void, *mut NvEncReconfigureParams) -> NvencStatus;

    #[repr(C)]
    struct NvEncodeApiFunctionList {
        version: u32,
        reserved: u32,
        nv_enc_open_encode_session: *const c_void,
        nv_enc_get_encode_guid_count: *const c_void,
        nv_enc_get_encode_profile_guid_count: *const c_void,
        nv_enc_get_encode_profile_guids: *const c_void,
        nv_enc_get_encode_guids: *const c_void,
        nv_enc_get_input_format_count: *const c_void,
        nv_enc_get_input_formats: *const c_void,
        nv_enc_get_encode_caps: Option<PfnNvEncGetEncodeCaps>,
        nv_enc_get_encode_preset_count: *const c_void,
        nv_enc_get_encode_preset_guids: *const c_void,
        nv_enc_get_encode_preset_config: *const c_void,
        nv_enc_initialize_encoder: Option<PfnNvEncInitializeEncoder>,
        nv_enc_create_input_buffer: *const c_void,
        nv_enc_destroy_input_buffer: *const c_void,
        nv_enc_create_bitstream_buffer: Option<PfnNvEncCreateBitstreamBuffer>,
        nv_enc_destroy_bitstream_buffer: Option<PfnNvEncDestroyBitstreamBuffer>,
        nv_enc_encode_picture: Option<PfnNvEncEncodePicture>,
        nv_enc_lock_bitstream: Option<PfnNvEncLockBitstream>,
        nv_enc_unlock_bitstream: Option<PfnNvEncUnlockBitstream>,
        nv_enc_lock_input_buffer: *const c_void,
        nv_enc_unlock_input_buffer: *const c_void,
        nv_enc_get_encode_stats: *const c_void,
        nv_enc_get_sequence_params: *const c_void,
        nv_enc_register_async_event: *const c_void,
        nv_enc_unregister_async_event: *const c_void,
        nv_enc_map_input_resource: Option<PfnNvEncMapInputResource>,
        nv_enc_unmap_input_resource: Option<PfnNvEncUnmapInputResource>,
        nv_enc_destroy_encoder: Option<PfnNvEncDestroyEncoder>,
        nv_enc_invalidate_ref_frames: Option<PfnNvEncInvalidateRefFrames>,
        nv_enc_open_encode_session_ex: Option<PfnNvEncOpenEncodeSessionEx>,
        nv_enc_register_resource: Option<PfnNvEncRegisterResource>,
        nv_enc_unregister_resource: Option<PfnNvEncUnregisterResource>,
        nv_enc_reconfigure_encoder: Option<PfnNvEncReconfigureEncoder>,
        reserved1: *const c_void,
        nv_enc_create_mv_buffer: *const c_void,
        nv_enc_destroy_mv_buffer: *const c_void,
        nv_enc_run_motion_estimation_only: *const c_void,
        nv_enc_get_last_error_string: *const c_void,
        nv_enc_set_io_cuda_streams: *const c_void,
        nv_enc_get_encode_preset_config_ex: Option<PfnNvEncGetEncodePresetConfigEx>,
        nv_enc_get_sequence_param_ex: *const c_void,
        nv_enc_restore_encoder_state: *const c_void,
        nv_enc_lookahead_picture: *const c_void,
        reserved2: [*const c_void; 275],
    }

    #[repr(C)]
    struct NvEncOpenEncodeSessionExParams {
        version: u32,
        device_type: u32,
        device: *mut c_void,
        reserved: *mut c_void,
        api_version: u32,
        reserved1: [u32; 253],
        reserved2: [*mut c_void; 64],
    }

    #[repr(C)]
    struct NvEncCapsParam {
        version: u32,
        caps_to_query: u32,
        reserved: [u32; 62],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncQp {
        inter_p: u32,
        inter_b: u32,
        intra: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncRcParams {
        version: u32,
        rate_control_mode: u32,
        const_qp: NvEncQp,
        average_bit_rate: u32,
        max_bit_rate: u32,
        vbv_buffer_size: u32,
        vbv_initial_delay: u32,
        bitfields: u32,
        min_qp: NvEncQp,
        max_qp: NvEncQp,
        initial_rc_qp: NvEncQp,
        temporal_layer_idx_mask: u32,
        temporal_layer_qp: [u8; 8],
        target_quality: u8,
        target_quality_lsb: u8,
        lookahead_depth: u16,
        low_delay_key_frame_scale: u8,
        y_dc_qp_index_offset: i8,
        u_dc_qp_index_offset: i8,
        v_dc_qp_index_offset: i8,
        qp_map_mode: u32,
        multi_pass: u32,
        alpha_layer_bitrate_ratio: u32,
        cb_qp_index_offset: i8,
        cr_qp_index_offset: i8,
        reserved2: u16,
        reserved: [u32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncVuiParameters {
        overscan_info_present_flag: u32,
        overscan_info: u32,
        video_signal_type_present_flag: u32,
        video_format: u32,
        video_full_range_flag: u32,
        colour_description_present_flag: u32,
        colour_primaries: u32,
        transfer_characteristics: u32,
        colour_matrix: u32,
        chroma_sample_location_flag: u32,
        chroma_sample_location_top: u32,
        chroma_sample_location_bot: u32,
        bitstream_restriction_flag: u32,
        reserved: [u32; 15],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncConfigH264 {
        bitfields: u32,
        level: u32,
        idr_period: u32,
        separate_colour_plane_flag: u32,
        disable_deblocking_filter_idc: u32,
        num_temporal_layers: u32,
        sps_id: u32,
        pps_id: u32,
        adaptive_transform_mode: u32,
        fmo_mode: u32,
        bdirect_mode: u32,
        entropy_coding_mode: u32,
        stereo_mode: u32,
        intra_refresh_period: u32,
        intra_refresh_cnt: u32,
        max_num_ref_frames: u32,
        slice_mode: u32,
        slice_mode_data: u32,
        h264_vui_parameters: NvEncVuiParameters,
        ltr_num_frames: u32,
        ltr_trust_mode: u32,
        chroma_format_idc: u32,
        max_temporal_layers: u32,
        use_bframes_as_ref: u32,
        num_ref_l0: u32,
        num_ref_l1: u32,
        reserved1: [u32; 267],
        reserved2: [*mut c_void; 64],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncConfigHevc {
        level: u32,
        tier: u32,
        min_cu_size: u32,
        max_cu_size: u32,
        bitfields: u32,
        idr_period: u32,
        intra_refresh_period: u32,
        intra_refresh_cnt: u32,
        max_num_ref_frames_in_dpb: u32,
        ltr_num_frames: u32,
        vps_id: u32,
        sps_id: u32,
        pps_id: u32,
        slice_mode: u32,
        slice_mode_data: u32,
        max_temporal_layers_minus1: u32,
        hevc_vui_parameters: NvEncVuiParameters,
        ltr_trust_mode: u32,
        use_bframes_as_ref: u32,
        num_ref_l0: u32,
        num_ref_l1: u32,
        reserved1: [u32; 214],
        reserved2: [*mut c_void; 64],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union NvEncCodecConfig {
        h264_config: NvEncConfigH264,
        hevc_config: NvEncConfigHevc,
        reserved: [u32; 320],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncConfig {
        version: u32,
        profile_guid: GUID,
        gop_length: u32,
        frame_interval_p: i32,
        mono_chrome_encoding: u32,
        frame_field_mode: u32,
        mv_precision: u32,
        rc_params: NvEncRcParams,
        encode_codec_config: NvEncCodecConfig,
        reserved: [u32; 278],
        reserved2: [*mut c_void; 64],
    }

    #[repr(C)]
    struct NvEncPresetConfig {
        version: u32,
        reserved: u32,
        preset_cfg: NvEncConfig,
        reserved1: [u32; 256],
        reserved2: [*mut c_void; 64],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncInitializeParams {
        version: u32,
        encode_guid: GUID,
        preset_guid: GUID,
        encode_width: u32,
        encode_height: u32,
        dar_width: u32,
        dar_height: u32,
        frame_rate_num: u32,
        frame_rate_den: u32,
        enable_encode_async: u32,
        enable_ptd: u32,
        bitfields: u32,
        priv_data_size: u32,
        priv_data: *mut c_void,
        encode_config: *mut NvEncConfig,
        max_encode_width: u32,
        max_encode_height: u32,
        /// Two 16-byte `NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE` structs (32 bytes total).
        max_me_hint_counts_per_block: [u32; 8],
        tuning_info: u32,
        buffer_format: u32,
        reserved: [u32; 287],
        reserved2: [*mut c_void; 64],
    }

    #[repr(C)]
    struct NvEncReconfigureParams {
        version: u32,
        re_init_encode_params: NvEncInitializeParams,
        bitfields: u32,
    }

    #[repr(C)]
    struct NvEncRegisterResource {
        version: u32,
        resource_type: u32,
        width: u32,
        height: u32,
        pitch: u32,
        sub_resource_index: u32,
        resource_to_register: *mut c_void,
        registered_resource: *mut c_void,
        buffer_format: u32,
        reserved1: [u32; 248],
        reserved2: [*mut c_void; 62],
    }

    #[repr(C)]
    struct NvEncMapInputResource {
        version: u32,
        sub_resource_index: u32,
        input_resource: *mut c_void,
        registered_resource: *mut c_void,
        mapped_resource: *mut c_void,
        mapped_buffer_fmt: u32,
        reserved1: [u32; 251],
        reserved2: [*mut c_void; 63],
    }

    #[repr(C)]
    struct NvEncCreateBitstreamBuffer {
        version: u32,
        size: u32,
        memory_heap: u32,
        reserved: u32,
        bitstream_buffer: *mut c_void,
        bitstream_buffer_ptr: *mut c_void,
        reserved1: [u32; 58],
        reserved2: [*mut c_void; 64],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncClockTimestampSet {
        bitfields: u32,
        time_offset: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncTimeCode {
        display_pic_struct: u32,
        clock_timestamp: [NvEncClockTimestampSet; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncPicParamsH264 {
        display_poc_syntax: u32,
        reserved3: u32,
        ref_pic_flag: u32,
        colour_plane_id: u32,
        force_intra_refresh_with_frame_cnt: u32,
        /// Bit 0: constrainedFrame, Bit 1: sliceModeDataUpdate,
        /// Bit 2: ltrMarkFrame, Bit 3: ltrUseFrames.
        bitfields: u32,
        slice_type_data: *mut u8,
        slice_type_array_cnt: u32,
        sei_payload_array_cnt: u32,
        sei_payload_array: *mut c_void,
        slice_mode: u32,
        slice_mode_data: u32,
        ltr_mark_frame_idx: u32,
        ltr_use_frame_bitmap: u32,
        ltr_usage_mode: u32,
        force_intra_slice_count: u32,
        force_intra_slice_idx: *mut u32,
        h264_ext_pic_params: [u32; 32],
        time_code: NvEncTimeCode,
        reserved: [u32; 203],
        reserved2: [*mut c_void; 61],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NvEncPicParamsHevc {
        display_poc_syntax: u32,
        ref_pic_flag: u32,
        temporal_id: u32,
        force_intra_refresh_with_frame_cnt: u32,
        /// Bit 0: constrainedFrame, Bit 1: sliceModeDataUpdate,
        /// Bit 2: ltrMarkFrame, Bit 3: ltrUseFrames.
        bitfields: u32,
        slice_type_data: *mut u8,
        slice_type_array_cnt: u32,
        slice_mode: u32,
        slice_mode_data: u32,
        ltr_mark_frame_idx: u32,
        ltr_use_frame_bitmap: u32,
        ltr_usage_mode: u32,
        sei_payload_array_cnt: u32,
        reserved: u32,
        sei_payload_array: *mut c_void,
        time_code: NvEncTimeCode,
        reserved2: [u32; 237],
        reserved3: [*mut c_void; 61],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union NvEncCodecPicParams {
        h264_pic_params: NvEncPicParamsH264,
        hevc_pic_params: NvEncPicParamsHevc,
        /// Matches `NV_ENC_PIC_PARAMS_AV1` union size (1552 bytes) in API 12.0.
        av1_pad: [u64; 194],
        reserved: [u32; 256],
    }

    #[repr(C)]
    struct NvEncPicParams {
        version: u32,
        input_width: u32,
        input_height: u32,
        input_pitch: u32,
        encode_pic_flags: u32,
        frame_idx: u32,
        input_time_stamp: u64,
        input_duration: u64,
        input_buffer: *mut c_void,
        output_bitstream: *mut c_void,
        completion_event: *mut c_void,
        buffer_fmt: u32,
        picture_struct: u32,
        picture_type: u32,
        codec_pic_params: NvEncCodecPicParams,
        /// Two 16-byte `NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE` structs (32 bytes total).
        me_hint_counts_per_block: [u32; 8],
        me_external_hints: *mut c_void,
        reserved1: [u32; 6],
        reserved2: [*mut c_void; 2],
        qp_delta_map: *mut i8,
        qp_delta_map_size: u32,
        reserved_bit_fields: u32,
        me_hint_ref_pic_dist: [u16; 2],
        alpha_buffer: *mut c_void,
        me_external_sb_hints: *mut c_void,
        me_sb_hints_count: u32,
        reserved3: [u32; 285],
        reserved4: [*mut c_void; 58],
    }

    #[repr(C)]
    struct NvEncLockBitstream {
        version: u32,
        bitfields: u32,
        output_bitstream: *mut c_void,
        slice_offsets: *mut u32,
        frame_idx: u32,
        hw_encode_status: u32,
        num_slices: u32,
        bitstream_size_in_bytes: u32,
        output_time_stamp: u64,
        output_duration: u64,
        bitstream_buffer_ptr: *mut c_void,
        picture_type: u32,
        picture_struct: u32,
        frame_avg_qp: u32,
        frame_satd: u32,
        ltr_frame_idx: u32,
        ltr_frame_bitmap: u32,
        temporal_id: u32,
        reserved: [u32; 12],
        intra_mb_count: u32,
        inter_mb_count: u32,
        average_mv_x: i32,
        average_mv_y: i32,
        alpha_layer_size_in_bytes: u32,
        reserved1: [u32; 218],
        reserved2: [*mut c_void; 64],
    }

    // Compile-time ABI layout & field-offset assertions verified against `nvEncodeAPI.h` v12.0
    // on `x86_64-pc-windows-msvc`.
    const _: () = {
        use std::mem::{offset_of, size_of};

        assert!(size_of::<NvEncRcParams>() == 128);
        assert!(size_of::<NvEncVuiParameters>() == 112);
        assert!(size_of::<NvEncTimeCode>() == 28);
        assert!(size_of::<NvEncConfigH264>() == 1792);
        assert!(size_of::<NvEncConfigHevc>() == 1560);
        assert!(size_of::<NvEncConfig>() == 3584);

        assert!(size_of::<NvEncInitializeParams>() == 1808);
        assert!(offset_of!(NvEncInitializeParams, tuning_info) == 136);
        assert!(offset_of!(NvEncInitializeParams, buffer_format) == 140);
        assert!(size_of::<NvEncReconfigureParams>() == 1824);

        assert!(size_of::<NvEncPicParamsH264>() == 1536);
        assert!(offset_of!(NvEncPicParamsH264, slice_mode) == 48);
        assert!(offset_of!(NvEncPicParamsH264, ltr_mark_frame_idx) == 56);
        assert!(offset_of!(NvEncPicParamsH264, ltr_use_frame_bitmap) == 60);

        assert!(size_of::<NvEncPicParamsHevc>() == 1536);
        assert!(offset_of!(NvEncPicParamsHevc, slice_mode) == 36);
        assert!(offset_of!(NvEncPicParamsHevc, ltr_mark_frame_idx) == 44);
        assert!(offset_of!(NvEncPicParamsHevc, ltr_use_frame_bitmap) == 48);

        assert!(size_of::<NvEncCodecPicParams>() == 1552);
        assert!(size_of::<NvEncPicParams>() == 3360);
        assert!(offset_of!(NvEncPicParams, codec_pic_params) == 80);
        assert!(offset_of!(NvEncPicParams, me_hint_counts_per_block) == 1632);

        assert!(size_of::<NvEncLockBitstream>() == 1544);
    };

    fn map_nvenc_err(ctx: &str, status: NvencStatus) -> HwError {
        HwError::Backend {
            code: status.cast_signed(),
            message: format!("{ctx}: NVENCSTATUS={status}"),
        }
    }

    /// RAII handle to dynamically loaded `nvEncodeAPI64.dll`.
    struct NvencLibrary {
        module: *mut c_void,
    }

    impl NvencLibrary {
        fn load() -> HwResult<Self> {
            // UTF-16LE null-terminated "nvEncodeAPI64.dll"
            const DLL_WIDE: &[u16] = &[
                b'n' as u16,
                b'v' as u16,
                b'E' as u16,
                b'n' as u16,
                b'c' as u16,
                b'o' as u16,
                b'd' as u16,
                b'e' as u16,
                b'A' as u16,
                b'P' as u16,
                b'I' as u16,
                b'6' as u16,
                b'4' as u16,
                b'.' as u16,
                b'd' as u16,
                b'l' as u16,
                b'l' as u16,
                0,
            ];
            // SAFETY: Static null-terminated UTF-16 DLL name passed to Win32 `LoadLibraryW`.
            let module = unsafe { LoadLibraryW(DLL_WIDE.as_ptr()) };
            if module.is_null() {
                return Err(HwError::Unsupported(
                    "nvEncodeAPI64.dll not found on host".to_owned(),
                ));
            }
            Ok(Self { module })
        }

        fn get_proc(&self, name_nul: &'static [u8]) -> HwResult<*const c_void> {
            // SAFETY: `self.module` is a live module handle and `name_nul` is NUL-terminated ASCII.
            let sym = unsafe { GetProcAddress(self.module, name_nul.as_ptr()) };
            if sym.is_null() {
                return Err(HwError::Unsupported(format!(
                    "nvEncodeAPI64.dll missing export {:?}",
                    String::from_utf8_lossy(name_nul)
                )));
            }
            Ok(sym)
        }
    }

    impl Drop for NvencLibrary {
        fn drop(&mut self) {
            if !self.module.is_null() {
                // SAFETY: Paired with `LoadLibraryW`; called only after NVENC encoder destroyed.
                unsafe {
                    let _ = FreeLibrary(self.module);
                }
            }
        }
    }

    /// Negotiated struct version numbers accepted by the installed NVIDIA driver.
    #[derive(Clone, Copy)]
    struct NvencStructVersions {
        api: u32,
        config: u32,
        init_params: u32,
        register_res: u32,
        pic_params: u32,
        lock_bitstream: u32,
    }

    impl NvencStructVersions {
        const fn v12_0_default() -> Self {
            let api = NVENC_API_VERSION_12_0;
            Self {
                api,
                config: nvenc_struct_version_ext(api, 8),
                init_params: nvenc_struct_version_ext(api, 5),
                register_res: nvenc_struct_version(api, 4),
                pic_params: nvenc_struct_version_ext(api, 6),
                lock_bitstream: nvenc_struct_version(api, 2),
            }
        }
    }

    /// Active D3D11 -> NVENC surface format mode.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum NvencInputMode {
        /// D3D11 `ID3D11VideoProcessor` converts BGRA8 -> `DXGI_FORMAT_NV12` (BT.709) in VRAM.
        VpNv12,
        /// D3D11 `ID3D11VideoProcessor` converts BGRA8 -> `DXGI_FORMAT_P010` (10-bit 4:2:0) in VRAM.
        VpP010,
        /// D3D11 `ID3D11VideoProcessor` converts BGRA8 -> `DXGI_FORMAT_R10G10B10A2_UNORM`
        /// (`NV_ENC_BUFFER_FORMAT_ABGR10`) for 10-bit 4:4:4 HEVC.
        VpAbgr10,
        /// Direct `DXGI_FORMAT_B8G8R8A8_UNORM` (`NV_ENC_BUFFER_FORMAT_ARGB`), mandatory for 8-bit
        /// 4:4:4 and zero-VP fallback for 4:2:0.
        DirectBgra,
    }

    impl NvencInputMode {
        const fn dxgi_format(self) -> DXGI_FORMAT {
            match self {
                Self::VpNv12 => DXGI_FORMAT_NV12,
                Self::VpP010 => DXGI_FORMAT_P010,
                Self::VpAbgr10 => DXGI_FORMAT_R10G10B10A2_UNORM,
                Self::DirectBgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            }
        }

        const fn nvenc_buffer_format(self) -> u32 {
            match self {
                Self::VpNv12 => NV_ENC_BUFFER_FORMAT_NV12,
                Self::VpP010 => NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
                Self::VpAbgr10 => NV_ENC_BUFFER_FORMAT_ABGR10,
                Self::DirectBgra => NV_ENC_BUFFER_FORMAT_ARGB,
            }
        }

        const fn name(self) -> &'static str {
            match self {
                Self::VpNv12 => "d3d11_vp_nv12",
                Self::VpP010 => "d3d11_vp_p010",
                Self::VpAbgr10 => "d3d11_vp_abgr10",
                Self::DirectBgra => "d3d11_direct_bgra",
            }
        }
    }

    /// Optional GPU BGRA -> NV12/P010 `ID3D11VideoProcessor` converter for Direct NVENC ring slots.
    struct NvencGpuVp {
        bgra_upload_view: ID3D11VideoProcessorInputView,
        bgra_upload_tex: ID3D11Texture2D,
        processor: ID3D11VideoProcessor,
        enumerator: ID3D11VideoProcessorEnumerator,
        video_ctx: ID3D11VideoContext,
        video_device: ID3D11VideoDevice,
    }

    impl NvencGpuVp {
        fn create_bgra_upload_input(
            device: &ID3D11Device,
            video_device: &ID3D11VideoDevice,
            enumerator: &ID3D11VideoProcessorEnumerator,
            width: u32,
            height: u32,
        ) -> HwResult<(ID3D11Texture2D, ID3D11VideoProcessorInputView)> {
            let mut last_err = None;
            for bind_flags in [0u32, D3D11_BIND_SHADER_RESOURCE.0 as u32] {
                let bgra_desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: bind_flags,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                // SAFETY: Valid descriptor on `device`.
                let res = unsafe {
                    device.CreateTexture2D(&raw const bgra_desc, None, Some(&raw mut tex))
                };
                let Ok(()) = res else {
                    last_err = res.err().map(|e| map_win_err("NVENC BGRA upload tex", &e));
                    continue;
                };
                let Some(tex) = tex else {
                    continue;
                };
                let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut view: Option<ID3D11VideoProcessorInputView> = None;
                // SAFETY: Valid BGRA texture and input view descriptor.
                let iv_res = unsafe {
                    video_device.CreateVideoProcessorInputView(
                        &tex,
                        enumerator,
                        &raw const iv_desc,
                        Some(&raw mut view),
                    )
                };
                if let (Ok(()), Some(view)) = (iv_res, view) {
                    return Ok((tex, view));
                }
            }
            Err(last_err.unwrap_or_else(|| {
                HwError::Surface("NVENC GPU VP BGRA upload view creation failed".to_owned())
            }))
        }

        fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            width: u32,
            height: u32,
            fps: u32,
            output_is_rgb: bool,
            hdr: bool,
        ) -> HwResult<Self> {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| map_win_err("NVENC ID3D11Device -> ID3D11VideoDevice", &e))?;
            let video_ctx: ID3D11VideoContext = context
                .cast()
                .map_err(|e| map_win_err("NVENC ID3D11DeviceContext -> ID3D11VideoContext", &e))?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1),
                    Denominator: 1,
                },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };

            // SAFETY: Valid D3D11 video processor content descriptor.
            let enumerator =
                unsafe { video_device.CreateVideoProcessorEnumerator(&raw const content_desc) }
                    .map_err(|e| map_win_err("NVENC CreateVideoProcessorEnumerator", &e))?;
            // SAFETY: Creates video processor index 0.
            let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| map_win_err("NVENC CreateVideoProcessor", &e))?;

            // Input is always full-range RGB BGRA8; output is full-range RGB for `R10G10B10A2`
            // (`VpAbgr10`) or studio-range YCbCr BT.709 for `NV12`/`P010`.
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
            let out_cs = if output_is_rgb {
                D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 }
            } else {
                D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                }
            };
            // SAFETY: Valid processor and color space structs; disable GPU driver auto-processing
            // filters so NVENC video colorimetry matches lossless desktop tiles 1:1.
            unsafe {
                video_ctx.VideoProcessorSetStreamColorSpace(&processor, 0, &raw const in_cs);
                video_ctx.VideoProcessorSetOutputColorSpace(&processor, &raw const out_cs);
                video_ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            }
            if hdr && let Ok(video_ctx1) = video_ctx.cast::<ID3D11VideoContext1>() {
                let hdr_out_cs = if output_is_rgb {
                    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                } else {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020
                };
                // SAFETY: Configures Rec.2020 PQ output colorimetry on D3D11.1+ drivers.
                unsafe {
                    video_ctx1.VideoProcessorSetStreamColorSpace1(
                        &processor,
                        0,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                    video_ctx1.VideoProcessorSetOutputColorSpace1(&processor, hdr_out_cs);
                }
            }

            let (bgra_upload_tex, bgra_upload_view) =
                Self::create_bgra_upload_input(device, &video_device, &enumerator, width, height)?;
            Ok(Self {
                bgra_upload_view,
                bgra_upload_tex,
                processor,
                enumerator,
                video_ctx,
                video_device,
            })
        }

        fn create_output_view(
            &self,
            texture: &ID3D11Texture2D,
        ) -> HwResult<ID3D11VideoProcessorOutputView> {
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: Valid texture, enumerator, and output view descriptor.
            unsafe {
                self.video_device.CreateVideoProcessorOutputView(
                    texture,
                    &self.enumerator,
                    &raw const ov_desc,
                    Some(&raw mut ov),
                )
            }
            .map_err(|e| map_win_err("NVENC CreateVideoProcessorOutputView", &e))?;
            ov.ok_or_else(|| HwError::Surface("NVENC VP output view returned null".to_owned()))
        }

        fn blt(
            &self,
            input_view: &ID3D11VideoProcessorInputView,
            output_view: &ID3D11VideoProcessorOutputView,
        ) -> HwResult<()> {
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input_view.clone())),
                ..D3D11_VIDEO_PROCESSOR_STREAM::default()
            };
            // SAFETY: Valid processor, output view, and single enabled stream.
            let res = unsafe {
                self.video_ctx.VideoProcessorBlt(
                    &self.processor,
                    output_view,
                    0,
                    slice::from_ref(&stream),
                )
            };
            // SAFETY: Unconditionally drop cloned COM pointer inside `ManuallyDrop`.
            let _ = unsafe { ManuallyDrop::take(&mut stream.pInputSurface) };
            res.map_err(|e| map_win_err("NVENC VideoProcessorBlt", &e))
        }
    }

    /// Pre-registered persistent D3D11 texture slot in the NVENC ring buffer.
    struct NvencInputSlot {
        output_view: Option<ID3D11VideoProcessorOutputView>,
        texture: ID3D11Texture2D,
        registered_ptr: *mut c_void,
    }

    /// RAII guard ensuring `nvEncUnmapInputResource` runs even on early error return.
    struct MappedInputGuard {
        unmap_fn: PfnNvEncUnmapInputResource,
        encoder: *mut c_void,
        mapped: *mut c_void,
    }

    impl Drop for MappedInputGuard {
        fn drop(&mut self) {
            if !self.mapped.is_null() {
                // SAFETY: Balanced against successful `nvEncMapInputResource`.
                let _ = unsafe { (self.unmap_fn)(self.encoder, self.mapped) };
            }
        }
    }

    /// RAII guard ensuring `nvEncUnlockBitstream` runs even on early error return.
    struct LockedBitstreamGuard {
        unlock_fn: PfnNvEncUnlockBitstream,
        encoder: *mut c_void,
        bitstream_buf: *mut c_void,
    }

    impl Drop for LockedBitstreamGuard {
        fn drop(&mut self) {
            if !self.bitstream_buf.is_null() {
                // SAFETY: Balanced against successful `nvEncLockBitstream`.
                let _ = unsafe { (self.unlock_fn)(self.encoder, self.bitstream_buf) };
            }
        }
    }

    /// Fixed-capacity ring of recently encoded timestamps for Reference Frame Invalidation (RFI).
    const RECENT_TS_CAPACITY: usize = 32;

    pub(super) struct NvencSessionInner {
        // Explicit drop order:
        // 1. `Drop::drop` destroys bitstream buffer, unregisters input resources, and calls
        //    `nvEncDestroyEncoder` BEFORE any D3D11 objects or `NvencLibrary` drop.
        // 2. Then Rust drops `input_slots`, `vp`, `context`, `device`, and finally `_lib`.
        fns: NvEncodeApiFunctionList,
        encoder: *mut c_void,
        bitstream_buf: *mut c_void,
        input_slots: Vec<NvencInputSlot>,
        vp: Option<NvencGpuVp>,
        context: ID3D11DeviceContext,
        device: ID3D11Device,
        _lib: NvencLibrary,

        versions: NvencStructVersions,
        driver_api_major: u32,
        driver_api_minor: u32,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        slice_count: u8,
        input_mode: NvencInputMode,
        next_slot: usize,
        frame_idx: u32,

        // Stored init/config structs so `nvEncReconfigureEncoder` can update bitrate cleanly.
        init_params: NvEncInitializeParams,
        encode_config: Box<NvEncConfig>,

        // LTR / Reference Frame Invalidation & Intra-Refresh state.
        ltr: NvencLtrTracker,
        rfi_supported: bool,
        intra_refresh_enabled: bool,
        pending_intra_refresh_frames: u32,
        recent_timestamps: [u64; RECENT_TS_CAPACITY],
        recent_ts_len: usize,
        recent_ts_head: usize,
        last_submitted_ts: u64,

        // Reusable CPU readback scratch when an unshared non-BGRA/D3D surface is supplied.
        bgra_scratch: Vec<u8>,
    }

    // SAFETY: Unique ownership; all mutating methods require `&mut self`, D3D11 multithread
    // protection is enabled on `device`, and `nvEncodeAPI64.dll` sessions are safe to move across
    // threads when externally synchronized (`&mut self`).
    unsafe impl Send for NvencSessionInner {}

    impl Drop for NvencSessionInner {
        fn drop(&mut self) {
            if !self.encoder.is_null() {
                if !self.bitstream_buf.is_null()
                    && let Some(destroy_bs) = self.fns.nv_enc_destroy_bitstream_buffer
                {
                    // SAFETY: Releases bitstream buffer owned by `self.encoder`.
                    let _ = unsafe { destroy_bs(self.encoder, self.bitstream_buf) };
                    self.bitstream_buf = ptr::null_mut();
                }
                if let Some(unreg) = self.fns.nv_enc_unregister_resource {
                    for slot in &mut self.input_slots {
                        if !slot.registered_ptr.is_null() {
                            // SAFETY: Unregisters pre-registered D3D11 texture before encoder teardown.
                            let _ = unsafe { unreg(self.encoder, slot.registered_ptr) };
                            slot.registered_ptr = ptr::null_mut();
                        }
                    }
                }
                if let Some(destroy_enc) = self.fns.nv_enc_destroy_encoder {
                    // SAFETY: Destroys NVENC session before D3D11 device & DLL unload.
                    let _ = unsafe { destroy_enc(self.encoder) };
                    self.encoder = ptr::null_mut();
                }
            }
        }
    }

    impl NvencSessionInner {
        pub(super) const fn driver_api_major(&self) -> u32 {
            self.driver_api_major
        }

        pub(super) const fn driver_api_minor(&self) -> u32 {
            self.driver_api_minor
        }

        pub(super) const fn input_format_name(&self) -> &'static str {
            self.input_mode.name()
        }

        pub(super) const fn ltr_enabled(&self) -> bool {
            self.ltr.supports_ltr()
        }

        pub(super) const fn max_ltr_slots(&self) -> usize {
            self.ltr.max_ltr_slots()
        }

        pub(super) const fn requires_verified_idr(&self) -> bool {
            self.ltr.requires_verified_idr()
        }

        pub(super) fn request_intra_refresh(&mut self, refresh_frames: u32) -> bool {
            if self.intra_refresh_enabled && refresh_frames > 0 {
                self.pending_intra_refresh_frames = refresh_frames.clamp(2, 30);
                true
            } else {
                false
            }
        }

        pub(super) const fn rfi_supported(&self) -> bool {
            self.rfi_supported
        }

        fn query_cap(
            fns: &NvEncodeApiFunctionList,
            encoder: *mut c_void,
            codec_guid: GUID,
            api_ver: u32,
            cap: u32,
        ) -> i32 {
            let Some(get_caps) = fns.nv_enc_get_encode_caps else {
                return 0;
            };
            // SAFETY: Plain C POD struct with zeroed reserved fields.
            let mut param: NvEncCapsParam = unsafe { zeroed() };
            param.version = nvenc_struct_version(api_ver, 1);
            param.caps_to_query = cap;
            let mut val = 0i32;
            // SAFETY: Valid encoder handle, cap descriptor, and output integer pointer.
            let status = unsafe { get_caps(encoder, codec_guid, &raw mut param, &raw mut val) };
            if status == NV_ENC_SUCCESS { val } else { 0 }
        }

        fn fetch_preset_config_for(
            fns: &NvEncodeApiFunctionList,
            encoder: *mut c_void,
            codec_guid: GUID,
            api_ver: u32,
            preset_guid: GUID,
            tuning_info: u32,
        ) -> HwResult<(NvEncConfig, u32)> {
            let get_preset_ex = fns.nv_enc_get_encode_preset_config_ex.ok_or_else(|| {
                HwError::Unsupported("NVENC driver lacks nvEncGetEncodePresetConfigEx".to_owned())
            })?;

            let mut last_status = NV_ENC_ERR_INVALID_VERSION;
            // Try canonical v12.0/12.1 (preset=4, config=8), v11/12.0 alt (4, 7), and v12.2+ (5, 9).
            for (preset_v, cfg_v) in [(4u32, 8u32), (4u32, 7u32), (5u32, 9u32), (5u32, 8u32)] {
                // SAFETY: Plain C POD struct initialized to all zeroes.
                let mut preset_cfg: NvEncPresetConfig = unsafe { zeroed() };
                preset_cfg.version = nvenc_struct_version_ext(api_ver, preset_v);
                preset_cfg.preset_cfg.version = nvenc_struct_version_ext(api_ver, cfg_v);
                // SAFETY: Calls `nvEncGetEncodePresetConfigEx` for candidate preset + tuning info.
                let status = unsafe {
                    get_preset_ex(
                        encoder,
                        codec_guid,
                        preset_guid,
                        tuning_info,
                        &raw mut preset_cfg,
                    )
                };
                if status == NV_ENC_SUCCESS {
                    return Ok((
                        preset_cfg.preset_cfg,
                        nvenc_struct_version_ext(api_ver, cfg_v),
                    ));
                }
                last_status = status;
                if status != NV_ENC_ERR_INVALID_VERSION {
                    break;
                }
            }
            Err(map_nvenc_err("nvEncGetEncodePresetConfigEx", last_status))
        }

        fn configure_vui(vui: &mut NvEncVuiParameters, hdr: bool) {
            vui.video_signal_type_present_flag = 1;
            vui.video_format = 5; // Unspecified
            vui.video_full_range_flag = 0; // Studio / limited range (BT.709 / Rec.2020)
            vui.colour_description_present_flag = 1;
            if hdr {
                vui.colour_primaries = 9; // ITU-R BT.2020
                vui.transfer_characteristics = 16; // SMPTE ST 2084 (PQ)
                vui.colour_matrix = 9; // BT.2020 non-constant luminance
            } else {
                vui.colour_primaries = 1; // ITU-R BT.709
                vui.transfer_characteristics = 1; // ITU-R BT.709
                vui.colour_matrix = 1; // ITU-R BT.709
            }
        }

        #[allow(clippy::too_many_lines)]
        fn apply_encoder_config(
            encode_config: &mut NvEncConfig,
            config: &EncodeConfig,
            color_profile: NvencColorProfile,
            ltr_num_frames: u32,
            enhanced_quality: bool,
        ) {
            // Zero B-frames (`frameIntervalP = 1`), progressive frame mode, zero look-ahead,
            // low-latency VBR (`max_bit_rate = 1.5x`) with 3-frame VBV, and optional quarter-res
            // two-pass + Spatial AQ (`enhanced_quality = true`).
            encode_config.gop_length = if config.max_keyframe_interval == 0 {
                NVENC_INFINITE_GOPLENGTH
            } else {
                config.max_keyframe_interval
            };
            encode_config.frame_interval_p = 1;
            encode_config.frame_field_mode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;

            let rc = &mut encode_config.rc_params;
            rc.rate_control_mode = NV_ENC_PARAMS_RC_VBR;
            rc.average_bit_rate = config.bitrate_bps;
            rc.max_bit_rate = config.bitrate_bps.saturating_mul(3) / 2;
            let frame_vbv = (config.bitrate_bps / config.fps.max(1)).max(16_384);
            rc.vbv_buffer_size = frame_vbv.saturating_mul(3);
            rc.vbv_initial_delay = frame_vbv.saturating_mul(2);
            rc.lookahead_depth = 0;
            // Clear `enableLookahead` (bit 5), set `zeroReorderDelay` (bit 9).
            rc.bitfields &= !(1u32 << 5);
            rc.bitfields |= 1u32 << 9;
            if enhanced_quality {
                rc.multi_pass = NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
                // Enable Spatial AQ (`enableAQ` bit 3, `aqStrength` bits 12..15 = 8).
                rc.bitfields &= !(0xFu32 << 12);
                rc.bitfields |= (1u32 << 3) | (8u32 << 12);
            } else {
                rc.multi_pass = NV_ENC_MULTI_PASS_DISABLED;
                rc.bitfields &= !(1u32 << 3);
                rc.bitfields &= !(0xFu32 << 12);
            }

            let slice_count = u32::from(config.slice_count.max(1));
            let enable_ltr = ltr_num_frames > 0;

            match config.codec {
                VideoCodec::H264 => {
                    encode_config.profile_guid = if color_profile.chroma_444 {
                        NV_ENC_H264_PROFILE_HIGH_444_GUID
                    } else {
                        NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID
                    };
                    // SAFETY: Selecting active H.264 union member matching `NV_ENC_CODEC_H264_GUID`.
                    let h264 = unsafe { &mut encode_config.encode_codec_config.h264_config };
                    h264.idr_period = encode_config.gop_length;
                    // `repeatSPSPPS` = bit 12; `enableIntraRefresh` = bit 10; `enableLTR` = bit 14;
                    // clear `disableSPSPPS` (bit 7).
                    h264.bitfields &= !(1u32 << 7);
                    h264.bitfields |= 1u32 << 12;
                    if config.intra_refresh {
                        // On-demand intra-refresh only (`intra_refresh_period = INFINITE`): never
                        // run periodic 1-second intra-refresh sweeps on clean frames, while still
                        // allowing `request_intra_refresh()` to clear packet-loss corruption.
                        h264.bitfields |= 1u32 << 10;
                        h264.intra_refresh_period = NVENC_INFINITE_GOPLENGTH;
                        h264.intra_refresh_cnt = 5;
                    }
                    if enable_ltr {
                        h264.bitfields |= 1u32 << 14;
                        h264.ltr_num_frames = ltr_num_frames;
                        h264.ltr_trust_mode = 0;
                        h264.max_num_ref_frames = h264.max_num_ref_frames.max(ltr_num_frames + 2);
                    }
                    h264.chroma_format_idc = if color_profile.chroma_444 { 3 } else { 1 };
                    if slice_count > 1 {
                        // `sliceMode = 3`: fixed number of slices per picture (`sliceModeData = N`).
                        h264.slice_mode = 3;
                        h264.slice_mode_data = slice_count;
                    } else {
                        h264.slice_mode = 0;
                        h264.slice_mode_data = 0;
                    }
                    Self::configure_vui(&mut h264.h264_vui_parameters, color_profile.hdr);
                }
                VideoCodec::Hevc => {
                    encode_config.profile_guid = if color_profile.chroma_444 {
                        NV_ENC_HEVC_PROFILE_FREXT_GUID
                    } else if color_profile.bit_depth_10 {
                        NV_ENC_HEVC_PROFILE_MAIN10_GUID
                    } else {
                        NV_ENC_HEVC_PROFILE_MAIN_GUID
                    };
                    // SAFETY: Selecting active HEVC union member matching `NV_ENC_CODEC_HEVC_GUID`.
                    let hevc = unsafe { &mut encode_config.encode_codec_config.hevc_config };
                    hevc.idr_period = encode_config.gop_length;
                    // HEVC bitfield layout:
                    // bit 5: enableLTR, bit 6: disableSPSPPS, bit 7: repeatSPSPPS,
                    // bit 8: enableIntraRefresh, bits 9..=10: chromaFormatIDC,
                    // bits 11..=13: pixelBitDepthMinus8.
                    hevc.bitfields &= !(1u32 << 6); // ensure SPS/PPS/VPS enabled
                    hevc.bitfields |= 1u32 << 7; // repeatSPSPPS on every IDR
                    let chroma_idc: u32 = if color_profile.chroma_444 { 3 } else { 1 };
                    let bit_depth_minus8: u32 = if color_profile.bit_depth_10 { 2 } else { 0 };
                    hevc.bitfields = (hevc.bitfields & !(0x3 << 9)) | ((chroma_idc & 0x3) << 9);
                    hevc.bitfields =
                        (hevc.bitfields & !(0x7 << 11)) | ((bit_depth_minus8 & 0x7) << 11);
                    if config.intra_refresh {
                        hevc.bitfields |= 1u32 << 8;
                        hevc.intra_refresh_period = NVENC_INFINITE_GOPLENGTH;
                        hevc.intra_refresh_cnt = 5;
                    }
                    if enable_ltr {
                        hevc.bitfields |= 1u32 << 5;
                        hevc.ltr_num_frames = ltr_num_frames;
                        hevc.ltr_trust_mode = 0;
                        hevc.max_num_ref_frames_in_dpb =
                            hevc.max_num_ref_frames_in_dpb.max(ltr_num_frames + 2);
                    }
                    if slice_count > 1 {
                        hevc.slice_mode = 3;
                        hevc.slice_mode_data = slice_count;
                    } else {
                        hevc.slice_mode = 0;
                        hevc.slice_mode_data = 0;
                    }
                    Self::configure_vui(&mut hevc.hevc_vui_parameters, color_profile.hdr);
                }
                VideoCodec::Av1 => {}
            }
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn create(
            config: &EncodeConfig,
            color_profile: NvencColorProfile,
        ) -> HwResult<Self> {
            ensure_thread_com_initialized();
            let lib = NvencLibrary::load()?;

            // Resolve dynamic NVENC entry points (zero link-time SDK dependency).
            let max_ver_ptr = lib.get_proc(b"NvEncodeAPIGetMaxSupportedVersion\0")?;
            let create_inst_ptr = lib.get_proc(b"NvEncodeAPICreateInstance\0")?;
            // SAFETY: Exported symbol signatures match NVIDIA `nvEncodeAPI.h`.
            let get_max_ver: PfnNvEncodeApiGetMaxSupportedVersion =
                unsafe { std::mem::transmute(max_ver_ptr) };
            let create_instance: PfnNvEncodeApiCreateInstance =
                unsafe { std::mem::transmute(create_inst_ptr) };

            let mut packed_max_ver = 0u32;
            // SAFETY: Valid out-pointer passed to `NvEncodeAPIGetMaxSupportedVersion`.
            let status = unsafe { get_max_ver(&raw mut packed_max_ver) };
            if status != NV_ENC_SUCCESS {
                return Err(map_nvenc_err("NvEncodeAPIGetMaxSupportedVersion", status));
            }
            let driver_api_major = packed_max_ver >> 4;
            let driver_api_minor = packed_max_ver & 0x0F;
            if driver_api_major < NVENC_TARGET_MAJOR {
                return Err(HwError::Unsupported(format!(
                    "NVENC driver API {driver_api_major}.{driver_api_minor} is older than required {NVENC_TARGET_MAJOR}.0"
                )));
            }

            let mut versions = NvencStructVersions::v12_0_default();

            // SAFETY: Zero-initialized function table populated by `NvEncodeAPICreateInstance`.
            let mut fns: NvEncodeApiFunctionList = unsafe { zeroed() };
            fns.version = nvenc_struct_version(versions.api, 2);
            let status = unsafe { create_instance(&raw mut fns) };
            if status != NV_ENC_SUCCESS {
                return Err(map_nvenc_err("NvEncodeAPICreateInstance", status));
            }

            let open_ex = fns
                .nv_enc_open_encode_session_ex
                .ok_or_else(|| HwError::Unsupported("missing nvEncOpenEncodeSessionEx".into()))?;
            let init_enc = fns
                .nv_enc_initialize_encoder
                .ok_or_else(|| HwError::Unsupported("missing nvEncInitializeEncoder".into()))?;
            let create_bs = fns
                .nv_enc_create_bitstream_buffer
                .ok_or_else(|| HwError::Unsupported("missing nvEncCreateBitstreamBuffer".into()))?;
            let register_res = fns
                .nv_enc_register_resource
                .ok_or_else(|| HwError::Unsupported("missing nvEncRegisterResource".into()))?;

            let (device, context, _luid) = create_d3d11_device()?;

            // Open NVENC session directly on our D3D11 hardware device.
            // SAFETY: Zero-initialized session params with valid `ID3D11Device` raw pointer.
            let mut open_params: NvEncOpenEncodeSessionExParams = unsafe { zeroed() };
            open_params.version = nvenc_struct_version(versions.api, 1);
            open_params.device_type = NV_ENC_DEVICE_TYPE_DIRECTX;
            open_params.device = device.as_raw();
            open_params.api_version = versions.api;

            let mut encoder: *mut c_void = ptr::null_mut();
            // SAFETY: Opens NVENC D3D11 session; immediately placed inside `Self` (or destroyed on error).
            let status = unsafe { open_ex(&raw mut open_params, &raw mut encoder) };
            if status != NV_ENC_SUCCESS || encoder.is_null() {
                return Err(map_nvenc_err("nvEncOpenEncodeSessionEx(DIRECTX)", status));
            }

            // Construct a partially initialized `Self` immediately so ANY `?` error below triggers
            // `Drop`, guaranteeing zero leaked NVENC sessions, bitstream buffers, or registrations.
            let mut session = Self {
                fns,
                encoder,
                bitstream_buf: ptr::null_mut(),
                input_slots: Vec::new(),
                vp: None,
                context,
                device,
                _lib: lib,
                versions,
                driver_api_major,
                driver_api_minor,
                codec: config.codec,
                width: config.width,
                height: config.height,
                fps: config.fps,
                slice_count: config.slice_count.max(1),
                input_mode: NvencInputMode::DirectBgra,
                next_slot: 0,
                frame_idx: 0,
                // SAFETY: Zeroed POD structs populated before `nvEncInitializeEncoder`.
                init_params: unsafe { zeroed() },
                encode_config: Box::new(unsafe { zeroed() }),
                ltr: NvencLtrTracker::new(0),
                rfi_supported: false,
                intra_refresh_enabled: config.intra_refresh,
                pending_intra_refresh_frames: 0,
                recent_timestamps: [0; RECENT_TS_CAPACITY],
                recent_ts_len: 0,
                recent_ts_head: 0,
                last_submitted_ts: 0,
                bgra_scratch: Vec::new(),
            };

            let codec_guid = match config.codec {
                VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
                VideoCodec::Hevc => NV_ENC_CODEC_HEVC_GUID,
                VideoCodec::Av1 => {
                    return Err(HwError::Unsupported(
                        "AV1 not enabled on Direct NVENC".into(),
                    ));
                }
            };

            // Check hardware capability bits for 4:4:4, 10-bit, LTR, and RFI.
            if color_profile.chroma_444
                && Self::query_cap(
                    &session.fns,
                    session.encoder,
                    codec_guid,
                    versions.api,
                    NV_ENC_CAPS_SUPPORT_YUV444_ENCODE,
                ) == 0
            {
                return Err(HwError::Unsupported(
                    "NVIDIA GPU does not support hardware YUV 4:4:4 encoding for this codec"
                        .to_owned(),
                ));
            }
            if color_profile.bit_depth_10
                && Self::query_cap(
                    &session.fns,
                    session.encoder,
                    codec_guid,
                    versions.api,
                    NV_ENC_CAPS_SUPPORT_10BIT_ENCODE,
                ) == 0
            {
                return Err(HwError::Unsupported(
                    "NVIDIA GPU does not support hardware 10-bit HEVC encoding".to_owned(),
                ));
            }

            let max_ltr = Self::query_cap(
                &session.fns,
                session.encoder,
                codec_guid,
                versions.api,
                NV_ENC_CAPS_NUM_MAX_LTR_FRAMES,
            );
            let ltr_num_frames = if max_ltr > 0 {
                (max_ltr as u32).min(MAX_NVENC_LTR_SLOTS as u32)
            } else {
                0
            };
            session.ltr = NvencLtrTracker::new(ltr_num_frames);
            session.rfi_supported = Self::query_cap(
                &session.fns,
                session.encoder,
                codec_guid,
                versions.api,
                NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION,
            ) != 0;

            // Choose D3D11 zero-copy surface mode:
            // - 10-bit 4:4:4 -> D3D11 VideoProcessor BGRA8 -> R10G10B10A2 (`NV_ENC_BUFFER_FORMAT_ABGR10`)
            // - 8-bit 4:4:4 -> Direct BGRA8 (`NV_ENC_BUFFER_FORMAT_ARGB`), preserving full 4:4:4 chroma
            // - 10-bit 4:2:0 -> D3D11 VideoProcessor BGRA8 -> P010 (`NV_ENC_BUFFER_FORMAT_YUV420_10BIT`)
            // - 8-bit 4:2:0 -> D3D11 VideoProcessor BGRA8 -> NV12 (BT.709), fallback Direct BGRA8
            let (input_mode, vp) = if color_profile.chroma_444 && color_profile.bit_depth_10 {
                let gpu_vp = NvencGpuVp::new(
                    &session.device,
                    &session.context,
                    config.width,
                    config.height,
                    config.fps,
                    true,
                    color_profile.hdr,
                )?;
                (NvencInputMode::VpAbgr10, Some(gpu_vp))
            } else if color_profile.chroma_444 {
                (NvencInputMode::DirectBgra, None)
            } else if color_profile.bit_depth_10 {
                let gpu_vp = NvencGpuVp::new(
                    &session.device,
                    &session.context,
                    config.width,
                    config.height,
                    config.fps,
                    false,
                    color_profile.hdr,
                )?;
                (NvencInputMode::VpP010, Some(gpu_vp))
            } else {
                match NvencGpuVp::new(
                    &session.device,
                    &session.context,
                    config.width,
                    config.height,
                    config.fps,
                    false,
                    color_profile.hdr,
                ) {
                    Ok(gpu_vp) => (NvencInputMode::VpNv12, Some(gpu_vp)),
                    Err(_) => (NvencInputMode::DirectBgra, None),
                }
            };
            session.input_mode = input_mode;
            session.vp = vp;

            // Progressively initialize NVENC: prefer P3 + LOW_LATENCY + quarter-res 2-pass + AQ,
            // degrading cleanly to P3 without 2-pass/AQ and finally P1 + ULTRA_LOW_LATENCY if the
            // GPU/driver rejects advanced RC features during `nvEncInitializeEncoder`.
            let init_profiles = [
                (NV_ENC_PRESET_P3_GUID, NV_ENC_TUNING_INFO_LOW_LATENCY, true),
                (NV_ENC_PRESET_P3_GUID, NV_ENC_TUNING_INFO_LOW_LATENCY, false),
                (
                    NV_ENC_PRESET_P1_GUID,
                    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                    false,
                ),
            ];
            let mut initialized = false;
            let mut last_init_err: Option<HwError> = None;
            for (preset_guid, tuning_info, enhanced_quality) in init_profiles {
                let (mut preset_cfg, accepted_cfg_ver) = match Self::fetch_preset_config_for(
                    &session.fns,
                    session.encoder,
                    codec_guid,
                    versions.api,
                    preset_guid,
                    tuning_info,
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        last_init_err = Some(e);
                        continue;
                    }
                };
                versions.config = accepted_cfg_ver;
                preset_cfg.version = accepted_cfg_ver;
                Self::apply_encoder_config(
                    &mut preset_cfg,
                    config,
                    color_profile,
                    ltr_num_frames,
                    enhanced_quality,
                );
                *session.encode_config = preset_cfg;

                session.init_params.encode_guid = codec_guid;
                session.init_params.preset_guid = preset_guid;
                session.init_params.encode_width = config.width;
                session.init_params.encode_height = config.height;
                session.init_params.dar_width = config.width;
                session.init_params.dar_height = config.height;
                session.init_params.frame_rate_num = config.fps.max(1);
                session.init_params.frame_rate_den = 1;
                session.init_params.enable_encode_async = 0;
                session.init_params.enable_ptd = 1;
                session.init_params.max_encode_width = config.width;
                session.init_params.max_encode_height = config.height;
                session.init_params.tuning_info = tuning_info;
                session.init_params.buffer_format = input_mode.nvenc_buffer_format();
                session.init_params.encode_config = ptr::from_mut(session.encode_config.as_mut());

                let mut init_status = NV_ENC_ERR_INVALID_VERSION;
                for init_v in [5u32, 6u32, 7u32] {
                    let ver = nvenc_struct_version_ext(versions.api, init_v);
                    session.init_params.version = ver;
                    // SAFETY: Valid encoder handle and fully populated `NV_ENC_INITIALIZE_PARAMS`.
                    init_status =
                        unsafe { init_enc(session.encoder, &raw mut session.init_params) };
                    if init_status == NV_ENC_SUCCESS {
                        versions.init_params = ver;
                        initialized = true;
                        break;
                    }
                    if init_status != NV_ENC_ERR_INVALID_VERSION {
                        break;
                    }
                }
                if initialized {
                    break;
                }
                last_init_err = Some(map_nvenc_err("nvEncInitializeEncoder", init_status));
            }
            if !initialized {
                return Err(last_init_err.unwrap_or_else(|| {
                    map_nvenc_err("nvEncInitializeEncoder", NV_ENC_ERR_UNSUPPORTED_PARAM)
                }));
            }

            // Allocate output bitstream buffer.
            // SAFETY: Zeroed POD struct.
            let mut bs_params: NvEncCreateBitstreamBuffer = unsafe { zeroed() };
            bs_params.version = nvenc_struct_version(versions.api, 1);
            // SAFETY: Valid encoder and bitstream params.
            let status = unsafe { create_bs(session.encoder, &raw mut bs_params) };
            if status != NV_ENC_SUCCESS || bs_params.bitstream_buffer.is_null() {
                return Err(map_nvenc_err("nvEncCreateBitstreamBuffer", status));
            }
            session.bitstream_buf = bs_params.bitstream_buffer;

            // Create and pre-register a 4-slot D3D11 texture ring for zero-copy VRAM -> NVENC.
            let tex_bind = match input_mode {
                NvencInputMode::VpNv12 | NvencInputMode::VpP010 | NvencInputMode::VpAbgr10 => {
                    D3D11_BIND_RENDER_TARGET.0 as u32
                }
                NvencInputMode::DirectBgra => 0,
            };
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: config.width,
                Height: config.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: input_mode.dxgi_format(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: tex_bind,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            session.input_slots = Vec::with_capacity(4);
            for slot_idx in 0..4 {
                let mut tex: Option<ID3D11Texture2D> = None;
                // SAFETY: Valid D3D11 texture descriptor on `session.device`.
                unsafe {
                    session
                        .device
                        .CreateTexture2D(&raw const tex_desc, None, Some(&raw mut tex))
                }
                .map_err(|e| map_win_err("NVENC ring CreateTexture2D", &e))?;
                let tex =
                    tex.ok_or_else(|| HwError::Surface("NVENC ring texture returned null".into()))?;

                let output_view = if let Some(ref vp) = session.vp {
                    Some(vp.create_output_view(&tex)?)
                } else {
                    None
                };

                // Register D3D11 texture once with NVENC (`NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX`).
                let mut reg_ptr = ptr::null_mut();
                let mut reg_status = NV_ENC_ERR_INVALID_VERSION;
                let candidate_vers = if slot_idx == 0 {
                    [
                        nvenc_struct_version(versions.api, 4),
                        nvenc_struct_version(versions.api, 3),
                        nvenc_struct_version(versions.api, 5),
                    ]
                } else {
                    [
                        versions.register_res,
                        versions.register_res,
                        versions.register_res,
                    ]
                };
                for ver in candidate_vers {
                    // SAFETY: Zeroed POD struct.
                    let mut reg: NvEncRegisterResource = unsafe { zeroed() };
                    reg.version = ver;
                    reg.resource_type = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
                    reg.width = config.width;
                    reg.height = config.height;
                    reg.pitch = 0;
                    reg.sub_resource_index = 0;
                    reg.resource_to_register = tex.as_raw();
                    reg.buffer_format = input_mode.nvenc_buffer_format();
                    // SAFETY: Registers live D3D11 texture owned by `slot` (unregistered in `Drop`).
                    reg_status = unsafe { register_res(session.encoder, &raw mut reg) };
                    if reg_status == NV_ENC_SUCCESS && !reg.registered_resource.is_null() {
                        versions.register_res = ver;
                        reg_ptr = reg.registered_resource;
                        break;
                    }
                    if reg_status != NV_ENC_ERR_INVALID_VERSION {
                        break;
                    }
                }
                if reg_status != NV_ENC_SUCCESS || reg_ptr.is_null() {
                    return Err(map_nvenc_err("nvEncRegisterResource(DIRECTX)", reg_status));
                }

                // Push immediately so any error on later slots unregisters earlier slots in `Drop`.
                session.input_slots.push(NvencInputSlot {
                    output_view,
                    texture: tex,
                    registered_ptr: reg_ptr,
                });
            }

            session.versions = versions;
            Ok(session)
        }

        pub(super) fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
            let reconfig_fn = self
                .fns
                .nv_enc_reconfigure_encoder
                .ok_or_else(|| HwError::Unsupported("missing nvEncReconfigureEncoder".into()))?;

            let frame_vbv = (bitrate_bps / self.fps.max(1)).max(16_384);
            self.encode_config.rc_params.average_bit_rate = bitrate_bps;
            self.encode_config.rc_params.max_bit_rate = bitrate_bps.saturating_mul(3) / 2;
            self.encode_config.rc_params.vbv_buffer_size = frame_vbv.saturating_mul(3);
            self.encode_config.rc_params.vbv_initial_delay = frame_vbv.saturating_mul(2);
            self.init_params.encode_config = ptr::from_mut(self.encode_config.as_mut());

            // SAFETY: Zeroed POD struct populated from stored valid `init_params`.
            let mut params: NvEncReconfigureParams = unsafe { zeroed() };
            params.version = nvenc_struct_version_ext(self.versions.api, 1);
            params.re_init_encode_params = self.init_params;
            params.bitfields = 0; // smooth bitrate update without resetting encoder or forcing IDR

            // SAFETY: Valid encoder handle and reconfigure params.
            let status = unsafe { reconfig_fn(self.encoder, &raw mut params) };
            if status != NV_ENC_SUCCESS {
                return Err(map_nvenc_err("nvEncReconfigureEncoder", status));
            }
            Ok(())
        }

        pub(super) fn invalidate_ref_frame(&mut self, timestamp_us: u64) -> HwResult<()> {
            if !self.rfi_supported {
                return Err(HwError::Unsupported(
                    "NVIDIA GPU does not support reference frame invalidation".to_owned(),
                ));
            }
            let invalidate_fn = self
                .fns
                .nv_enc_invalidate_ref_frames
                .ok_or_else(|| HwError::Unsupported("missing nvEncInvalidateRefFrames".into()))?;
            // SAFETY: Valid encoder handle and frame input timestamp.
            let status = unsafe { invalidate_fn(self.encoder, timestamp_us) };
            if status != NV_ENC_SUCCESS {
                return Err(map_nvenc_err("nvEncInvalidateRefFrames", status));
            }
            Ok(())
        }

        pub(super) fn reset_ltr_state(&mut self) {
            self.ltr.on_flush();
            self.recent_ts_len = 0;
            self.recent_ts_head = 0;
        }

        fn record_encoded_timestamp(&mut self, ts: u64) {
            self.recent_timestamps[self.recent_ts_head] = ts;
            self.recent_ts_head = (self.recent_ts_head + 1) % RECENT_TS_CAPACITY;
            if self.recent_ts_len < RECENT_TS_CAPACITY {
                self.recent_ts_len += 1;
            }
        }

        /// Invalidates all recently encoded frames newer than `trusted_ltr_ts` via
        /// `nvEncInvalidateRefFrames` so NVENC immediately recovers from the intact LTR frame,
        /// and prunes invalidated entries from the local ring so they are not re-invalidated.
        fn invalidate_frames_after(&mut self, trusted_ltr_ts: u64) -> bool {
            if !self.rfi_supported {
                return false;
            }
            let Some(invalidate_fn) = self.fns.nv_enc_invalidate_ref_frames else {
                return false;
            };
            let mut any_invalidated = false;
            let mut kept = [0u64; RECENT_TS_CAPACITY];
            let mut kept_len = 0usize;
            let start = if self.recent_ts_len == RECENT_TS_CAPACITY {
                self.recent_ts_head
            } else {
                0
            };
            for offset in 0..self.recent_ts_len {
                let ts = self.recent_timestamps[(start + offset) % RECENT_TS_CAPACITY];
                if ts > trusted_ltr_ts {
                    // SAFETY: Valid encoder handle and previously submitted input timestamp.
                    if unsafe { invalidate_fn(self.encoder, ts) } == NV_ENC_SUCCESS {
                        any_invalidated = true;
                    }
                } else {
                    kept[kept_len] = ts;
                    kept_len += 1;
                }
            }
            self.recent_timestamps = kept;
            self.recent_ts_len = kept_len;
            self.recent_ts_head = kept_len % RECENT_TS_CAPACITY;
            any_invalidated
        }

        /// Attempts 100% zero-copy VRAM -> VRAM transfer from a shared DXGI capture texture into
        /// `self.input_slots[slot_idx]`. Returns `Ok(true)` if handled in VRAM.
        fn try_populate_from_shared_dxgi(
            &self,
            slot_idx: usize,
            surf: &D3d11SurfaceInner,
        ) -> HwResult<bool> {
            if surf.shared_handle() == 0 {
                return Ok(false);
            }
            let mut shared_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Opens cross-device shared texture produced on the same adapter.
            let open_res = unsafe {
                self.device
                    .OpenSharedResource(HANDLE(surf.shared_handle() as *mut _), &raw mut shared_tex)
            };
            let (Ok(()), Some(shared_tex)) = (open_res, shared_tex) else {
                return Ok(false);
            };

            let same_format = matches!(
                (surf.pixel_format(), self.input_mode),
                (PixelFormat::Bgra8, NvencInputMode::DirectBgra)
                    | (PixelFormat::Nv12, NvencInputMode::VpNv12)
                    | (PixelFormat::P010, NvencInputMode::VpP010)
            );
            if same_format {
                // Direct VRAM-to-VRAM DMA copy into our pre-registered NVENC texture slot!
                // SAFETY: Matching dimensions and DXGI formats on `self.device`.
                unsafe {
                    self.context
                        .CopyResource(&self.input_slots[slot_idx].texture, &shared_tex);
                    self.context.Flush();
                }
                return Ok(true);
            }

            let (Some(vp), Some(ov)) = (&self.vp, &self.input_slots[slot_idx].output_view) else {
                return Ok(false);
            };
            let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut iv: Option<ID3D11VideoProcessorInputView> = None;
            // SAFETY: Valid shared texture and VP enumerator on `self.device`.
            let iv_res = unsafe {
                vp.video_device.CreateVideoProcessorInputView(
                    &shared_tex,
                    &vp.enumerator,
                    &raw const iv_desc,
                    Some(&raw mut iv),
                )
            };
            if let (Ok(()), Some(iv)) = (iv_res, iv) {
                vp.blt(&iv, ov)?;
                // SAFETY: Flush so NVENC sees completed VP writes in VRAM.
                unsafe { self.context.Flush() };
                return Ok(true);
            }
            Ok(false)
        }

        /// Uploads or zero-copy converts the source frame into `self.input_slots[slot_idx]`.
        fn populate_input_slot(
            &mut self,
            slot_idx: usize,
            d3d_surface: Option<&D3d11SurfaceInner>,
            bgra: Option<&[u8]>,
        ) -> HwResult<()> {
            if let Some(surf) = d3d_surface
                && self.try_populate_from_shared_dxgi(slot_idx, surf)?
            {
                return Ok(());
            }

            let needed = PixelFormat::bgra_byte_len(self.width, self.height)?;
            let bgra_bytes: &[u8] = if let Some(b) = bgra {
                if b.len() < needed {
                    return Err(HwError::InvalidInput(format!(
                        "BGRA buffer too small for NVENC: need {needed}, got {}",
                        b.len()
                    )));
                }
                b
            } else if let Some(surf) = d3d_surface {
                if self.bgra_scratch.len() != needed {
                    self.bgra_scratch.resize(needed, 0);
                }
                surf.read_bgra_into(&mut self.bgra_scratch)?;
                &self.bgra_scratch
            } else {
                return Err(HwError::InvalidInput(
                    "missing D3D11 surface or BGRA buffer for NVENC".to_owned(),
                ));
            };

            if let Some(ref vp) = self.vp
                && let Some(ref ov) = self.input_slots[slot_idx].output_view
            {
                // SAFETY: Upload tightly-packed BGRA8 into VRAM upload texture and run GPU VP.
                unsafe {
                    self.context.UpdateSubresource(
                        &vp.bgra_upload_tex,
                        0,
                        None,
                        bgra_bytes.as_ptr().cast(),
                        self.width * 4,
                        0,
                    );
                }
                vp.blt(&vp.bgra_upload_view, ov)?;
            } else {
                // Direct BGRA slot (`NV_ENC_BUFFER_FORMAT_ARGB`): single `UpdateSubresource` straight
                // into the pre-registered NVENC D3D11 texture!
                // SAFETY: `bgra_bytes` has at least `width * height * 4` bytes.
                unsafe {
                    self.context.UpdateSubresource(
                        &self.input_slots[slot_idx].texture,
                        0,
                        None,
                        bgra_bytes.as_ptr().cast(),
                        self.width * 4,
                        0,
                    );
                }
            }
            // SAFETY: Ensure NVENC sees completed VRAM upload before mapping.
            unsafe { self.context.Flush() };
            Ok(())
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn encode_texture_or_bgra(
            &mut self,
            d3d_surface: Option<&D3d11SurfaceInner>,
            bgra: Option<&[u8]>,
            timestamp_us: u64,
            force_idr: bool,
            mark_ltr_slot: Option<u8>,
            recover_ltr_slot: Option<u8>,
        ) -> HwResult<Option<NvencEncodedUnit>> {
            let start = Instant::now();

            let map_fn = self
                .fns
                .nv_enc_map_input_resource
                .ok_or_else(|| HwError::Unsupported("missing nvEncMapInputResource".into()))?;
            let unmap_fn = self
                .fns
                .nv_enc_unmap_input_resource
                .ok_or_else(|| HwError::Unsupported("missing nvEncUnmapInputResource".into()))?;
            let encode_fn = self
                .fns
                .nv_enc_encode_picture
                .ok_or_else(|| HwError::Unsupported("missing nvEncEncodePicture".into()))?;
            let lock_fn = self
                .fns
                .nv_enc_lock_bitstream
                .ok_or_else(|| HwError::Unsupported("missing nvEncLockBitstream".into()))?;
            let unlock_fn = self
                .fns
                .nv_enc_unlock_bitstream
                .ok_or_else(|| HwError::Unsupported("missing nvEncUnlockBitstream".into()))?;

            let slot_idx = self.next_slot;
            self.next_slot = (self.next_slot + 1) % self.input_slots.len();
            self.populate_input_slot(slot_idx, d3d_surface, bgra)?;

            // Map the pre-registered D3D11 texture for this frame (RAII-unmapped on scope exit).
            // SAFETY: Zeroed POD struct.
            let mut map_params: NvEncMapInputResource = unsafe { zeroed() };
            map_params.version = nvenc_struct_version(self.versions.api, 4);
            map_params.registered_resource = self.input_slots[slot_idx].registered_ptr;
            // SAFETY: Maps pre-registered D3D11 resource owned by `self.input_slots[slot_idx]`.
            let status = unsafe { map_fn(self.encoder, &raw mut map_params) };
            if status != NV_ENC_SUCCESS || map_params.mapped_resource.is_null() {
                return Err(map_nvenc_err("nvEncMapInputResource", status));
            }
            let _map_guard = MappedInputGuard {
                unmap_fn,
                encoder: self.encoder,
                mapped: map_params.mapped_resource,
            };

            // Resolve LTR recovery / Reference Frame Invalidation vs IDR fallback with strict
            // physical slot bounds (zero modulo aliasing).
            let plan = self
                .ltr
                .plan_frame(force_idr, mark_ltr_slot, recover_ltr_slot);
            let effective_force_idr = plan.force_idr;
            let mut use_ltr_bitmap = 0u32;
            let use_ltr_idx = plan.use_ltr.map(|(idx, trusted_ts)| {
                let _ = self.invalidate_frames_after(trusted_ts);
                use_ltr_bitmap = 1u32 << idx;
                idx
            });
            let mark_ltr_idx = plan.mark_ltr_idx;

            // Guarantee strictly monotonic NVENC input timestamps so `nvEncInvalidateRefFrames`
            // uniquely identifies every frame even when synthetic callers pass duplicate timestamps.
            let enc_ts = if self.frame_idx == 0 {
                timestamp_us
            } else {
                timestamp_us.max(self.last_submitted_ts.saturating_add(1))
            };

            // Build `NV_ENC_PIC_PARAMS`.
            // SAFETY: Zeroed POD struct.
            let mut pic: NvEncPicParams = unsafe { zeroed() };
            pic.input_width = self.width;
            pic.input_height = self.height;
            pic.input_pitch = 0;
            pic.encode_pic_flags = if effective_force_idr {
                NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
            } else {
                0
            };
            pic.frame_idx = self.frame_idx;
            pic.input_time_stamp = enc_ts;
            pic.input_duration = 1_000_000 / u64::from(self.fps.max(1));
            pic.input_buffer = map_params.mapped_resource;
            pic.output_bitstream = self.bitstream_buf;
            pic.buffer_fmt = map_params.mapped_buffer_fmt;
            pic.picture_struct = NV_ENC_PIC_STRUCT_FRAME;

            let intra_refresh_cnt = if !effective_force_idr && self.pending_intra_refresh_frames > 0
            {
                let cnt = self.pending_intra_refresh_frames;
                self.pending_intra_refresh_frames = 0;
                cnt
            } else {
                0
            };

            match self.codec {
                VideoCodec::H264 => {
                    // SAFETY: Selecting H.264 union member for H.264 session.
                    let h264 = unsafe { &mut pic.codec_pic_params.h264_pic_params };
                    if self.slice_count > 1 {
                        h264.slice_mode = 3;
                        h264.slice_mode_data = u32::from(self.slice_count);
                    }
                    if intra_refresh_cnt > 0 {
                        // `forceIntraRefresh` = bit 0 of `NV_ENC_PIC_PARAMS_H264` bitfields.
                        h264.bitfields |= 1u32 << 0;
                        h264.force_intra_refresh_with_frame_cnt = intra_refresh_cnt;
                    }
                    if let Some(ltr_idx) = mark_ltr_idx {
                        h264.bitfields |= 1u32 << 2; // ltrMarkFrame (bit 2)
                        h264.ltr_mark_frame_idx = ltr_idx;
                    }
                    if use_ltr_bitmap != 0 && !effective_force_idr {
                        h264.bitfields |= 1u32 << 3; // ltrUseFrames (bit 3)
                        h264.ltr_use_frame_bitmap = use_ltr_bitmap;
                    }
                }
                VideoCodec::Hevc => {
                    // SAFETY: Selecting HEVC union member for HEVC session.
                    let hevc = unsafe { &mut pic.codec_pic_params.hevc_pic_params };
                    if self.slice_count > 1 {
                        hevc.slice_mode = 3;
                        hevc.slice_mode_data = u32::from(self.slice_count);
                    }
                    if intra_refresh_cnt > 0 {
                        // `forceIntraRefresh` = bit 0 of `NV_ENC_PIC_PARAMS_HEVC` bitfields.
                        hevc.bitfields |= 1u32 << 0;
                        hevc.force_intra_refresh_with_frame_cnt = intra_refresh_cnt;
                    }
                    if let Some(ltr_idx) = mark_ltr_idx {
                        hevc.bitfields |= 1u32 << 2; // ltrMarkFrame (bit 2)
                        hevc.ltr_mark_frame_idx = ltr_idx;
                    }
                    if use_ltr_bitmap != 0 && !effective_force_idr {
                        hevc.bitfields |= 1u32 << 3; // ltrUseFrames (bit 3)
                        hevc.ltr_use_frame_bitmap = use_ltr_bitmap;
                    }
                }
                VideoCodec::Av1 => {}
            }

            let mut enc_status = NV_ENC_ERR_INVALID_VERSION;
            let pic_vers = if self.frame_idx == 0 {
                [
                    self.versions.pic_params,
                    nvenc_struct_version_ext(self.versions.api, 4),
                    nvenc_struct_version_ext(self.versions.api, 7),
                ]
            } else {
                [
                    self.versions.pic_params,
                    self.versions.pic_params,
                    self.versions.pic_params,
                ]
            };
            for ver in pic_vers {
                pic.version = ver;
                // SAFETY: Submits mapped D3D11 frame to NVENC hardware.
                enc_status = unsafe { encode_fn(self.encoder, &raw mut pic) };
                if enc_status == NV_ENC_SUCCESS || enc_status == NV_ENC_ERR_NEED_MORE_INPUT {
                    self.versions.pic_params = ver;
                    break;
                }
                if enc_status != NV_ENC_ERR_INVALID_VERSION {
                    break;
                }
            }
            if enc_status == NV_ENC_ERR_NEED_MORE_INPUT {
                return Ok(None);
            }
            if enc_status != NV_ENC_SUCCESS {
                return Err(map_nvenc_err("nvEncEncodePicture", enc_status));
            }

            // Lock output bitstream and copy encoded Annex-B bytes out.
            // SAFETY: Zeroed POD struct.
            let mut lock: NvEncLockBitstream = unsafe { zeroed() };
            lock.output_bitstream = self.bitstream_buf;
            let lock_vers = if self.frame_idx == 0 {
                [
                    self.versions.lock_bitstream,
                    nvenc_struct_version(self.versions.api, 1),
                    nvenc_struct_version_ext(self.versions.api, 2),
                ]
            } else {
                [
                    self.versions.lock_bitstream,
                    self.versions.lock_bitstream,
                    self.versions.lock_bitstream,
                ]
            };
            let mut lock_status = NV_ENC_ERR_INVALID_VERSION;
            for ver in lock_vers {
                lock.version = ver;
                // SAFETY: Locks completed hardware bitstream buffer.
                lock_status = unsafe { lock_fn(self.encoder, &raw mut lock) };
                if lock_status == NV_ENC_SUCCESS {
                    self.versions.lock_bitstream = ver;
                    break;
                }
                if lock_status != NV_ENC_ERR_INVALID_VERSION {
                    break;
                }
            }
            if lock_status != NV_ENC_SUCCESS {
                return Err(map_nvenc_err("nvEncLockBitstream", lock_status));
            }
            let _lock_guard = LockedBitstreamGuard {
                unlock_fn,
                encoder: self.encoder,
                bitstream_buf: self.bitstream_buf,
            };

            let payload =
                if !lock.bitstream_buffer_ptr.is_null() && lock.bitstream_size_in_bytes > 0 {
                    // SAFETY: Locked buffer pointer is valid for `bitstream_size_in_bytes` until `_lock_guard` drops.
                    unsafe {
                        slice::from_raw_parts(
                            lock.bitstream_buffer_ptr.cast::<u8>(),
                            lock.bitstream_size_in_bytes as usize,
                        )
                    }
                    .to_vec()
                } else {
                    Vec::new()
                };

            let actual_is_idr = lock.picture_type == NV_ENC_PIC_TYPE_IDR
                && (self.codec == VideoCodec::Av1
                    || crate::nalu::annex_b_has_strict_idr(self.codec, &payload));
            let lock_ltr_frame = (lock.bitfields & (1u32 << 1)) != 0;

            self.frame_idx = self.frame_idx.wrapping_add(1);
            self.last_submitted_ts = enc_ts;
            self.record_encoded_timestamp(enc_ts);
            let outcome = self.ltr.commit_output(
                effective_force_idr,
                use_ltr_idx,
                mark_ltr_idx,
                actual_is_idr,
                lock_ltr_frame,
                lock.ltr_frame_idx,
                lock.ltr_frame_bitmap,
                enc_ts,
            );

            let encode_latency_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            Ok(Some(NvencEncodedUnit {
                payload,
                encode_latency_us,
                is_idr: actual_is_idr,
                is_ltr_marked: outcome.is_ltr_marked,
                recovery_verified: outcome.recovery_verified,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_annex_b_slices_splits_four_hevc_idr_slices_with_param_sets() {
        let mut cached = None;
        let payload = vec![
            0, 0, 0, 1, 0x40, 0x01, 0xAA, // VPS (32)
            0, 0, 0, 1, 0x42, 0x01, 0xBB, // SPS (33)
            0, 0, 0, 1, 0x44, 0x01, 0xCC, // PPS (34)
            0, 0, 0, 1, 0x26, 0x01, 0x10, // IDR slice 0
            0, 0, 0, 1, 0x26, 0x01, 0x20, // IDR slice 1
            0, 0, 0, 1, 0x26, 0x01, 0x30, // IDR slice 2
            0, 0, 0, 1, 0x26, 0x01, 0x40, // IDR slice 3
        ];

        let (is_kf, slices) = package_annex_b_slices(
            VideoCodec::Hevc,
            payload,
            &mut cached,
            true,
            4,
            7,
            1234,
            500,
            true,
        );
        assert!(is_kf);
        assert_eq!(slices.len(), 4);
        assert!(cached.is_some());
        for (idx, s) in slices.iter().enumerate() {
            assert_eq!(s.slice_id, idx as u8);
            assert_eq!(s.slice_count, 4);
            assert!(s.is_keyframe);
            assert!(s.is_ltr);
        }
        assert!(slices[0].parameter_sets.is_some());
        assert!(slices[1].parameter_sets.is_none());
        assert_eq!(split_annex_b(&slices[0].payload).len(), 4); // VPS + SPS + PPS + slice 0
        assert_eq!(split_annex_b(&slices[1].payload).len(), 1);
        assert_eq!(split_annex_b(&slices[3].payload).len(), 1);
    }

    #[test]
    fn package_annex_b_slices_splits_h264_p_frame_slices() {
        let mut cached = None;
        let payload = vec![
            0, 0, 0, 1, 0x41, 0x9A, 0x01, // non-IDR slice 0
            0, 0, 0, 1, 0x41, 0x9A, 0x02, // non-IDR slice 1
            0, 0, 0, 1, 0x41, 0x9A, 0x03, // non-IDR slice 2
            0, 0, 0, 1, 0x41, 0x9A, 0x04, // non-IDR slice 3
        ];
        let (is_kf, slices) = package_annex_b_slices(
            VideoCodec::H264,
            payload,
            &mut cached,
            false,
            4,
            8,
            5678,
            300,
            false,
        );
        assert!(!is_kf);
        assert_eq!(slices.len(), 4);
        for (idx, s) in slices.iter().enumerate() {
            assert_eq!(s.slice_id, idx as u8);
            assert_eq!(s.slice_count, 4);
            assert!(!s.is_keyframe);
            assert!(!s.is_ltr);
            assert_eq!(split_annex_b(&s.payload).len(), 1);
        }
    }
}
