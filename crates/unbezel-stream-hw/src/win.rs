//! Windows hardware capture (DXGI Desktop Duplication with `DirtyRects` + `MoveRects`),
//! D3D11 GPU surface bridge, Direct NVIDIA NVENC (`nvEncodeAPI64.dll`), and Media Foundation
//! async low-latency hardware encoder/decoder backend.
//!
//! All `unsafe` COM/DXGI/D3D11/Media Foundation/NVENC calls are strictly isolated inside private
//! `ffi` submodules; the public API is 100% safe Rust.

#[cfg(target_os = "windows")]
#[path = "win_nvenc.rs"]
mod win_nvenc;

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::error::{HwError, HwResult};
use crate::traits::{HardwareVideoDecoder, HardwareVideoEncoder, VideoCaptureSource};
use crate::types::{
    BitDepth, CaptureConfig, CapturedFrame, ChromaFormat, CpuFrameSurface, DecodeConfig,
    DecodedFrame, DirtyRect, EncodeConfig, EncodedSlice, FrameSurface, NativeSurfaceHandle,
    ParameterSets, PixelFormat, VideoCodec, monotonic_now_us,
};

#[allow(unsafe_code)]
mod ffi {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::mem::{ManuallyDrop, size_of};
    use std::ptr;
    use std::slice;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{HANDLE, HMODULE, RECT, S_OK};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV,
        D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
        D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext,
        ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_RATIONAL,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        DXGI_OUTDUPL_MOVE_RECT, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    };
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
        CODECAPI_AVEncVideoLTRBufferControl, CODECAPI_AVEncVideoMarkLTRFrame,
        CODECAPI_AVEncVideoUseLTRFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer,
        IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
        IMFMediaType, IMFSample, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
        METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
        MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
        MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_GEOMETRIC_APERTURE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
        MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateDXGIDeviceManager,
        MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
        MFMediaType_Video, MFSTARTUP_NOSOCKET, MFSampleExtension_LongTermReferenceFrameInfo,
        MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
        MFVideoFormat_ARGB32, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
        MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoInterlace_Progressive,
        eAVEncCommonRateControlMode_LowDelayVBR,
    };
    use windows::Win32::System::Com::{
        COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetUserObjectInformationW,
        HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
    };
    use windows::Win32::System::Variant::{VARIANT, VT_I4, VT_UI4};
    use windows_core::{GUID, Interface};

    use crate::error::{HwError, HwResult};
    use crate::mf_geometry::{
        MfOutputGeometry, MfVideoAperture, parse_mf_video_area, resolve_mf_output_geometry,
    };
    use crate::mf_ltr::{
        MAX_MF_LTR_SLOTS, MfLtrTracker, encode_ltr_buffer_control, encode_use_ltr_frame,
    };
    use crate::types::{BitDepth, DirtyRect, MoveRect, PixelFormat, VideoCodec};

    pub(super) fn map_win_err(ctx: &str, err: &windows_core::Error) -> HwError {
        let code = err.code().0;
        if code == DXGI_ERROR_WAIT_TIMEOUT.0 {
            return HwError::Timeout(format!("{ctx}: {err}"));
        }
        HwError::Backend {
            code,
            message: format!("{ctx}: {err}"),
        }
    }

    fn codec_to_mf_guid(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Av1 => MFVideoFormat_AV1,
        }
    }

    fn pack_u64_pair(high: u32, low: u32) -> u64 {
        (u64::from(high) << 32) | u64::from(low)
    }

    /// Per-thread COM MTA initializer so `CoUninitialize()` always runs on the exact same
    /// thread that called `CoInitializeEx()` (never across threads on `Send` struct drops).
    struct ThreadComGuard {
        should_uninit: bool,
    }

    impl ThreadComGuard {
        fn init_mta() -> Self {
            // SAFETY: Standard per-thread COM MTA initialization.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }

    impl Drop for ThreadComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Balances the matching `CoInitializeEx` on this exact OS thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    thread_local! {
        static THREAD_COM_APARTMENT: ThreadComGuard = ThreadComGuard::init_mta();
    }

    pub(super) fn ensure_thread_com_initialized() {
        THREAD_COM_APARTMENT.with(|_| {});
    }

    /// RAII guard balancing `MFStartup` / `MFShutdown`.
    struct MfSessionGuard;

    impl MfSessionGuard {
        fn startup() -> HwResult<Self> {
            // SAFETY: Initializes Media Foundation with refcount balanced in `Drop`.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|e| map_win_err("MFStartup failed", &e))?;
            Ok(Self)
        }
    }

    impl Drop for MfSessionGuard {
        fn drop(&mut self) {
            // SAFETY: Balances `MFStartup` from `Self::startup`.
            let _ = unsafe { MFShutdown() };
        }
    }

    /// RAII guard guaranteeing `IDXGIOutputDuplication::ReleaseFrame` is always invoked.
    struct DxgiFrameGuard<'a>(&'a IDXGIOutputDuplication);

    impl Drop for DxgiFrameGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: Releases the currently acquired DXGI duplication frame.
            let _ = unsafe { self.0.ReleaseFrame() };
        }
    }

    pub(super) fn create_d3d11_device() -> HwResult<(ID3D11Device, ID3D11DeviceContext, u64)> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

        // SAFETY: Standard D3D11 hardware device creation with valid output pointers.
        let res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )
        };
        if res.is_err() {
            // Fallback without VIDEO_SUPPORT flag on adapters that disallow it on desktop duplication.
            // SAFETY: Same valid output pointers.
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&raw mut device),
                    None,
                    Some(&raw mut context),
                )
            }
            .map_err(|e| map_win_err("D3D11CreateDevice failed", &e))?;
        }

        let device = device
            .ok_or_else(|| HwError::Capture("D3D11CreateDevice returned null device".into()))?;
        let context = context
            .ok_or_else(|| HwError::Capture("D3D11CreateDevice returned null context".into()))?;

        // Enable D3D11 multithread protection (required when sharing the device with async
        // Media Foundation hardware MFTs such as NVIDIA NVENC / AMD AMF / Intel QSV).
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: Valid COM interface on newly created D3D11 device.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let dxgi_dev: IDXGIDevice = device
            .cast()
            .map_err(|e| map_win_err("ID3D11Device -> IDXGIDevice cast failed", &e))?;
        // SAFETY: `dxgi_dev` is a valid COM interface.
        let adapter = unsafe { dxgi_dev.GetAdapter() }
            .map_err(|e| map_win_err("IDXGIDevice::GetAdapter failed", &e))?;
        // SAFETY: `adapter` is valid.
        let desc = unsafe { adapter.GetDesc() }
            .map_err(|e| map_win_err("IDXGIAdapter::GetDesc failed", &e))?;
        let adapter_luid =
            pack_u64_pair(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart);

        Ok((device, context, adapter_luid))
    }

    type StagingTextureCache = Arc<Mutex<Option<(u32, u32, PixelFormat, ID3D11Texture2D)>>>;

    /// Cached D3D11 `ID3D11VideoProcessor` hardware scaler writing `(dst_w, dst_h)` BGRA8 output
    /// into a reusable GPU render target + staging texture so windowed remote viewing avoids full
    /// 4K CPU readback and slow CPU rescaling.
    pub(super) struct GpuRgbaScaler {
        // Drop order: staging & output views/textures -> processor -> enumerator -> video ctx/dev.
        staging_tex: ID3D11Texture2D,
        output_view: ID3D11VideoProcessorOutputView,
        output_tex: ID3D11Texture2D,
        processor: ID3D11VideoProcessor,
        enumerator: ID3D11VideoProcessorEnumerator,
        video_ctx: ID3D11VideoContext,
        video_device: ID3D11VideoDevice,
        src_w: u32,
        src_h: u32,
        src_format: PixelFormat,
        dst_w: u32,
        dst_h: u32,
    }

    // SAFETY: D3D11 video devices, textures, and views are free-threaded; all operations on
    // `video_ctx` execute only while the owning `D3d11SurfaceInner`'s `context` mutex is held.
    unsafe impl Send for GpuRgbaScaler {}

    impl GpuRgbaScaler {
        const fn matches(
            &self,
            src_w: u32,
            src_h: u32,
            src_format: PixelFormat,
            dst_w: u32,
            dst_h: u32,
        ) -> bool {
            self.src_w == src_w
                && self.src_h == src_h
                && matches!(
                    (self.src_format, src_format),
                    (PixelFormat::Bgra8, PixelFormat::Bgra8)
                        | (PixelFormat::Nv12, PixelFormat::Nv12)
                        | (PixelFormat::P010, PixelFormat::P010)
                )
                && self.dst_w == dst_w
                && self.dst_h == dst_h
        }

        fn create_scaled_textures(
            device: &ID3D11Device,
            video_device: &ID3D11VideoDevice,
            enumerator: &ID3D11VideoProcessorEnumerator,
            dst_w: u32,
            dst_h: u32,
        ) -> HwResult<(
            ID3D11Texture2D,
            ID3D11VideoProcessorOutputView,
            ID3D11Texture2D,
        )> {
            let out_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_w,
                Height: dst_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut out_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid BGRA8 render-target descriptor for scaled output.
            unsafe { device.CreateTexture2D(&raw const out_desc, None, Some(&raw mut out_tex)) }
                .map_err(|e| map_win_err("scaler CreateTexture2D (output) failed", &e))?;
            let output_tex = out_tex
                .ok_or_else(|| HwError::Surface("scaler output texture returned null".into()))?;

            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: Valid output texture, enumerator, and output view descriptor.
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &output_tex,
                    enumerator,
                    &raw const ov_desc,
                    Some(&raw mut ov),
                )
            }
            .map_err(|e| map_win_err("scaler CreateVideoProcessorOutputView failed", &e))?;
            let output_view = ov
                .ok_or_else(|| HwError::Surface("scaler output view returned null".into()))?;

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_w,
                Height: dst_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid BGRA8 CPU-read staging texture descriptor.
            unsafe {
                device.CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))
            }
            .map_err(|e| map_win_err("scaler CreateTexture2D (staging) failed", &e))?;
            let staging_tex = staging
                .ok_or_else(|| HwError::Surface("scaler staging texture returned null".into()))?;

            Ok((output_tex, output_view, staging_tex))
        }

        #[allow(clippy::too_many_arguments)]
        fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            src_w: u32,
            src_h: u32,
            src_format: PixelFormat,
            dst_w: u32,
            dst_h: u32,
        ) -> HwResult<Self> {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| map_win_err("scaler ID3D11Device -> ID3D11VideoDevice", &e))?;
            let video_ctx: ID3D11VideoContext = context.cast().map_err(|e| {
                map_win_err("scaler ID3D11DeviceContext -> ID3D11VideoContext", &e)
            })?;

            let make_desc = |usage| D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: usage,
            };

            // Prefer `OPTIMAL_QUALITY` for crisp desktop text down/upscaling, falling back to
            // `OPTIMAL_SPEED` if a driver rejects the quality enumerator.
            let quality_desc = make_desc(D3D11_VIDEO_USAGE_OPTIMAL_QUALITY);
            // SAFETY: Valid D3D11 video processor content descriptor.
            let enumerator = if let Ok(e) =
                unsafe { video_device.CreateVideoProcessorEnumerator(&raw const quality_desc) }
            {
                e
            } else {
                let speed_desc = make_desc(D3D11_VIDEO_USAGE_OPTIMAL_SPEED);
                // SAFETY: Fallback valid descriptor with `OPTIMAL_SPEED`.
                unsafe { video_device.CreateVideoProcessorEnumerator(&raw const speed_desc) }
                    .map_err(|e| {
                        map_win_err("scaler CreateVideoProcessorEnumerator failed", &e)
                    })?
            };
            // SAFETY: Creates hardware video processor index 0.
            let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| map_win_err("scaler CreateVideoProcessor failed", &e))?;

            let in_cs = match src_format {
                PixelFormat::Bgra8 => D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 },
                PixelFormat::Nv12 | PixelFormat::P010 => D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                },
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_w.cast_signed(),
                bottom: src_h.cast_signed(),
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst_w.cast_signed(),
                bottom: dst_h.cast_signed(),
            };
            // SAFETY: Valid processor, color spaces, and rectangles; disable video auto-processing
            // filters so desktop text stays crisp without driver denoise/sharpen artifacts.
            unsafe {
                video_ctx.VideoProcessorSetStreamColorSpace(&processor, 0, &raw const in_cs);
                video_ctx.VideoProcessorSetOutputColorSpace(&processor, &raw const out_cs);
                video_ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                video_ctx.VideoProcessorSetStreamSourceRect(
                    &processor,
                    0,
                    true,
                    Some(&raw const src_rect),
                );
                video_ctx.VideoProcessorSetStreamDestRect(
                    &processor,
                    0,
                    true,
                    Some(&raw const dst_rect),
                );
                video_ctx.VideoProcessorSetOutputTargetRect(
                    &processor,
                    true,
                    Some(&raw const dst_rect),
                );
            }

            let (output_tex, output_view, staging_tex) =
                Self::create_scaled_textures(device, &video_device, &enumerator, dst_w, dst_h)?;

            Ok(Self {
                staging_tex,
                output_view,
                output_tex,
                processor,
                enumerator,
                video_ctx,
                video_device,
                src_w,
                src_h,
                src_format,
                dst_w,
                dst_h,
            })
        }

        fn scale_and_read_rgba(
            &self,
            ctx: &ID3D11DeviceContext,
            src_tex: &ID3D11Texture2D,
            dst: &mut [u8],
        ) -> HwResult<bool> {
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
            // SAFETY: Creates transient video processor input view for `src_tex`.
            let iv_res = unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    src_tex,
                    &self.enumerator,
                    &raw const iv_desc,
                    Some(&raw mut iv),
                )
            };
            let Ok(()) = iv_res else {
                return Ok(false);
            };
            let Some(iv) = iv else {
                return Ok(false);
            };

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(iv)),
                ..D3D11_VIDEO_PROCESSOR_STREAM::default()
            };
            // SAFETY: Caller holds the owning `ID3D11DeviceContext` mutex; `pInputSurface` is
            // unconditionally released via `ManuallyDrop::take` immediately after `VideoProcessorBlt`.
            let blt_res = unsafe {
                self.video_ctx.VideoProcessorBlt(
                    &self.processor,
                    &self.output_view,
                    0,
                    slice::from_ref(&stream),
                )
            };
            let _ = unsafe { ManuallyDrop::take(&mut stream.pInputSurface) };
            if blt_res.is_err() {
                return Ok(false);
            }

            // SAFETY: Both textures are `(dst_w, dst_h)` `DXGI_FORMAT_B8G8R8A8_UNORM`.
            unsafe { ctx.CopyResource(&self.staging_tex, &self.output_tex) };

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `self.staging_tex` is `D3D11_USAGE_STAGING` + `D3D11_CPU_ACCESS_READ`.
            unsafe { ctx.Map(&self.staging_tex, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) }
                .map_err(|e| map_win_err("scaler ID3D11DeviceContext::Map failed", &e))?;

            let copy_res = (|| -> HwResult<()> {
                if mapped.pData.is_null() {
                    return Err(HwError::Surface(
                        "mapped scaled D3D11 staging texture returned null pointer".to_owned(),
                    ));
                }
                let src_pitch = mapped.RowPitch as usize;
                let width_px = self.dst_w as usize;
                let height_px = self.dst_h as usize;
                let row_bytes = width_px * 4;
                if src_pitch < row_bytes {
                    return Err(HwError::Surface(
                        "mapped scaled BGRA staging pitch smaller than row width".to_owned(),
                    ));
                }
                let mapped_len = height_px.checked_mul(src_pitch).ok_or_else(|| {
                    HwError::Surface("mapped scaled BGRA byte length overflow".to_owned())
                })?;
                // SAFETY: Staging texture stays mapped until `ctx.Unmap` below.
                let mapped_bytes =
                    unsafe { slice::from_raw_parts(mapped.pData.cast::<u8>(), mapped_len) };
                copy_or_swap_bgra_strided(
                    mapped_bytes,
                    src_pitch,
                    width_px,
                    height_px,
                    dst,
                    true,
                );
                Ok(())
            })();
            // SAFETY: Always unmap paired with `Map`.
            unsafe { ctx.Unmap(&self.staging_tex, 0) };
            copy_res?;
            Ok(true)
        }
    }

    type GpuScaleCache = Arc<Mutex<Option<GpuRgbaScaler>>>;

    /// Monotonic surface instance counter stamped onto each [`D3d11SurfaceInner`] so presentation
    /// hosts can safely deduplicate static UI repaints even when pooled `ID3D11Texture2D` / DXGI
    /// shared handles are recycled across frames.
    static NEXT_D3D11_SURFACE_SEQ: AtomicU64 = AtomicU64::new(1);

    pub(super) struct D3d11SurfaceInner {
        texture: ID3D11Texture2D,
        context: Arc<Mutex<ID3D11DeviceContext>>,
        device: ID3D11Device,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        adapter_luid: u64,
        shared_handle: usize,
        surface_seq: u64,
        /// Optional shared reusable `D3D11_USAGE_STAGING` texture cache so CPU readbacks do not
        /// allocate and destroy a 19.8 MB staging texture on every frame.
        staging_cache: Option<StagingTextureCache>,
        /// Optional shared reusable `ID3D11VideoProcessor` scaler + scaled output/staging textures
        /// so `read_rgba_scaled_into` only recreates GPU resources when target dimensions change.
        scale_cache: Option<GpuScaleCache>,
        /// Optional pool lifetime token so `DxgiCaptureInner` / `GpuNv12ToBgra` knows when
        /// downstream has released this GPU texture (`Arc::strong_count == 1`).
        _pool_token: Option<Arc<()>>,
    }

    // SAFETY: D3D11 devices and immutable textures are free-threaded; all operations on the single
    // shared immediate `ID3D11DeviceContext` are serialized through `Arc<Mutex<ID3D11DeviceContext>>`.
    unsafe impl Send for D3d11SurfaceInner {}
    // SAFETY: Same invariant — immediate context operations across capture & surfaces share one mutex.
    unsafe impl Sync for D3d11SurfaceInner {}

    impl D3d11SurfaceInner {
        #[allow(clippy::too_many_arguments)]
        pub(super) fn new(
            texture: ID3D11Texture2D,
            context: Arc<Mutex<ID3D11DeviceContext>>,
            device: ID3D11Device,
            width: u32,
            height: u32,
            pixel_format: PixelFormat,
            adapter_luid: u64,
            shared_handle: usize,
            staging_cache: Option<StagingTextureCache>,
            scale_cache: Option<GpuScaleCache>,
            pool_token: Option<Arc<()>>,
        ) -> Self {
            Self {
                texture,
                context,
                device,
                width,
                height,
                pixel_format,
                adapter_luid,
                shared_handle,
                surface_seq: NEXT_D3D11_SURFACE_SEQ.fetch_add(1, Ordering::Relaxed),
                staging_cache,
                scale_cache,
                _pool_token: pool_token,
            }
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

        pub(super) const fn adapter_luid(&self) -> u64 {
            self.adapter_luid
        }

        pub(super) const fn shared_handle(&self) -> usize {
            self.shared_handle
        }

        pub(super) const fn surface_seq(&self) -> u64 {
            self.surface_seq
        }

        pub(super) fn texture(&self) -> &ID3D11Texture2D {
            &self.texture
        }

        pub(super) fn device(&self) -> &ID3D11Device {
            &self.device
        }

        pub(super) fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
            self.read_pixels_into(dst, false)
        }

        /// Copies only the clamped dirty sub-rectangles from a BGRA8 D3D11 surface into `dst` via
        /// `CopySubresourceRegion`, avoiding full-frame 33 MB `PCIe` readback on small desktop edits.
        pub(super) fn read_bgra_rects_into(
            &self,
            dst: &mut [u8],
            rects: &[DirtyRect],
        ) -> HwResult<()> {
            let needed = PixelFormat::bgra_byte_len(self.width, self.height)?;
            if dst.len() < needed {
                return Err(HwError::InvalidInput(format!(
                    "destination buffer too small: need {needed}, got {}",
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
            if self.pixel_format != PixelFormat::Bgra8
                || dirty_area.saturating_mul(4) >= frame_area.saturating_mul(3)
            {
                return self.read_bgra_into(&mut dst[..needed]);
            }

            if let Some(cache) = self.staging_cache.as_ref() {
                // Lock order: `staging_cache` BEFORE `self.context` (never inverted).
                let mut guard = cache
                    .lock()
                    .map_err(|_| HwError::Surface("D3D11 staging cache mutex poisoned".into()))?;
                let needs_create = match guard.as_ref() {
                    Some((w, h, fmt, _)) => {
                        *w != self.width || *h != self.height || *fmt != self.pixel_format
                    }
                    None => true,
                };
                if needs_create {
                    let fresh = self.create_staging_texture()?;
                    *guard = Some((self.width, self.height, self.pixel_format, fresh));
                }
                let (_, _, _, staging) = guard
                    .as_ref()
                    .expect("staging cache populated immediately above");
                return self.copy_and_read_rects_via_staging(staging, &mut dst[..needed], rects);
            }

            let staging = self.create_staging_texture()?;
            self.copy_and_read_rects_via_staging(&staging, &mut dst[..needed], rects)
        }

        /// Direct single-pass GPU staging readback writing tightly-packed opaque RGBA8 directly
        /// into `dst` with zero intermediate BGRA buffer allocation.
        pub(super) fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
            self.read_pixels_into(dst, true)
        }

        /// Hardware-scales this D3D11 surface to `(dst_w, dst_h)` via a cached
        /// `ID3D11VideoProcessor` before reading back the smaller `(dst_w, dst_h)` staging
        /// texture directly as opaque RGBA8 into `dst`.
        pub(super) fn read_rgba_scaled_into(
            &self,
            dst_w: u32,
            dst_h: u32,
            dst: &mut [u8],
        ) -> HwResult<bool> {
            if dst_w == 0 || dst_h == 0 {
                return Err(HwError::InvalidInput(
                    "scaled destination dimensions must be non-zero".to_owned(),
                ));
            }
            let expected = PixelFormat::bgra_byte_len(dst_w, dst_h)?;
            if dst.len() < expected {
                return Err(HwError::InvalidInput(format!(
                    "destination buffer too small: need {expected}, got {}",
                    dst.len()
                )));
            }
            if dst_w == self.width && dst_h == self.height {
                self.read_rgba_into(&mut dst[..expected])?;
                return Ok(true);
            }
            if dst_w > 16_384 || dst_h > 16_384 {
                return Ok(false);
            }

            if let Some(cache) = self.scale_cache.as_ref() {
                // Lock order: `scale_cache` BEFORE `self.context` (never inverted).
                let mut guard = cache
                    .lock()
                    .map_err(|_| HwError::Surface("D3D11 scale cache mutex poisoned".into()))?;
                let ctx = self
                    .context
                    .lock()
                    .map_err(|_| HwError::Surface("D3D11 context mutex poisoned".to_owned()))?;
                let needs_create = !guard.as_ref().is_some_and(|s| {
                    s.matches(self.width, self.height, self.pixel_format, dst_w, dst_h)
                });
                if needs_create {
                    let Ok(fresh) = GpuRgbaScaler::new(
                        &self.device,
                        &ctx,
                        self.width,
                        self.height,
                        self.pixel_format,
                        dst_w,
                        dst_h,
                    ) else {
                        return Ok(false);
                    };
                    *guard = Some(fresh);
                }
                let scaler = guard
                    .as_ref()
                    .expect("scale cache populated immediately above");
                return scaler.scale_and_read_rgba(&ctx, &self.texture, &mut dst[..expected]);
            }

            let ctx = self
                .context
                .lock()
                .map_err(|_| HwError::Surface("D3D11 context mutex poisoned".to_owned()))?;
            let Ok(scaler) = GpuRgbaScaler::new(
                &self.device,
                &ctx,
                self.width,
                self.height,
                self.pixel_format,
                dst_w,
                dst_h,
            ) else {
                return Ok(false);
            };
            scaler.scale_and_read_rgba(&ctx, &self.texture, &mut dst[..expected])
        }

        fn convert_mapped_surface(
            &self,
            mapped: &D3D11_MAPPED_SUBRESOURCE,
            dst: &mut [u8],
            swap_rb: bool,
        ) -> HwResult<()> {
            if mapped.pData.is_null() {
                return Err(HwError::Surface(
                    "mapped D3D11 staging texture returned null pointer".to_owned(),
                ));
            }
            let src_pitch = mapped.RowPitch as usize;
            let width_px = self.width as usize;
            let height_px = self.height as usize;

            match self.pixel_format {
                PixelFormat::Bgra8 => {
                    let row_bytes = width_px * 4;
                    if src_pitch < row_bytes {
                        return Err(HwError::Surface(
                            "mapped BGRA staging texture pitch smaller than row width".to_owned(),
                        ));
                    }
                    // SAFETY: Mapped staging surface stays valid until `ctx.Unmap` in caller.
                    let mapped_bytes = unsafe {
                        slice::from_raw_parts(mapped.pData.cast::<u8>(), height_px * src_pitch)
                    };
                    copy_or_swap_bgra_strided(
                        mapped_bytes,
                        src_pitch,
                        width_px,
                        height_px,
                        dst,
                        swap_rb,
                    );
                    Ok(())
                }
                PixelFormat::Nv12 => {
                    let uv_h = height_px.div_ceil(2);
                    if src_pitch < width_px {
                        return Err(HwError::Surface(
                            "mapped NV12 staging texture pitch smaller than row width".to_owned(),
                        ));
                    }
                    let y_bytes = height_px * src_pitch;
                    let uv_bytes = uv_h * src_pitch;
                    // SAFETY: NV12 staging map spans `(height + height/2) * RowPitch` bytes.
                    let mapped_bytes = unsafe {
                        slice::from_raw_parts(mapped.pData.cast::<u8>(), y_bytes + uv_bytes)
                    };
                    let (y_plane, uv_plane) = mapped_bytes.split_at(y_bytes);
                    nv12_to_bgra_or_rgba_strided(
                        y_plane,
                        src_pitch,
                        uv_plane,
                        src_pitch,
                        self.width,
                        self.height,
                        dst,
                        swap_rb,
                    )
                }
                PixelFormat::P010 => {
                    let uv_h = height_px.div_ceil(2);
                    if src_pitch < width_px * 2 {
                        return Err(HwError::Surface(
                            "mapped P010 staging texture pitch smaller than row width".to_owned(),
                        ));
                    }
                    let y_bytes = height_px * src_pitch;
                    let uv_bytes = uv_h * src_pitch;
                    // SAFETY: P010 staging map spans `(height + height/2) * RowPitch` bytes.
                    let mapped_bytes = unsafe {
                        slice::from_raw_parts(mapped.pData.cast::<u8>(), y_bytes + uv_bytes)
                    };
                    let (y_plane, uv_plane) = mapped_bytes.split_at(y_bytes);
                    p010_to_bgra_or_rgba_strided(
                        y_plane,
                        src_pitch,
                        uv_plane,
                        src_pitch,
                        self.width,
                        self.height,
                        dst,
                        swap_rb,
                    )
                }
            }
        }

        fn create_staging_texture(&self) -> HwResult<ID3D11Texture2D> {
            let dxgi_format = match self.pixel_format {
                PixelFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
                PixelFormat::Nv12 => DXGI_FORMAT_NV12,
                PixelFormat::P010 => DXGI_FORMAT_P010,
            };

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: dxgi_format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };

            let mut staging: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid descriptor and output pointer on live D3D11 device.
            unsafe {
                self.device
                    .CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))
            }
            .map_err(|e| map_win_err("CreateTexture2D staging failed", &e))?;
            staging.ok_or_else(|| HwError::Surface("staging texture creation returned null".into()))
        }

        fn copy_and_read_via_staging(
            &self,
            staging: &ID3D11Texture2D,
            dst: &mut [u8],
            swap_rb: bool,
        ) -> HwResult<()> {
            let ctx = self
                .context
                .lock()
                .map_err(|_| HwError::Surface("D3D11 context mutex poisoned".to_owned()))?;
            // SAFETY: Both textures are created on `self.device` with matching dimensions/format.
            unsafe { ctx.CopyResource(staging, &self.texture) };

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `staging` has `D3D11_USAGE_STAGING` + `D3D11_CPU_ACCESS_READ`.
            unsafe { ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) }
                .map_err(|e| map_win_err("ID3D11DeviceContext::Map failed", &e))?;

            let copy_res = self.convert_mapped_surface(&mapped, dst, swap_rb);
            // SAFETY: Always unmap paired with `Map`.
            unsafe { ctx.Unmap(staging, 0) };
            copy_res
        }

        fn copy_and_read_rects_via_staging(
            &self,
            staging: &ID3D11Texture2D,
            dst: &mut [u8],
            rects: &[DirtyRect],
        ) -> HwResult<()> {
            let ctx = self
                .context
                .lock()
                .map_err(|_| HwError::Surface("D3D11 context mutex poisoned".to_owned()))?;
            for rect in rects {
                let Some(clamped) = rect.clamp_to(self.width, self.height) else {
                    continue;
                };
                let src_box = D3D11_BOX {
                    left: clamped.x,
                    top: clamped.y,
                    front: 0,
                    right: clamped.x + clamped.width,
                    bottom: clamped.y + clamped.height,
                    back: 1,
                };
                // SAFETY: Both textures are `(self.width, self.height)` BGRA8 on `self.device`,
                // and `src_box` is strictly clamped within bounds.
                unsafe {
                    ctx.CopySubresourceRegion(
                        staging,
                        0,
                        clamped.x,
                        clamped.y,
                        0,
                        &self.texture,
                        0,
                        Some(&raw const src_box),
                    );
                }
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `staging` has `D3D11_USAGE_STAGING` + `D3D11_CPU_ACCESS_READ`.
            unsafe { ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) }
                .map_err(|e| map_win_err("ID3D11DeviceContext::Map (rects) failed", &e))?;

            let copy_res = (|| -> HwResult<()> {
                if mapped.pData.is_null() {
                    return Err(HwError::Surface(
                        "mapped D3D11 staging texture returned null pointer".to_owned(),
                    ));
                }
                let src_pitch = mapped.RowPitch as usize;
                let width_px = self.width as usize;
                let height_px = self.height as usize;
                let dst_stride = width_px * 4;
                if src_pitch < dst_stride {
                    return Err(HwError::Surface(
                        "mapped BGRA staging texture pitch smaller than row width".to_owned(),
                    ));
                }
                let mapped_len = height_px.checked_mul(src_pitch).ok_or_else(|| {
                    HwError::Surface("mapped BGRA staging byte length overflow".to_owned())
                })?;
                // SAFETY: Staging texture stays mapped until `ctx.Unmap` below.
                let mapped_bytes =
                    unsafe { slice::from_raw_parts(mapped.pData.cast::<u8>(), mapped_len) };
                for rect in rects {
                    let Some(clamped) = rect.clamp_to(self.width, self.height) else {
                        continue;
                    };
                    let x_bytes = (clamped.x as usize) * 4;
                    let row_bytes = (clamped.width as usize) * 4;
                    let y_start = clamped.y as usize;
                    let y_end = y_start + (clamped.height as usize);
                    for y in y_start..y_end {
                        let src_off = y * src_pitch + x_bytes;
                        let dst_off = y * dst_stride + x_bytes;
                        dst[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&mapped_bytes[src_off..src_off + row_bytes]);
                    }
                }
                Ok(())
            })();
            // SAFETY: Always unmap paired with `Map`.
            unsafe { ctx.Unmap(staging, 0) };
            copy_res
        }

        fn read_pixels_into(&self, dst: &mut [u8], swap_rb: bool) -> HwResult<()> {
            let needed = PixelFormat::bgra_byte_len(self.width, self.height)?;
            if dst.len() < needed {
                return Err(HwError::InvalidInput(format!(
                    "destination buffer too small: need {needed}, got {}",
                    dst.len()
                )));
            }

            if let Some(cache) = self.staging_cache.as_ref() {
                // Lock order: `staging_cache` BEFORE `self.context` (never inverted).
                let mut guard = cache
                    .lock()
                    .map_err(|_| HwError::Surface("D3D11 staging cache mutex poisoned".into()))?;
                let needs_create = match guard.as_ref() {
                    Some((w, h, fmt, _)) => {
                        *w != self.width || *h != self.height || *fmt != self.pixel_format
                    }
                    None => true,
                };
                if needs_create {
                    let fresh = self.create_staging_texture()?;
                    *guard = Some((self.width, self.height, self.pixel_format, fresh));
                }
                let (_, _, _, staging) = guard
                    .as_ref()
                    .expect("staging cache populated immediately above");
                return self.copy_and_read_via_staging(staging, &mut dst[..needed], swap_rb);
            }

            let staging = self.create_staging_texture()?;
            self.copy_and_read_via_staging(&staging, &mut dst[..needed], swap_rb)
        }
    }

    /// Tracks and switches the DXGI capture thread to the active Windows input desktop so UAC
    /// prompts and Windows Lock Screen (`Winlogon`) transitions recover automatically when running
    /// with elevated / SYSTEM privileges.
    pub(super) struct CaptureDesktopSync {
        attached_raw: Option<usize>,
        last_name: Vec<u16>,
    }

    impl CaptureDesktopSync {
        pub(super) const fn new() -> Self {
            Self {
                attached_raw: None,
                last_name: Vec::new(),
            }
        }

        pub(super) fn sync_to_input_desktop(&mut self) -> bool {
            // DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_HOOKCONTROL |
            // DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP
            const DESKTOP_FLAGS: u32 = 0x0001 | 0x0002 | 0x0008 | 0x0080 | 0x0100;

            // SAFETY: Win32 `OpenInputDesktop` returns a valid `HDESK` on success.
            let Ok(hdesk) = (unsafe {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(DESKTOP_FLAGS),
                )
            }) else {
                return false;
            };

            let mut name_buf = [0u16; 128];
            let mut needed = 0u32;
            let name_slice = {
                // SAFETY: `hdesk` is valid and `name_buf` is writable.
                let ok = unsafe {
                    GetUserObjectInformationW(
                        HANDLE(hdesk.0),
                        UOI_NAME,
                        Some(name_buf.as_mut_ptr().cast()),
                        (name_buf.len() * size_of::<u16>()) as u32,
                        Some(&raw mut needed),
                    )
                };
                if ok.is_ok() {
                    let units = (needed as usize / size_of::<u16>()).min(name_buf.len());
                    &name_buf[..units]
                } else {
                    &[][..]
                }
            };

            if !name_slice.is_empty() && name_slice == self.last_name.as_slice() {
                // SAFETY: Transient handle is not attached to the thread.
                let _ = unsafe { CloseDesktop(hdesk) };
                return false;
            }

            // SAFETY: Switches this capture thread onto the active input desktop.
            if unsafe { SetThreadDesktop(hdesk) }.is_ok() {
                if let Some(prev_raw) = self.attached_raw.replace(hdesk.0 as usize) {
                    // SAFETY: Previous handle is detached after `SetThreadDesktop`.
                    let _ = unsafe { CloseDesktop(HDESK(prev_raw as *mut c_void)) };
                }
                self.last_name.clear();
                self.last_name.extend_from_slice(name_slice);
                true
            } else {
                // SAFETY: Failed to attach; release immediately.
                let _ = unsafe { CloseDesktop(hdesk) };
                false
            }
        }
    }

    impl Drop for CaptureDesktopSync {
        fn drop(&mut self) {
            if let Some(raw) = self.attached_raw.take() {
                // SAFETY: Best-effort cleanup of last opened `HDESK`.
                let _ = unsafe { CloseDesktop(HDESK(raw as *mut c_void)) };
            }
        }
    }

    struct DxgiDesktopSlot {
        texture: ID3D11Texture2D,
        shared_handle: usize,
        width: u32,
        height: u32,
        format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
        token: Arc<()>,
    }

    pub(super) struct DxgiCaptureInner {
        // Drop order: duplication -> pool/staging/scaler -> context -> device -> _output_lease
        // (children before parent device, and COM teardown before waking any waiting handover).
        duplication: IDXGIOutputDuplication,
        desktop_pool: Vec<DxgiDesktopSlot>,
        staging_cache: StagingTextureCache,
        scale_cache: GpuScaleCache,
        context: Arc<Mutex<ID3D11DeviceContext>>,
        device: ID3D11Device,
        adapter_luid: u64,
        dirty_buf: Vec<RECT>,
        move_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
        _output_lease: crate::dxgi_lease::DxgiOutputLeaseGuard,
    }

    // SAFETY: Unique ownership (`&mut self`); shared immediate context is mutex-guarded via `Arc<Mutex<_>>`.
    unsafe impl Send for DxgiCaptureInner {}

    pub(super) struct DxgiCapturedRaw {
        pub(super) surface: D3d11SurfaceInner,
        pub(super) dirty_rects: Vec<DirtyRect>,
        pub(super) move_rects: Vec<MoveRect>,
        pub(super) is_idle: bool,
    }

    struct OpenedDxgiOutput {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        adapter_luid: u64,
        output1: IDXGIOutput1,
        output_origin: (i32, i32),
    }

    impl DxgiCaptureInner {
        fn open_d3d11_and_output1(display_index: u32) -> HwResult<OpenedDxgiOutput> {
            let (device, context, adapter_luid) = create_d3d11_device()?;

            let dxgi_dev: IDXGIDevice = device
                .cast()
                .map_err(|e| map_win_err("ID3D11Device -> IDXGIDevice failed", &e))?;
            // SAFETY: Valid COM pointer.
            let adapter = unsafe { dxgi_dev.GetAdapter() }
                .map_err(|e| map_win_err("IDXGIDevice::GetAdapter failed", &e))?;
            // SAFETY: Enumerate all outputs on the adapter and select by canonical `DesktopCoordinates`
            // order (primary `(0, 0)` first, then ascending `(left, top)`) so `display_index` matches
            // `DesktopGeometry::from_native` regardless of physical GPU port enumeration order.
            let mut outputs = Vec::new();
            let mut coords = Vec::new();
            for raw_idx in 0..32u32 {
                // SAFETY: Valid adapter handle; `EnumOutputs` returns `DXGI_ERROR_NOT_FOUND` past end.
                match unsafe { adapter.EnumOutputs(raw_idx) } {
                    Ok(out) => {
                        // SAFETY: Read-only output descriptor query on valid `IDXGIOutput`.
                        if let Ok(desc) = unsafe { out.GetDesc() }
                            && desc.AttachedToDesktop.as_bool()
                            && desc.DesktopCoordinates.right > desc.DesktopCoordinates.left
                            && desc.DesktopCoordinates.bottom > desc.DesktopCoordinates.top
                        {
                            coords
                                .push((desc.DesktopCoordinates.left, desc.DesktopCoordinates.top));
                            outputs.push(out);
                        }
                    }
                    Err(_) => break,
                }
            }
            let selected_idx =
                crate::mf_geometry::select_canonical_output_index(&coords, display_index)
                    .ok_or_else(|| {
                        HwError::Capture("IDXGIAdapter::EnumOutputs returned no displays".into())
                    })?;
            let output_origin = coords[selected_idx];
            let output = outputs.swap_remove(selected_idx);
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| map_win_err("IDXGIOutput -> IDXGIOutput1 failed", &e))?;
            Ok(OpenedDxgiOutput {
                device,
                context,
                adapter_luid,
                output1,
                output_origin,
            })
        }

        pub(super) fn start_with_handover(
            display_index: u32,
            handover_budget: Duration,
        ) -> HwResult<Self> {
            ensure_thread_com_initialized();
            let deadline = Instant::now() + handover_budget;
            let preopened = Self::open_d3d11_and_output1(display_index)?;
            let mut leased_origin = preopened.output_origin;
            let leases = crate::dxgi_lease::global_dxgi_output_leases();

            let (initial_lease, mut cached_open) =
                if let Some(lease) = leases.try_acquire(leased_origin) {
                    (lease, Some(preopened))
                } else {
                    // Release our probe D3D11/DXGI handles while waiting for the retiring capture
                    // on this output to drop its `IDXGIOutputDuplication`.
                    drop(preopened);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let lease = leases.acquire_with_budget(leased_origin, remaining)?;
                    (lease, None)
                };
            let mut output_lease = Some(initial_lease);

            let (duplication, device, context, adapter_luid) =
                crate::dxgi_lease::retry_duplicate_output_until(deadline, |_| {
                    let opened = match cached_open.take() {
                        Some(opened) => opened,
                        None => Self::open_d3d11_and_output1(display_index)?,
                    };
                    if opened.output_origin != leased_origin {
                        // Release old lease before acquiring the hotplugged/re-ordered output lease.
                        output_lease.take();
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        let next_lease =
                            leases.acquire_with_budget(opened.output_origin, remaining)?;
                        leased_origin = opened.output_origin;
                        output_lease = Some(next_lease);
                    }
                    // SAFETY: `opened.device` belongs to the adapter that owns `opened.output1`.
                    let dup = unsafe { opened.output1.DuplicateOutput(&opened.device) }
                        .map_err(|e| map_win_err("IDXGIOutput1::DuplicateOutput failed", &e))?;
                    Ok((dup, opened.device, opened.context, opened.adapter_luid))
                })?;
            let output_lease = output_lease.ok_or_else(|| {
                HwError::Capture("DXGI output lease missing after handover".into())
            })?;

            Ok(Self {
                duplication,
                desktop_pool: Vec::with_capacity(3),
                staging_cache: Arc::new(Mutex::new(None)),
                scale_cache: Arc::new(Mutex::new(None)),
                context: Arc::new(Mutex::new(context)),
                device,
                adapter_luid,
                dirty_buf: Vec::with_capacity(64),
                move_buf: Vec::with_capacity(32),
                _output_lease: output_lease,
            })
        }

        fn read_frame_metadata(
            duplication: &IDXGIOutputDuplication,
            dirty_buf: &mut Vec<RECT>,
            move_buf: &mut Vec<DXGI_OUTDUPL_MOVE_RECT>,
            meta_bytes: usize,
        ) -> (Vec<DirtyRect>, Vec<MoveRect>) {
            let mut dirty_rects = Vec::new();
            let mut move_rects = Vec::new();
            if meta_bytes == 0 {
                return (dirty_rects, move_rects);
            }

            // 1. Query MoveRects first (DXGI reports moves separately from dirty rects).
            let max_moves = meta_bytes / size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1;
            if move_buf.len() < max_moves {
                move_buf.resize(max_moves, DXGI_OUTDUPL_MOVE_RECT::default());
            }
            let mut move_bytes_req = 0u32;
            let move_buf_bytes =
                u32::try_from(move_buf.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>())
                    .unwrap_or(u32::MAX);
            // SAFETY: Buffer size matches allocated `move_buf` byte capacity.
            if unsafe {
                duplication.GetFrameMoveRects(
                    move_buf_bytes,
                    move_buf.as_mut_ptr(),
                    &raw mut move_bytes_req,
                )
            }
            .is_ok()
            {
                let count = (move_bytes_req as usize) / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                for mv in &move_buf[..count.min(move_buf.len())] {
                    let dst = mv.DestinationRect;
                    let w = dst.right.saturating_sub(dst.left).max(0) as u32;
                    let h = dst.bottom.saturating_sub(dst.top).max(0) as u32;
                    if w > 0 && h > 0 {
                        move_rects.push(MoveRect::new(
                            mv.SourcePoint.x.max(0) as u32,
                            mv.SourcePoint.y.max(0) as u32,
                            dst.left.max(0) as u32,
                            dst.top.max(0) as u32,
                            w,
                            h,
                        ));
                    }
                }
            }

            // 2. Query DirtyRects.
            let max_dirty = meta_bytes / size_of::<RECT>() + 1;
            if dirty_buf.len() < max_dirty {
                dirty_buf.resize(max_dirty, RECT::default());
            }
            let mut dirty_bytes_req = 0u32;
            let dirty_buf_bytes =
                u32::try_from(dirty_buf.len() * size_of::<RECT>()).unwrap_or(u32::MAX);
            // SAFETY: Buffer size matches allocated `dirty_buf` byte capacity.
            if unsafe {
                duplication.GetFrameDirtyRects(
                    dirty_buf_bytes,
                    dirty_buf.as_mut_ptr(),
                    &raw mut dirty_bytes_req,
                )
            }
            .is_ok()
            {
                let count = (dirty_bytes_req as usize) / size_of::<RECT>();
                for r in &dirty_buf[..count.min(dirty_buf.len())] {
                    let w = r.right.saturating_sub(r.left).max(0) as u32;
                    let h = r.bottom.saturating_sub(r.top).max(0) as u32;
                    if w > 0 && h > 0 {
                        dirty_rects.push(DirtyRect::new(
                            r.left.max(0) as u32,
                            r.top.max(0) as u32,
                            w,
                            h,
                        ));
                    }
                }
            } else {
                // Moves alone would pass for the complete damage.
                move_rects.clear();
            }

            (dirty_rects, move_rects)
        }

        fn create_shared_desktop_texture(
            device: &ID3D11Device,
            src_desc: &D3D11_TEXTURE2D_DESC,
        ) -> HwResult<(ID3D11Texture2D, usize)> {
            // Copy desktop frame into an owned GPU texture so `ReleaseFrame()` can run immediately.
            // Prefer `D3D11_RESOURCE_MISC_SHARED` so `WinMfVideoEncoder` can open it zero-copy on
            // its D3D11 video device without any CPU readback.
            let mut copy_desc = D3D11_TEXTURE2D_DESC {
                Width: src_desc.Width,
                Height: src_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
            };
            let mut owned_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid texture descriptor on `device`.
            let created_shared = unsafe {
                device.CreateTexture2D(&raw const copy_desc, None, Some(&raw mut owned_tex))
            }
            .is_ok();
            if !created_shared {
                copy_desc.MiscFlags = 0;
                // SAFETY: Fallback without cross-device shared flag on virtual adapters.
                unsafe {
                    device.CreateTexture2D(&raw const copy_desc, None, Some(&raw mut owned_tex))
                }
                .map_err(|e| map_win_err("CreateTexture2D GPU copy failed", &e))?;
            }
            let owned_tex = owned_tex
                .ok_or_else(|| HwError::Surface("CreateTexture2D returned null texture".into()))?;
            let shared_handle = if created_shared {
                owned_tex
                    .cast::<IDXGIResource>()
                    .ok()
                    // SAFETY: `owned_tex` was created with `D3D11_RESOURCE_MISC_SHARED`.
                    .and_then(|res| unsafe { res.GetSharedHandle() }.ok())
                    .map_or(0, |h| h.0 as usize)
            } else {
                0
            };
            Ok((owned_tex, shared_handle))
        }

        fn copy_desktop_texture(
            device: &ID3D11Device,
            context: &Arc<Mutex<ID3D11DeviceContext>>,
            desktop_pool: &mut Vec<DxgiDesktopSlot>,
            desktop_tex: &ID3D11Texture2D,
            src_desc: &D3D11_TEXTURE2D_DESC,
        ) -> HwResult<(ID3D11Texture2D, usize, Option<Arc<()>>)> {
            const MAX_POOL_SLOTS: usize = 3;

            // Drop stale pool entries if monitor resolution or format changed.
            if desktop_pool.first().is_some_and(|s| {
                s.width != src_desc.Width
                    || s.height != src_desc.Height
                    || s.format != src_desc.Format
            }) {
                desktop_pool.clear();
            }

            // Reuse an idle pooled shared GPU texture (`Arc::strong_count == 1`) so 60 fps
            // desktop capture performs zero 19.8 MB VRAM allocations per frame.
            let (owned_tex, shared_handle, pool_token) = if let Some(slot) = desktop_pool
                .iter()
                .find(|s| Arc::strong_count(&s.token) == 1)
            {
                (
                    slot.texture.clone(),
                    slot.shared_handle,
                    Some(Arc::clone(&slot.token)),
                )
            } else {
                let (owned_tex, shared_handle) =
                    Self::create_shared_desktop_texture(device, src_desc)?;
                if desktop_pool.len() < MAX_POOL_SLOTS {
                    let token = Arc::new(());
                    desktop_pool.push(DxgiDesktopSlot {
                        texture: owned_tex.clone(),
                        shared_handle,
                        width: src_desc.Width,
                        height: src_desc.Height,
                        format: src_desc.Format,
                        token: Arc::clone(&token),
                    });
                    (owned_tex, shared_handle, Some(token))
                } else {
                    (owned_tex, shared_handle, None)
                }
            };
            {
                let ctx = context
                    .lock()
                    .map_err(|_| HwError::Surface("D3D11 context mutex poisoned".to_owned()))?;
                // SAFETY: Both textures live on `device` with identical dimensions/format;
                // immediate context access is serialized with all `D3d11SurfaceInner` readbacks.
                unsafe {
                    ctx.CopyResource(&owned_tex, desktop_tex);
                    if shared_handle != 0 {
                        // Ensure cross-device `OpenSharedResource` consumers observe the completed copy.
                        ctx.Flush();
                    }
                }
            }
            Ok((owned_tex, shared_handle, pool_token))
        }

        pub(super) fn next_frame(&mut self, timeout_ms: u32) -> HwResult<DxgiCapturedRaw> {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            // SAFETY: Acquires next desktop frame with valid out-params.
            let acquire_res = unsafe {
                self.duplication
                    .AcquireNextFrame(timeout_ms, &raw mut info, &raw mut resource)
            };
            if let Err(err) = acquire_res {
                if err.code() == DXGI_ERROR_ACCESS_LOST {
                    return Err(HwError::Capture(
                        "DXGI desktop duplication access lost (mode change or UAC)".to_owned(),
                    ));
                }
                return Err(map_win_err(
                    "IDXGIOutputDuplication::AcquireNextFrame",
                    &err,
                ));
            }
            let _release_guard = DxgiFrameGuard(&self.duplication);

            let resource = resource.ok_or_else(|| {
                HwError::Capture("AcquireNextFrame succeeded with null desktop resource".to_owned())
            })?;
            let desktop_tex: ID3D11Texture2D = resource
                .cast()
                .map_err(|e| map_win_err("IDXGIResource -> ID3D11Texture2D failed", &e))?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: Valid COM pointer.
            unsafe { desktop_tex.GetDesc(&raw mut src_desc) };

            let (dirty_rects, move_rects) = Self::read_frame_metadata(
                &self.duplication,
                &mut self.dirty_buf,
                &mut self.move_buf,
                info.TotalMetadataBufferSize as usize,
            );
            let (owned_tex, shared_handle, pool_token) = Self::copy_desktop_texture(
                &self.device,
                &self.context,
                &mut self.desktop_pool,
                &desktop_tex,
                &src_desc,
            )?;

            let is_idle =
                info.AccumulatedFrames == 0 && dirty_rects.is_empty() && move_rects.is_empty();

            Ok(DxgiCapturedRaw {
                surface: D3d11SurfaceInner::new(
                    owned_tex,
                    Arc::clone(&self.context),
                    self.device.clone(),
                    src_desc.Width,
                    src_desc.Height,
                    PixelFormat::Bgra8,
                    self.adapter_luid,
                    shared_handle,
                    Some(Arc::clone(&self.staging_cache)),
                    Some(Arc::clone(&self.scale_cache)),
                    pool_token,
                ),
                dirty_rects,
                move_rects,
                is_idle,
            })
        }
    }

    fn enumerate_hw_mft(
        category: GUID,
        input_type: Option<MFT_REGISTER_TYPE_INFO>,
        output_type: Option<MFT_REGISTER_TYPE_INFO>,
    ) -> HwResult<IMFTransform> {
        let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count = 0u32;
        // Include ASYNCMFT because NVIDIA NVENC / AMD AMF / Intel QSV Media Foundation
        // hardware MFTs are implemented as asynchronous MFTs.
        let flags = MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_SORTANDFILTER;

        // SAFETY: Output pointers are valid; returned array is freed with `CoTaskMemFree` below.
        unsafe {
            MFTEnumEx(
                category,
                flags,
                input_type.as_ref().map(|r| &raw const *r),
                output_type.as_ref().map(|r| &raw const *r),
                &raw mut activates,
                &raw mut count,
            )
        }
        .map_err(|e| map_win_err("MFTEnumEx failed", &e))?;

        let mut selected: Option<IMFTransform> = None;
        if !activates.is_null() {
            if count > 0 {
                // SAFETY: `MFTEnumEx` allocated an array of `count` `IMFActivate` pointers via COM allocator.
                let slice = unsafe { slice::from_raw_parts_mut(activates, count as usize) };
                for slot in slice.iter_mut() {
                    if let Some(act) = slot.take()
                        && selected.is_none()
                    {
                        // SAFETY: Activating the enumerated hardware MFT.
                        if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
                            selected = Some(mft);
                        }
                    }
                }
            }
            // SAFETY: Always free the non-null array pointer returned by `MFTEnumEx` (even if `count == 0`).
            unsafe { CoTaskMemFree(Some(activates.cast())) };
        }

        selected.ok_or_else(|| {
            HwError::Unsupported("no matching Windows Media Foundation hardware MFT found".into())
        })
    }

    pub(super) fn probe_hw_video_decoder(codec: VideoCodec) -> bool {
        ensure_thread_com_initialized();
        let Ok(_mf) = MfSessionGuard::startup() else {
            return false;
        };
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: codec_to_mf_guid(codec),
        };
        enumerate_hw_mft(MFT_CATEGORY_VIDEO_DECODER, Some(in_info), None).is_ok()
    }

    pub(super) fn probe_hw_video_encoder(codec: VideoCodec) -> bool {
        ensure_thread_com_initialized();
        let Ok(_mf) = MfSessionGuard::startup() else {
            return false;
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: codec_to_mf_guid(codec),
        };
        enumerate_hw_mft(MFT_CATEGORY_VIDEO_ENCODER, None, Some(out_info)).is_ok()
    }

    fn unlock_async_mft_if_needed(mft: &IMFTransform) -> Option<IMFMediaEventGenerator> {
        // SAFETY: Querying `MF_TRANSFORM_ASYNC` and unlocking `MF_TRANSFORM_ASYNC_UNLOCK` per MF spec.
        let attrs = unsafe { mft.GetAttributes() }.ok()?;
        let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0);
        if is_async == 0 {
            return None;
        }
        let _ = unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
        mft.cast::<IMFMediaEventGenerator>().ok()
    }

    #[allow(clippy::many_single_char_names)]
    fn bgra_to_nv12_bt709_stripe(
        width: usize,
        bgra_stripe: &[u8],
        y_stripe: &mut [u8],
        uv_stripe: &mut [u8],
    ) {
        let row_bytes = width * 4;
        let pair_count = uv_stripe.len() / width;
        for pair in 0..pair_count {
            let r0 = &bgra_stripe[(pair * 2) * row_bytes..(pair * 2 + 1) * row_bytes];
            let r1 = &bgra_stripe[(pair * 2 + 1) * row_bytes..(pair * 2 + 2) * row_bytes];
            let (y0, y1) = y_stripe[(pair * 2) * width..(pair * 2 + 2) * width].split_at_mut(width);
            let uv = &mut uv_stripe[pair * width..(pair + 1) * width];

            for col2 in 0..(width / 2) {
                let p0 = col2 * 8;
                let p1 = p0 + 4;

                let b00 = i32::from(r0[p0]);
                let g00 = i32::from(r0[p0 + 1]);
                let r00 = i32::from(r0[p0 + 2]);
                let b01 = i32::from(r0[p1]);
                let g01 = i32::from(r0[p1 + 1]);
                let r01 = i32::from(r0[p1 + 2]);

                let b10 = i32::from(r1[p0]);
                let g10 = i32::from(r1[p0 + 1]);
                let r10 = i32::from(r1[p0 + 2]);
                let b11 = i32::from(r1[p1]);
                let g11 = i32::from(r1[p1 + 1]);
                let r11 = i32::from(r1[p1 + 2]);

                // BT.709 limited-range integer matrix (matches Apple VideoToolbox NV12).
                let c0 = col2 * 2;
                y0[c0] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
                y0[c0 + 1] =
                    (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
                y1[c0] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
                y1[c0 + 1] =
                    (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

                let b = (b00 + b01 + b10 + b11 + 2) >> 2;
                let g = (g00 + g01 + g10 + g11 + 2) >> 2;
                let r = (r00 + r01 + r10 + r11 + 2) >> 2;
                let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                uv[c0] = u.clamp(16, 240) as u8;
                uv[c0 + 1] = v.clamp(16, 240) as u8;
            }
        }
    }

    fn bgra_to_nv12_bt709(width: u32, height: u32, bgra: &[u8], out_nv12: &mut Vec<u8>) {
        let w = width as usize;
        let h = height as usize;
        let y_len = w * h;
        let uv_len = w * (h / 2);
        let total = y_len + uv_len;
        if out_nv12.len() != total {
            out_nv12.resize(total, 0);
        }
        let (y_plane, uv_plane) = out_nv12.split_at_mut(y_len);
        let total_pairs = h / 2;
        if total_pairs < 64 {
            bgra_to_nv12_bt709_stripe(w, bgra, y_plane, uv_plane);
            return;
        }
        let stripes = 8usize.min(total_pairs);
        let pairs_per_stripe = total_pairs.div_ceil(stripes);
        let bgra_chunk_len = pairs_per_stripe * 2 * w * 4;
        let y_chunk_len = pairs_per_stripe * 2 * w;
        let uv_chunk_len = pairs_per_stripe * w;

        std::thread::scope(|scope| {
            let mut bgra_iter = bgra.chunks(bgra_chunk_len);
            let mut y_iter = y_plane.chunks_mut(y_chunk_len);
            let mut uv_iter = uv_plane.chunks_mut(uv_chunk_len);
            for _ in 0..stripes {
                if let (Some(b), Some(y), Some(uv)) =
                    (bgra_iter.next(), y_iter.next(), uv_iter.next())
                {
                    scope.spawn(move || bgra_to_nv12_bt709_stripe(w, b, y, uv));
                }
            }
        });
    }

    fn prepare_mft_output_buffer(mft: &IMFTransform) -> HwResult<MFT_OUTPUT_DATA_BUFFER> {
        // SAFETY: Queries whether the MFT allocates its own output samples.
        let info = unsafe { mft.GetOutputStreamInfo(0) }
            .map_err(|e| map_win_err("GetOutputStreamInfo failed", &e))?;
        let provides = (info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;
        let sample = if provides {
            None
        } else {
            let alloc_size = info.cbSize.max(65_536);
            // SAFETY: Allocates caller-owned output sample required by sync MFTs.
            let s = unsafe { MFCreateSample() }
                .map_err(|e| map_win_err("MFCreateSample (output) failed", &e))?;
            let b = unsafe { MFCreateMemoryBuffer(alloc_size) }
                .map_err(|e| map_win_err("MFCreateMemoryBuffer (output) failed", &e))?;
            unsafe { s.AddBuffer(&b) }
                .map_err(|e| map_win_err("IMFSample::AddBuffer (output) failed", &e))?;
            Some(s)
        };
        Ok(MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        })
    }

    fn clamp_u8(v: i32) -> u8 {
        v.clamp(0, 255) as u8
    }

    fn copy_or_swap_bgra_stripe(
        src: &[u8],
        src_pitch: usize,
        width_px: usize,
        dst: &mut [u8],
        swap_rb: bool,
    ) {
        let row_bytes = width_px * 4;
        let rows = dst.len() / row_bytes;
        for row in 0..rows {
            let src_row = &src[row * src_pitch..row * src_pitch + row_bytes];
            let dst_row = &mut dst[row * row_bytes..(row + 1) * row_bytes];
            if swap_rb {
                let (src_px, _) = src_row.as_chunks::<4>();
                let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                    let px = u32::from_le_bytes(*s);
                    let rgba = (px & 0x0000_FF00)
                        | ((px & 0x00FF_0000) >> 16)
                        | ((px & 0x0000_00FF) << 16)
                        | 0xFF00_0000;
                    *d = rgba.to_le_bytes();
                }
            } else {
                dst_row.copy_from_slice(src_row);
            }
        }
    }

    fn copy_or_swap_bgra_strided(
        src: &[u8],
        src_pitch: usize,
        width_px: usize,
        height_px: usize,
        dst: &mut [u8],
        swap_rb: bool,
    ) {
        // Single-pass zero-spawn conversion: spawning OS threads via `std::thread::scope` per
        // video frame incurred 2-15ms Windows scheduler preemption spikes on 60fps streams, whereas
        // this tight 32-bit word swizzle auto-vectorizes in <0.5ms on a single thread.
        let _ = height_px;
        copy_or_swap_bgra_stripe(src, src_pitch, width_px, dst, swap_rb);
    }

    #[allow(clippy::too_many_arguments)]
    fn nv12_to_rgb32_stripe(
        y_stripe: &[u8],
        y_stride: usize,
        uv_stripe: &[u8],
        uv_stride: usize,
        width_px: usize,
        dst_stripe: &mut [u8],
        swap_rb: bool,
    ) {
        let row_bytes = width_px * 4;
        let rows = dst_stripe.len() / row_bytes;
        let uv_rows = uv_stripe.len() / uv_stride.max(1);
        for row in 0..rows {
            let y_row = &y_stripe[row * y_stride..row * y_stride + width_px];
            let uv_idx = (row >> 1).min(uv_rows.saturating_sub(1));
            let uv_row = &uv_stripe[uv_idx * uv_stride..];
            let out_row = &mut dst_stripe[row * row_bytes..(row + 1) * row_bytes];
            for (col, &y_val) in y_row.iter().enumerate().take(width_px) {
                let cx = col >> 1;
                let luma = i32::from(y_val) - 16;
                let cb = i32::from(uv_row[cx * 2]) - 128;
                let cr = i32::from(uv_row[cx * 2 + 1]) - 128;
                let y_scaled = 1192 * luma + 512;
                let red = clamp_u8((y_scaled + 1836 * cr) >> 10);
                let green = clamp_u8((y_scaled - 218 * cb - 546 * cr) >> 10);
                let blue = clamp_u8((y_scaled + 2163 * cb) >> 10);
                let off = col * 4;
                if swap_rb {
                    out_row[off] = red;
                    out_row[off + 1] = green;
                    out_row[off + 2] = blue;
                    out_row[off + 3] = 255;
                } else {
                    out_row[off] = blue;
                    out_row[off + 1] = green;
                    out_row[off + 2] = red;
                    out_row[off + 3] = 255;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn nv12_to_bgra_or_rgba_strided(
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        width: u32,
        height: u32,
        dst: &mut [u8],
        swap_rb: bool,
    ) -> HwResult<()> {
        let width_px = width as usize;
        let height_px = height as usize;
        let bgra_len = PixelFormat::bgra_byte_len(width, height)?;
        let uv_h = height_px.div_ceil(2);
        let min_uv_stride = width_px.div_ceil(2) * 2;
        if y_stride < width_px || uv_stride < min_uv_stride {
            return Err(HwError::Surface(
                "NV12 stride smaller than frame dimensions".to_owned(),
            ));
        }
        let y_needed = height_px
            .checked_mul(y_stride)
            .ok_or_else(|| HwError::Surface("NV12 Y plane length overflow".to_owned()))?;
        let uv_needed = uv_h
            .checked_mul(uv_stride)
            .ok_or_else(|| HwError::Surface("NV12 UV plane length overflow".to_owned()))?;
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed || dst.len() < bgra_len {
            return Err(HwError::Surface(format!(
                "NV12 buffer too short (y={}/{}, uv={}/{}, dst={}/{})",
                y_plane.len(),
                y_needed,
                uv_plane.len(),
                uv_needed,
                dst.len(),
                bgra_len
            )));
        }

        let dst_slice = &mut dst[..bgra_len];
        let total_pairs = height_px / 2;
        if total_pairs < 64 || !height_px.is_multiple_of(2) {
            nv12_to_rgb32_stripe(
                &y_plane[..y_needed],
                y_stride,
                &uv_plane[..uv_needed],
                uv_stride,
                width_px,
                dst_slice,
                swap_rb,
            );
            return Ok(());
        }

        let stripes = 8usize.min(total_pairs);
        let pairs_per_stripe = total_pairs.div_ceil(stripes);
        let y_chunk = pairs_per_stripe * 2 * y_stride;
        let uv_chunk = pairs_per_stripe * uv_stride;
        let dst_chunk = pairs_per_stripe * 2 * width_px * 4;

        std::thread::scope(|scope| {
            let mut y_iter = y_plane[..y_needed].chunks(y_chunk);
            let mut uv_iter = uv_plane[..uv_needed].chunks(uv_chunk);
            let mut dst_iter = dst_slice.chunks_mut(dst_chunk);
            for _ in 0..stripes {
                if let (Some(y_s), Some(uv_s), Some(d_s)) =
                    (y_iter.next(), uv_iter.next(), dst_iter.next())
                {
                    scope.spawn(move || {
                        nv12_to_rgb32_stripe(
                            y_s, y_stride, uv_s, uv_stride, width_px, d_s, swap_rb,
                        );
                    });
                }
            }
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn p010_to_bgra_or_rgba_strided(
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        width: u32,
        height: u32,
        dst: &mut [u8],
        swap_rb: bool,
    ) -> HwResult<()> {
        let width_px = width as usize;
        let height_px = height as usize;
        let bgra_len = PixelFormat::bgra_byte_len(width, height)?;
        let uv_h = height_px.div_ceil(2);
        let min_y_stride = width_px * 2;
        let min_uv_stride = width_px.div_ceil(2) * 4;
        if y_stride < min_y_stride || uv_stride < min_uv_stride {
            return Err(HwError::Surface(
                "P010 stride smaller than frame dimensions".to_owned(),
            ));
        }
        let y_needed = height_px
            .checked_mul(y_stride)
            .ok_or_else(|| HwError::Surface("P010 Y plane length overflow".to_owned()))?;
        let uv_needed = uv_h
            .checked_mul(uv_stride)
            .ok_or_else(|| HwError::Surface("P010 UV plane length overflow".to_owned()))?;
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed || dst.len() < bgra_len {
            return Err(HwError::Surface("P010 buffer too short".to_owned()));
        }

        // MSB-aligned 10-bit P010: high byte of each little-endian `u16` carries the 8-bit BT.709
        // luma/chroma value directly (`sample >> 8`).
        for row in 0..height_px {
            let y_row = &y_plane[row * y_stride..row * y_stride + min_y_stride];
            let uv_row = &uv_plane[(row >> 1) * uv_stride..(row >> 1) * uv_stride + min_uv_stride];
            let out_row = &mut dst[row * width_px * 4..(row + 1) * width_px * 4];
            for col in 0..width_px {
                let cx = col >> 1;
                let luma = i32::from(y_row[col * 2 + 1]) - 16;
                let cb = i32::from(uv_row[cx * 4 + 1]) - 128;
                let cr = i32::from(uv_row[cx * 4 + 3]) - 128;
                let y_scaled = 1192 * luma + 512;
                let red = clamp_u8((y_scaled + 1836 * cr) >> 10);
                let green = clamp_u8((y_scaled - 218 * cb - 546 * cr) >> 10);
                let blue = clamp_u8((y_scaled + 2163 * cb) >> 10);
                let off = col * 4;
                if swap_rb {
                    out_row[off] = red;
                    out_row[off + 1] = green;
                    out_row[off + 2] = blue;
                    out_row[off + 3] = 255;
                } else {
                    out_row[off] = blue;
                    out_row[off + 1] = green;
                    out_row[off + 2] = red;
                    out_row[off + 3] = 255;
                }
            }
        }
        Ok(())
    }

    fn nv12_to_bgra(nv12: &[u8], width: u32, height: u32) -> HwResult<Vec<u8>> {
        let width_px = width as usize;
        let height_px = height as usize;
        let y_len = width_px
            .checked_mul(height_px)
            .ok_or_else(|| HwError::Surface("NV12 plane dimensions overflow".to_owned()))?;
        let uv_stride = width_px.div_ceil(2) * 2;
        let bgra_len = PixelFormat::bgra_byte_len(width, height)?;
        if nv12.len() < y_len {
            return Err(HwError::Surface(format!(
                "decoded NV12 buffer too short: need >= {y_len}, got {}",
                nv12.len()
            )));
        }
        let mut bgra = vec![0u8; bgra_len];
        let (y_plane, uv_plane) = nv12.split_at(y_len);
        nv12_to_bgra_or_rgba_strided(
            y_plane, width_px, uv_plane, uv_stride, width, height, &mut bgra, false,
        )?;
        Ok(bgra)
    }

    struct GpuNv12Slot {
        output_view: ID3D11VideoProcessorOutputView,
        texture: ID3D11Texture2D,
        contig_len: u32,
    }

    /// D3D11 `ID3D11VideoProcessor`-backed GPU BGRA8 -> NV12 (BT.709) converter feeding
    /// zero-copy `MFCreateDXGISurfaceBuffer` textures directly into hardware NVENC/AMF/QSV MFTs.
    struct GpuBgraToNv12 {
        // Drop children before video_ctx / video_device.
        nv12_slots: Vec<GpuNv12Slot>,
        bgra_upload_view: ID3D11VideoProcessorInputView,
        bgra_upload_tex: ID3D11Texture2D,
        processor: ID3D11VideoProcessor,
        enumerator: ID3D11VideoProcessorEnumerator,
        video_ctx: ID3D11VideoContext,
        video_device: ID3D11VideoDevice,
        next_slot: usize,
        width: u32,
        height: u32,
    }

    impl GpuBgraToNv12 {
        fn create_nv12_slot(
            device: &ID3D11Device,
            video_device: &ID3D11VideoDevice,
            enumerator: &ID3D11VideoProcessorEnumerator,
            width: u32,
            height: u32,
            ov_desc: &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        ) -> HwResult<GpuNv12Slot> {
            let fallback_len = width.saturating_mul(height).saturating_mul(3) / 2;
            // Per D3D11 Video spec, `DXGI_FORMAT_NV12` used with `CreateVideoProcessorOutputView`
            // should use `D3D11_BIND_RENDER_TARGET` alone (NVIDIA rejects `SHADER_RESOURCE` on VP OV).
            let nv12_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut nv12_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid NV12 render-target texture descriptor.
            unsafe { device.CreateTexture2D(&raw const nv12_desc, None, Some(&raw mut nv12_tex)) }
                .map_err(|e| map_win_err("CreateTexture2D (NV12) failed", &e))?;
            let nv12_tex = nv12_tex
                .ok_or_else(|| HwError::Surface("NV12 pool texture returned null".into()))?;

            let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: Valid NV12 texture and output view descriptor.
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &nv12_tex,
                    enumerator,
                    ov_desc,
                    Some(&raw mut output_view),
                )
            }
            .map_err(|e| map_win_err("CreateVideoProcessorOutputView (NV12) failed", &e))?;
            let output_view = output_view
                .ok_or_else(|| HwError::Surface("NV12 output view returned null".into()))?;

            // Probe exact Media Foundation 2D contiguous length once per slot.
            // SAFETY: Wraps `nv12_tex` in a temporary DXGI surface buffer to query length.
            let contig_len =
                unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12_tex, 0, false) }
                    .ok()
                    .and_then(|b| b.cast::<IMF2DBuffer>().ok())
                    .and_then(|b2d| unsafe { b2d.GetContiguousLength() }.ok())
                    .unwrap_or(fallback_len);

            Ok(GpuNv12Slot {
                output_view,
                texture: nv12_tex,
                contig_len,
            })
        }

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
                let mut bgra_upload_tex: Option<ID3D11Texture2D> = None;
                // SAFETY: Valid BGRA texture descriptor on `device`.
                let tex_res = unsafe {
                    device.CreateTexture2D(
                        &raw const bgra_desc,
                        None,
                        Some(&raw mut bgra_upload_tex),
                    )
                };
                let Ok(()) = tex_res else {
                    last_err = tex_res
                        .err()
                        .map(|e| map_win_err("CreateTexture2D (BGRA)", &e));
                    continue;
                };
                let Some(bgra_upload_tex) = bgra_upload_tex else {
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
                let mut bgra_upload_view: Option<ID3D11VideoProcessorInputView> = None;
                // SAFETY: Valid BGRA texture and input view descriptor.
                let iv_res = unsafe {
                    video_device.CreateVideoProcessorInputView(
                        &bgra_upload_tex,
                        enumerator,
                        &raw const iv_desc,
                        Some(&raw mut bgra_upload_view),
                    )
                };
                match (iv_res, bgra_upload_view) {
                    (Ok(()), Some(view)) => return Ok((bgra_upload_tex, view)),
                    (Err(e), _) => {
                        last_err = Some(map_win_err("CreateVideoProcessorInputView (BGRA)", &e));
                    }
                    _ => {}
                }
            }
            Err(last_err.unwrap_or_else(|| {
                HwError::Surface("BGRA input view creation returned null".into())
            }))
        }

        fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            width: u32,
            height: u32,
            fps: u32,
        ) -> HwResult<Self> {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| map_win_err("ID3D11Device -> ID3D11VideoDevice failed", &e))?;
            let video_ctx: ID3D11VideoContext = context
                .cast()
                .map_err(|e| map_win_err("ID3D11DeviceContext -> ID3D11VideoContext failed", &e))?;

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
                    .map_err(|e| map_win_err("CreateVideoProcessorEnumerator failed", &e))?;
            // SAFETY: Creates hardware video processor instance 0.
            let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| map_win_err("CreateVideoProcessor failed", &e))?;

            // Configure RGB full-range (0..255) -> YCbCr BT.709 studio-range (16..235) to match
            // Apple VideoToolbox NV12 BT.709 colorimetry.
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            };
            // SAFETY: Valid color space structs for active `processor`; disable GPU driver video
            // auto-processing filters so encoded video matches lossless SettleRefine colors 1:1.
            unsafe {
                video_ctx.VideoProcessorSetStreamColorSpace(&processor, 0, &raw const in_cs);
                video_ctx.VideoProcessorSetOutputColorSpace(&processor, &raw const out_cs);
                video_ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            }

            let (bgra_upload_tex, bgra_upload_view) =
                Self::create_bgra_upload_input(device, &video_device, &enumerator, width, height)?;

            // Ring pool of 4 NV12 textures so pipelined async NVENC frames never overwrite an
            // in-flight reference surface.
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut nv12_slots = Vec::with_capacity(4);
            for _ in 0..4 {
                nv12_slots.push(Self::create_nv12_slot(
                    device,
                    &video_device,
                    &enumerator,
                    width,
                    height,
                    &ov_desc,
                )?);
            }

            Ok(Self {
                nv12_slots,
                bgra_upload_view,
                bgra_upload_tex,
                processor,
                enumerator,
                video_ctx,
                video_device,
                next_slot: 0,
                width,
                height,
            })
        }

        fn blt_view_to_nv12_buffer(
            &mut self,
            context: &ID3D11DeviceContext,
            input_view: &ID3D11VideoProcessorInputView,
        ) -> HwResult<IMFMediaBuffer> {
            let slot_idx = self.next_slot;
            self.next_slot = (self.next_slot + 1) % self.nv12_slots.len();
            let slot = &self.nv12_slots[slot_idx];

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input_view.clone())),
                ..D3D11_VIDEO_PROCESSOR_STREAM::default()
            };
            // SAFETY: Valid video processor, output view, and single enabled input stream.
            let blt_res = unsafe {
                self.video_ctx.VideoProcessorBlt(
                    &self.processor,
                    &slot.output_view,
                    0,
                    slice::from_ref(&stream),
                )
            };
            // SAFETY: Release our `ManuallyDrop` reference unconditionally to avoid COM leaks.
            let _ = unsafe { ManuallyDrop::take(&mut stream.pInputSurface) };
            blt_res.map_err(|e| map_win_err("ID3D11VideoContext::VideoProcessorBlt failed", &e))?;

            // Flush immediate context so async NVENC MFT threads observe completed NV12 writes.
            // SAFETY: Valid immediate D3D11 context.
            unsafe { context.Flush() };

            // SAFETY: Wraps the converted GPU NV12 texture zero-copy into an `IMFMediaBuffer`.
            let buf = unsafe {
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &slot.texture, 0, false)
            }
            .map_err(|e| map_win_err("MFCreateDXGISurfaceBuffer (NV12) failed", &e))?;
            // SAFETY: `MFCreateDXGISurfaceBuffer` initializes current length to 0; set exact 2D length.
            unsafe { buf.SetCurrentLength(slot.contig_len) }
                .map_err(|e| map_win_err("IMFMediaBuffer::SetCurrentLength (NV12) failed", &e))?;
            Ok(buf)
        }

        fn convert_bgra_slice(
            &mut self,
            context: &ID3D11DeviceContext,
            bgra: &[u8],
        ) -> HwResult<IMFMediaBuffer> {
            let needed = PixelFormat::bgra_byte_len(self.width, self.height)?;
            if bgra.len() < needed {
                return Err(HwError::InvalidInput(format!(
                    "BGRA slice too small for GPU upload: need {needed}, got {}",
                    bgra.len()
                )));
            }
            // SAFETY: Uploads tightly-packed BGRA8 frame directly to VRAM texture (`UpdateSubresource`).
            unsafe {
                context.UpdateSubresource(
                    &self.bgra_upload_tex,
                    0,
                    None,
                    bgra.as_ptr().cast(),
                    self.width * 4,
                    0,
                );
            }
            let view = self.bgra_upload_view.clone();
            self.blt_view_to_nv12_buffer(context, &view)
        }

        fn convert_shared_dxgi(
            &mut self,
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            shared_handle: usize,
        ) -> HwResult<IMFMediaBuffer> {
            if shared_handle == 0 {
                return Err(HwError::Surface("surface has no shared DXGI handle".into()));
            }
            let mut shared_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Opens cross-device shared BGRA texture produced by `WinDxgiCaptureSource`.
            unsafe {
                device.OpenSharedResource(HANDLE(shared_handle as *mut _), &raw mut shared_tex)
            }
            .map_err(|e| map_win_err("ID3D11Device::OpenSharedResource failed", &e))?;
            let shared_tex = shared_tex
                .ok_or_else(|| HwError::Surface("OpenSharedResource returned null".into()))?;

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
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            // SAFETY: Creates transient input view for the shared DXGI texture.
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &shared_tex,
                    &self.enumerator,
                    &raw const iv_desc,
                    Some(&raw mut input_view),
                )
            }
            .map_err(|e| map_win_err("CreateVideoProcessorInputView (shared) failed", &e))?;
            let input_view = input_view
                .ok_or_else(|| HwError::Surface("shared DXGI input view returned null".into()))?;

            self.blt_view_to_nv12_buffer(context, &input_view)
        }
    }

    /// Checks strict `S_OK` support on `ICodecAPI::IsSupported` (rejecting both `E_NOTIMPL` and
    /// `S_FALSE`, since `HRESULT::is_ok()` treats `S_FALSE` as success).
    fn codec_api_is_supported(codec_api: &ICodecAPI, guid: &GUID) -> bool {
        // SAFETY: `codec_api` is a live `ICodecAPI` interface; vtable call preserves exact HRESULT.
        let hr = unsafe { (Interface::vtable(codec_api).IsSupported)(codec_api.as_raw(), guid) };
        hr == S_OK
    }

    fn variant_to_u32(var: &VARIANT) -> Option<u32> {
        // SAFETY: Inspects the `VARIANT` tag before reading the matching union field.
        unsafe {
            let inner = &var.Anonymous.Anonymous;
            if inner.vt == VT_UI4 {
                Some(inner.Anonymous.ulVal)
            } else if inner.vt == VT_I4 {
                u32::try_from(inner.Anonymous.lVal).ok()
            } else {
                None
            }
        }
    }

    pub(super) struct MfEncodedUnit {
        pub(super) payload: Vec<u8>,
        pub(super) encode_latency_us: u64,
        pub(super) actual_is_idr: bool,
        pub(super) is_ltr_marked: bool,
        pub(super) recovery_verified: bool,
    }

    pub(super) struct MfEncoderInner {
        // Drop order: release event generator, MFT, GPU converter, DXGI device manager, context,
        // and D3D11 device BEFORE `MFShutdown()`.
        async_gen: Option<IMFMediaEventGenerator>,
        mft: IMFTransform,
        gpu_nv12: Option<GpuBgraToNv12>,
        gpu_nv12_diag: String,
        _dxgi_mgr: IMFDXGIDeviceManager,
        context: ID3D11DeviceContext,
        device: ID3D11Device,
        _mf: MfSessionGuard,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        frame_index: u64,
        input_is_nv12: bool,
        pending_need_input: u32,
        ltr: MfLtrTracker,
        bgra_scratch: Vec<u8>,
        nv12_scratch: Vec<u8>,
    }

    // SAFETY: Unique ownership; all mutating methods require `&mut self`.
    unsafe impl Send for MfEncoderInner {}

    impl MfEncoderInner {
        fn configure_mft_types(
            mft: &IMFTransform,
            codec: VideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
        ) -> HwResult<bool> {
            // SAFETY: Creating and populating Media Foundation output media type.
            let out_type: IMFMediaType = unsafe { MFCreateMediaType() }
                .map_err(|e| map_win_err("MFCreateMediaType (output) failed", &e))?;
            let codec_guid = codec_to_mf_guid(codec);
            unsafe {
                out_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| map_win_err("SetGUID MAJOR_TYPE", &e))?;
                out_type
                    .SetGUID(&MF_MT_SUBTYPE, &raw const codec_guid)
                    .map_err(|e| map_win_err("SetGUID SUBTYPE", &e))?;
                out_type
                    .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
                    .map_err(|e| map_win_err("SetUINT32 AVG_BITRATE", &e))?;
                out_type
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| map_win_err("SetUINT32 INTERLACE_MODE", &e))?;
                out_type
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(width, height))
                    .map_err(|e| map_win_err("SetUINT64 FRAME_SIZE", &e))?;
                out_type
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(fps, 1))
                    .map_err(|e| map_win_err("SetUINT64 FRAME_RATE", &e))?;
                mft.SetOutputType(0, &out_type, 0)
                    .map_err(|e| map_win_err("IMFTransform::SetOutputType failed", &e))?;
            }

            // Configure uncompressed input type (prefer NV12, fallback ARGB32).
            for (subtype, is_nv12, stride) in [
                (MFVideoFormat_NV12, true, width),
                (MFVideoFormat_ARGB32, false, width * 4),
            ] {
                // SAFETY: Creating and setting input media type on MFT.
                let in_type = unsafe { MFCreateMediaType() }
                    .map_err(|e| map_win_err("MFCreateMediaType (input) failed", &e))?;
                let ok = unsafe {
                    in_type
                        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                        .is_ok()
                        && in_type.SetGUID(&MF_MT_SUBTYPE, &raw const subtype).is_ok()
                        && in_type
                            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                            .is_ok()
                        && in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride).is_ok()
                        && in_type
                            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(width, height))
                            .is_ok()
                        && in_type
                            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64_pair(fps, 1))
                            .is_ok()
                        && mft.SetInputType(0, &in_type, 0).is_ok()
                };
                if ok {
                    return Ok(is_nv12);
                }
            }
            Err(HwError::Codec(
                "Windows MF hardware encoder rejected NV12 and ARGB32 input types".to_owned(),
            ))
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn create(
            codec: VideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
            low_latency: bool,
            max_keyframe_interval: u32,
        ) -> HwResult<Self> {
            ensure_thread_com_initialized();
            let mf = MfSessionGuard::startup()?;
            let (device, context, _luid) = create_d3d11_device()?;

            let mut reset_token = 0u32;
            let mut dxgi_mgr: Option<IMFDXGIDeviceManager> = None;
            // SAFETY: Standard Media Foundation DXGI device manager creation.
            unsafe { MFCreateDXGIDeviceManager(&raw mut reset_token, &raw mut dxgi_mgr) }
                .map_err(|e| map_win_err("MFCreateDXGIDeviceManager failed", &e))?;
            let dxgi_mgr = dxgi_mgr
                .ok_or_else(|| HwError::Codec("MFCreateDXGIDeviceManager returned null".into()))?;
            // SAFETY: Associates `device` with `dxgi_mgr` using its reset token.
            unsafe { dxgi_mgr.ResetDevice(&device, reset_token) }
                .map_err(|e| map_win_err("IMFDXGIDeviceManager::ResetDevice failed", &e))?;

            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: codec_to_mf_guid(codec),
            };
            let mft = enumerate_hw_mft(MFT_CATEGORY_VIDEO_ENCODER, None, Some(out_info))?;
            // Unlock async hardware MFT (NVIDIA NVENC / AMD AMF / Intel QSV) BEFORE configuring types.
            let async_gen = unlock_async_mft_if_needed(&mft);

            // Bind D3D11 manager for zero-copy hardware surface input (best-effort).
            // SAFETY: Passing `IMFDXGIDeviceManager` raw interface pointer per MF spec.
            let mut d3d_mgr_res = unsafe {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize)
            };

            if low_latency {
                // SAFETY: Setting `MF_LOW_LATENCY` and low-latency `ICodecAPI` knobs on the MFT.
                if let Ok(attrs) = unsafe { mft.GetAttributes() } {
                    let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
                }
                if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                    let ll_val = VARIANT::from(true);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &raw const ll_val)
                    };
                    let bframes_val = VARIANT::from(0u32);
                    let _ = unsafe {
                        codec_api.SetValue(
                            &CODECAPI_AVEncMPVDefaultBPictureCount,
                            &raw const bframes_val,
                        )
                    };
                    // Balanced-high perceptual quality (65/100) for crisp desktop text instead of
                    // `0` (lowest quality), while keeping `AVLowLatencyMode` + 0 B-frames active.
                    let speed_val = VARIANT::from(65u32);
                    let _ = unsafe {
                        codec_api
                            .SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &raw const speed_val)
                    };
                    let rc_val = VARIANT::from(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &raw const rc_val)
                    };
                    // Infinite GOP (`max_keyframe_interval == 0`) maps to a very large GOP size
                    // so hardware MFT drivers (Intel QSV / AMD AMF) do not fall back to a 1-2 s
                    // periodic IDR default that causes periodic sharpness pulsing.
                    let gop_size = if max_keyframe_interval == 0 {
                        600_000u32
                    } else {
                        max_keyframe_interval
                    };
                    let gop_val = VARIANT::from(gop_size);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &raw const gop_val)
                    };
                    let br_val = VARIANT::from(bitrate_bps);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &raw const br_val)
                    };
                    // Relaxed 3-frame VBV + 1.5x peak bitrate headroom so detailed scrolling frames
                    // retain sharp text edges without starving quantization.
                    let max_br = bitrate_bps.saturating_mul(3) / 2;
                    let max_br_val = VARIANT::from(max_br);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &raw const max_br_val)
                    };
                    let frame_bytes = ((u64::from(bitrate_bps) / 8) / u64::from(fps.max(1)))
                        .saturating_mul(3);
                    let vbv_val = VARIANT::from(frame_bytes.clamp(16_384, u64::from(u32::MAX)) as u32);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonBufferSize, &raw const vbv_val)
                    };
                }
            }

            let input_is_nv12 =
                Self::configure_mft_types(&mft, codec, width, height, fps, bitrate_bps)?;

            if d3d_mgr_res.is_err() {
                // Retry binding D3D11 manager after media types are set (some MFTs require this order).
                // SAFETY: Valid `IMFDXGIDeviceManager` raw pointer.
                d3d_mgr_res = unsafe {
                    mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize)
                };
            }

            // Probe and enable hardware MFT LTR buffer control (AMD AMF / Intel QSV H.264/HEVC)
            // after media types and D3D11 device manager are bound, before streaming starts.
            let ltr_num_frames = Self::probe_and_enable_ltr(&mft, codec);
            let ltr = MfLtrTracker::new(ltr_num_frames);

            // Build GPU D3D11 VideoProcessor BGRA -> NV12 converter when the MFT accepts DXGI NV12.
            let (gpu_nv12, gpu_nv12_diag) = if !input_is_nv12 {
                (None, "input_not_nv12".to_owned())
            } else if let Err(ref e) = d3d_mgr_res {
                (None, format!("set_d3d_mgr_err={e}"))
            } else {
                match GpuBgraToNv12::new(&device, &context, width, height, fps) {
                    Ok(vp) => (Some(vp), "ok".to_owned()),
                    Err(e) => (None, format!("vp_init_err={e}")),
                }
            };

            // SAFETY: Notifying MFT that streaming is starting.
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            Ok(Self {
                async_gen,
                mft,
                gpu_nv12,
                gpu_nv12_diag,
                _dxgi_mgr: dxgi_mgr,
                context,
                device,
                _mf: mf,
                codec,
                width,
                height,
                fps,
                frame_index: 0,
                input_is_nv12,
                pending_need_input: 0,
                ltr,
                bgra_scratch: Vec::new(),
                nv12_scratch: Vec::new(),
            })
        }

        fn probe_and_enable_ltr(mft: &IMFTransform, codec: VideoCodec) -> u32 {
            if !matches!(codec, VideoCodec::H264 | VideoCodec::Hevc) {
                return 0;
            }
            let Ok(codec_api) = mft.cast::<ICodecAPI>() else {
                return 0;
            };
            if !codec_api_is_supported(&codec_api, &CODECAPI_AVEncVideoLTRBufferControl)
                || !codec_api_is_supported(&codec_api, &CODECAPI_AVEncVideoMarkLTRFrame)
                || !codec_api_is_supported(&codec_api, &CODECAPI_AVEncVideoUseLTRFrame)
            {
                return 0;
            }

            for candidate_slots in [4u32, 2u32, 1u32] {
                let packed = encode_ltr_buffer_control(candidate_slots);
                let val = VARIANT::from(packed);
                // SAFETY: Configures static `CODECAPI_AVEncVideoLTRBufferControl` (`VT_UI4`:
                // bits 0..15 = max LTR count, bits 16..31 = trust mode 1 "Trust Until").
                if unsafe {
                    codec_api.SetValue(&CODECAPI_AVEncVideoLTRBufferControl, &raw const val)
                }
                .is_ok()
                {
                    // Verify readback when implemented so drivers that silently ignore LTR stay disabled.
                    // SAFETY: Read-only query on live `ICodecAPI`.
                    if let Ok(readback) =
                        unsafe { codec_api.GetValue(&CODECAPI_AVEncVideoLTRBufferControl) }
                        && let Some(raw) = variant_to_u32(&readback)
                    {
                        let count = raw & 0xFFFF;
                        if count == 0 {
                            continue;
                        }
                        return count.min(candidate_slots).min(MAX_MF_LTR_SLOTS as u32);
                    }
                    return candidate_slots;
                }
            }
            0
        }

        pub(super) const fn supports_ltr(&self) -> bool {
            self.ltr.supports_ltr()
        }

        pub(super) const fn max_ltr_slots(&self) -> usize {
            self.ltr.max_ltr_slots()
        }

        pub(super) const fn requires_verified_idr(&self) -> bool {
            self.ltr.requires_verified_idr()
        }

        pub(super) const fn uses_gpu_nv12(&self) -> bool {
            self.gpu_nv12.is_some()
        }

        pub(super) fn gpu_nv12_diag(&self) -> &str {
            &self.gpu_nv12_diag
        }

        fn build_cpu_input_buffer(
            &mut self,
            d3d_surface: Option<&D3d11SurfaceInner>,
            bgra: Option<&[u8]>,
        ) -> HwResult<IMFMediaBuffer> {
            let bgra_slice: &[u8] = if let Some(b) = bgra {
                b
            } else if let Some(surf) = d3d_surface {
                let needed = PixelFormat::bgra_byte_len(self.width, self.height)?;
                if self.bgra_scratch.len() != needed {
                    self.bgra_scratch.resize(needed, 0);
                }
                surf.read_bgra_into(&mut self.bgra_scratch)?;
                &self.bgra_scratch
            } else {
                return Err(HwError::InvalidInput(
                    "missing BGRA/D3D11 input for MF encoder".to_owned(),
                ));
            };

            let upload_bytes: &[u8] = if self.input_is_nv12 {
                bgra_to_nv12_bt709(self.width, self.height, bgra_slice, &mut self.nv12_scratch);
                &self.nv12_scratch
            } else {
                bgra_slice
            };

            let len_u32 = u32::try_from(upload_bytes.len())
                .map_err(|_| HwError::InvalidInput("frame exceeds u32::MAX bytes".to_owned()))?;
            // SAFETY: Allocates MF memory buffer, locks it, copies pixels, and unlocks.
            let mem = unsafe { MFCreateMemoryBuffer(len_u32) }
                .map_err(|e| map_win_err("MFCreateMemoryBuffer failed", &e))?;
            let mut ptr_out: *mut u8 = ptr::null_mut();
            unsafe { mem.Lock(&raw mut ptr_out, None, None) }
                .map_err(|e| map_win_err("IMFMediaBuffer::Lock failed", &e))?;
            if !ptr_out.is_null() {
                // SAFETY: Buffer was allocated for `len_u32` bytes.
                unsafe {
                    ptr::copy_nonoverlapping(upload_bytes.as_ptr(), ptr_out, upload_bytes.len());
                }
            }
            unsafe {
                let _ = mem.Unlock();
                mem.SetCurrentLength(len_u32)
                    .map_err(|e| map_win_err("SetCurrentLength failed", &e))?;
            }
            Ok(mem)
        }

        pub(super) fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
            if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                let val = VARIANT::from(bitrate_bps);
                // SAFETY: Sets runtime average bitrate through standard `ICodecAPI`.
                if unsafe { codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &raw const val) }
                    .is_ok()
                {
                    let max_br = VARIANT::from(bitrate_bps.saturating_mul(3) / 2);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &raw const max_br)
                    };
                    let frame_bytes = ((u64::from(bitrate_bps) / 8) / u64::from(self.fps.max(1)))
                        .saturating_mul(3);
                    let vbv = VARIANT::from(frame_bytes.clamp(16_384, u64::from(u32::MAX)) as u32);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonBufferSize, &raw const vbv)
                    };
                    return Ok(());
                }
            }
            // SAFETY: Fallback updating `MF_MT_AVG_BITRATE` on output media type.
            let out_type = unsafe { self.mft.GetOutputCurrentType(0) }
                .map_err(|e| map_win_err("GetOutputCurrentType failed", &e))?;
            unsafe {
                out_type
                    .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
                    .map_err(|e| map_win_err("SetUINT32 AVG_BITRATE failed", &e))?;
                let _ = self.mft.SetOutputType(0, &out_type, 0);
            }
            Ok(())
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn encode_texture_or_bgra(
            &mut self,
            d3d_surface: Option<&D3d11SurfaceInner>,
            bgra: Option<&[u8]>,
            force_idr: bool,
            mark_ltr_slot: Option<u8>,
            recover_ltr_slot: Option<u8>,
        ) -> HwResult<Option<MfEncodedUnit>> {
            let start = Instant::now();
            let mut used_gpu_nv12 = false;

            let buf: IMFMediaBuffer = if !self.input_is_nv12
                && let Some(surf) = d3d_surface
            {
                // SAFETY: Wraps the live BGRA D3D11 texture directly when MFT expects ARGB32.
                unsafe {
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, surf.texture(), 0, false)
                }
                .map_err(|e| map_win_err("MFCreateDXGISurfaceBuffer failed", &e))?
            } else if self.input_is_nv12 && self.gpu_nv12.is_some() {
                let gpu_res = if let Some(surf) = d3d_surface
                    && surf.shared_handle() != 0
                {
                    let handle = surf.shared_handle();
                    self.gpu_nv12
                        .as_mut()
                        .expect("checked is_some")
                        .convert_shared_dxgi(&self.device, &self.context, handle)
                } else if let Some(b) = bgra {
                    self.gpu_nv12
                        .as_mut()
                        .expect("checked is_some")
                        .convert_bgra_slice(&self.context, b)
                } else if let Some(surf) = d3d_surface {
                    let needed = PixelFormat::bgra_byte_len(self.width, self.height)?;
                    if self.bgra_scratch.len() != needed {
                        self.bgra_scratch.resize(needed, 0);
                    }
                    surf.read_bgra_into(&mut self.bgra_scratch)?;
                    self.gpu_nv12
                        .as_mut()
                        .expect("checked is_some")
                        .convert_bgra_slice(&self.context, &self.bgra_scratch)
                } else {
                    Err(HwError::InvalidInput(
                        "missing BGRA/D3D11 input for MF encoder".to_owned(),
                    ))
                };
                match gpu_res {
                    Ok(gpu_buf) => {
                        used_gpu_nv12 = true;
                        gpu_buf
                    }
                    Err(_) => {
                        // Fall back seamlessly to CPU BT.709 NV12 conversion if GPU VP fails.
                        self.build_cpu_input_buffer(d3d_surface, bgra)?
                    }
                }
            } else {
                self.build_cpu_input_buffer(d3d_surface, bgra)?
            };

            let frame_dur_100ns = 10_000_000i64 / i64::from(self.fps.max(1));
            let pts_100ns = self
                .frame_index
                .cast_signed()
                .saturating_mul(frame_dur_100ns);
            self.frame_index = self.frame_index.saturating_add(1);

            // For async hardware MFTs (NVIDIA NVENC / AMD AMF / Intel QSV), wait for an
            // `METransformNeedInput` token before applying per-frame `ICodecAPI` directives and
            // calling `ProcessInput`.
            if let Some(ref event_gen) = self.async_gen {
                while self.pending_need_input == 0 {
                    // SAFETY: Blocking wait on MF async MFT event queue.
                    let ev =
                        unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                            .map_err(|e| {
                                map_win_err("IMFMediaEventGenerator::GetEvent (in)", &e)
                            })?;
                    let ev_type = unsafe { ev.GetType() }
                        .map_err(|e| map_win_err("IMFMediaEvent::GetType", &e))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                    }
                }
                self.pending_need_input -= 1;
            }

            // Resolve per-frame LTR recovery / marking vs IDR fallback right before `ProcessInput`
            // with strict physical slot bounds (zero modulo aliasing).
            let plan = self
                .ltr
                .plan_frame(force_idr, mark_ltr_slot, recover_ltr_slot);
            let mut submitted_force_idr = plan.force_idr;
            let mut submitted_use_ltr = plan.use_ltr_idx;
            let mut submitted_mark_ltr = plan.mark_ltr_idx;

            if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                if let Some(idx) = submitted_use_ltr {
                    let use_val = VARIANT::from(encode_use_ltr_frame(idx));
                    // SAFETY: Instructs MFT to recover this frame from physical LTR slot `idx`.
                    if unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncVideoUseLTRFrame, &raw const use_val)
                    }
                    .is_err()
                    {
                        self.ltr.disable_unreliable_ltr(true);
                        submitted_use_ltr = None;
                        submitted_mark_ltr = None;
                        submitted_force_idr = true;
                    }
                }
                if submitted_force_idr {
                    let idr_val = VARIANT::from(1u32);
                    // SAFETY: Requests an immediate IDR frame via `CODECAPI_AVEncVideoForceKeyFrame`.
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &raw const idr_val)
                    };
                }
                if let Some(idx) = submitted_mark_ltr {
                    let mark_val = VARIANT::from(idx);
                    // SAFETY: Requests marking this frame as LTR `LongTermFrameIdx = idx`.
                    if unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncVideoMarkLTRFrame, &raw const mark_val)
                    }
                    .is_err()
                    {
                        self.ltr.disable_unreliable_ltr(true);
                        submitted_mark_ltr = None;
                    }
                }
            } else if submitted_use_ltr.is_some() || submitted_mark_ltr.is_some() {
                let had_use = submitted_use_ltr.is_some();
                self.ltr.disable_unreliable_ltr(true);
                submitted_use_ltr = None;
                submitted_mark_ltr = None;
                if had_use {
                    submitted_force_idr = true;
                }
            }

            let submit_sample = |mft: &IMFTransform, media_buf: &IMFMediaBuffer| -> HwResult<()> {
                // SAFETY: Creating MF sample, attaching buffer & timestamps, and submitting to MFT.
                let sample: IMFSample = unsafe { MFCreateSample() }
                    .map_err(|e| map_win_err("MFCreateSample failed", &e))?;
                unsafe {
                    sample
                        .AddBuffer(media_buf)
                        .map_err(|e| map_win_err("IMFSample::AddBuffer failed", &e))?;
                    sample
                        .SetSampleTime(pts_100ns)
                        .map_err(|e| map_win_err("IMFSample::SetSampleTime failed", &e))?;
                    sample
                        .SetSampleDuration(frame_dur_100ns)
                        .map_err(|e| map_win_err("IMFSample::SetSampleDuration failed", &e))?;
                    mft.ProcessInput(0, &sample, 0)
                        .map_err(|e| map_win_err("IMFTransform::ProcessInput failed", &e))
                }
            };

            if let Err(err) = submit_sample(&self.mft, &buf) {
                if used_gpu_nv12 {
                    // Driver MFT rejected DXGI NV12 surface sample: disable GPU VP and retry via CPU buffer.
                    self.gpu_nv12 = None;
                    self.gpu_nv12_diag = format!("runtime_process_input_err={err}");
                    let cpu_buf = self.build_cpu_input_buffer(d3d_surface, bgra)?;
                    submit_sample(&self.mft, &cpu_buf)?;
                } else {
                    return Err(err);
                }
            }

            // For async hardware MFTs, wait for `METransformHaveOutput` (while banking any
            // pipelined `METransformNeedInput` tokens) before calling `ProcessOutput`.
            if let Some(ref event_gen) = self.async_gen {
                loop {
                    // SAFETY: Blocking wait on MF async MFT output readiness.
                    let ev =
                        unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                            .map_err(|e| {
                                map_win_err("IMFMediaEventGenerator::GetEvent (out)", &e)
                            })?;
                    let ev_type = unsafe { ev.GetType() }
                        .map_err(|e| map_win_err("IMFMediaEvent::GetType", &e))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_need_input += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        break;
                    }
                }
            }

            let mut out_sample_buf = prepare_mft_output_buffer(&self.mft)?;
            let mut status = 0u32;
            // SAFETY: Polling MFT output sample.
            let out_res = unsafe {
                self.mft
                    .ProcessOutput(0, slice::from_mut(&mut out_sample_buf), &raw mut status)
            };
            // SAFETY: Take ownership of any COM pointers written into `ManuallyDrop` fields.
            let out_sample = unsafe { ManuallyDrop::take(&mut out_sample_buf.pSample) };
            let _out_events = unsafe { ManuallyDrop::take(&mut out_sample_buf.pEvents) };

            match out_res {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) => return Err(map_win_err("IMFTransform::ProcessOutput failed", &e)),
            }

            let Some(sample) = out_sample else {
                return Ok(None);
            };
            // Read `MFSampleExtension_LongTermReferenceFrameInfo` (`UINT32`: bits 0..15 =
            // `LongTermFrameIdx` or `0xFFFF`, bits 16..31 = used LTR reference bitmap) and verify
            // strictly against the actual encoded bitstream and submitted directives.
            // SAFETY: Read-only attribute query on live output `IMFSample`.
            let raw_ltr_attr =
                unsafe { sample.GetUINT32(&MFSampleExtension_LongTermReferenceFrameInfo) }.ok();

            // SAFETY: Extracting contiguous encoded Annex-B bytes from MF output sample.
            let contiguous = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| map_win_err("ConvertToContiguousBuffer failed", &e))?;
            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { contiguous.Lock(&raw mut data_ptr, None, Some(&raw mut cur_len)) }
                .map_err(|e| map_win_err("IMFMediaBuffer::Lock (output) failed", &e))?;
            let bytes = if !data_ptr.is_null() && cur_len > 0 {
                // SAFETY: Locked for `cur_len` readable bytes until `Unlock`.
                unsafe { slice::from_raw_parts(data_ptr, cur_len as usize) }.to_vec()
            } else {
                Vec::new()
            };
            // SAFETY: Paired unlock.
            let _ = unsafe { contiguous.Unlock() };

            let actual_is_idr = if self.codec == VideoCodec::Av1 {
                submitted_force_idr
            } else {
                crate::nalu::annex_b_has_strict_idr(self.codec, &bytes)
            };
            let outcome = self.ltr.commit_output(
                submitted_force_idr,
                submitted_use_ltr,
                submitted_mark_ltr,
                actual_is_idr,
                raw_ltr_attr,
            );

            let _ = (self.width, self.height);
            let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            Ok(Some(MfEncodedUnit {
                payload: bytes,
                encode_latency_us: elapsed_us,
                actual_is_idr,
                is_ltr_marked: outcome.is_ltr_marked,
                recovery_verified: outcome.recovery_verified,
            }))
        }

        pub(super) fn flush(&mut self) {
            self.pending_need_input = 0;
            self.ltr.on_flush();
            // SAFETY: Standard MFT flush command; restart async MFTs so they resume emitting
            // `METransformNeedInput` on the next frame instead of blocking forever on `GetEvent`.
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                if self.async_gen.is_some() {
                    let _ = self
                        .mft
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                }
            }
        }
    }

    struct GpuBgraOutputSlot {
        output_view: ID3D11VideoProcessorOutputView,
        texture: ID3D11Texture2D,
        shared_handle: usize,
        token: Arc<()>,
    }

    /// D3D11 `ID3D11VideoProcessor`-backed GPU NV12/P010 (BT.709) -> BGRA8 converter turning
    /// hardware decoder `IMFDXGIBuffer` output textures into aperture-cropped zero-copy
    /// [`D3d11SurfaceInner`] surfaces.
    struct GpuNv12ToBgra {
        // Drop children before video_ctx / video_device.
        pool: Vec<GpuBgraOutputSlot>,
        processor: ID3D11VideoProcessor,
        enumerator: ID3D11VideoProcessorEnumerator,
        video_ctx: ID3D11VideoContext,
        video_device: ID3D11VideoDevice,
        geometry: MfOutputGeometry,
    }

    impl GpuNv12ToBgra {
        fn create_bgra_slot(
            device: &ID3D11Device,
            video_device: &ID3D11VideoDevice,
            enumerator: &ID3D11VideoProcessorEnumerator,
            width: u32,
            height: u32,
        ) -> HwResult<GpuBgraOutputSlot> {
            let mut desc = D3D11_TEXTURE2D_DESC {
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
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid BGRA8 render-target texture descriptor.
            let shared_ok =
                unsafe { device.CreateTexture2D(&raw const desc, None, Some(&raw mut tex)) }
                    .is_ok();
            if !shared_ok {
                desc.MiscFlags = 0;
                desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                // SAFETY: Fallback without `MISC_SHARED` on virtual/restricted adapters.
                unsafe { device.CreateTexture2D(&raw const desc, None, Some(&raw mut tex)) }
                    .map_err(|e| map_win_err("CreateTexture2D (decoder BGRA) failed", &e))?;
            }
            let texture =
                tex.ok_or_else(|| HwError::Surface("decoder BGRA texture returned null".into()))?;
            let shared_handle = if shared_ok {
                texture
                    .cast::<IDXGIResource>()
                    .ok()
                    // SAFETY: Texture was created with `D3D11_RESOURCE_MISC_SHARED`.
                    .and_then(|res| unsafe { res.GetSharedHandle() }.ok())
                    .map_or(0, |h| h.0 as usize)
            } else {
                0
            };

            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: Valid BGRA texture, enumerator, and output view descriptor.
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &texture,
                    enumerator,
                    &raw const ov_desc,
                    Some(&raw mut ov),
                )
            }
            .map_err(|e| map_win_err("CreateVideoProcessorOutputView (BGRA) failed", &e))?;
            let output_view = ov
                .ok_or_else(|| HwError::Surface("decoder BGRA output view returned null".into()))?;

            Ok(GpuBgraOutputSlot {
                output_view,
                texture,
                shared_handle,
                token: Arc::new(()),
            })
        }

        fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            geometry: MfOutputGeometry,
        ) -> HwResult<Self> {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| map_win_err("decoder ID3D11Device -> ID3D11VideoDevice", &e))?;
            let video_ctx: ID3D11VideoContext = context.cast().map_err(|e| {
                map_win_err("decoder ID3D11DeviceContext -> ID3D11VideoContext", &e)
            })?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: geometry.coded_width,
                InputHeight: geometry.coded_height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: geometry.display_width,
                OutputHeight: geometry.display_height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };

            // SAFETY: Valid video processor content descriptor.
            let enumerator =
                unsafe { video_device.CreateVideoProcessorEnumerator(&raw const content_desc) }
                    .map_err(|e| map_win_err("decoder CreateVideoProcessorEnumerator", &e))?;
            // SAFETY: Creates hardware video processor index 0.
            let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| map_win_err("decoder CreateVideoProcessor", &e))?;

            // YCbCr BT.709 studio-range (16..235) -> RGB full-range (0..255), with exact 1:1
            // source/destination aperture rectangles so CTU/DPB padding on the decoded NV12/P010
            // surface is cropped rather than rescaled into the BGRA output texture.
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
            let src_rect = RECT {
                left: geometry.crop_x.cast_signed(),
                top: geometry.crop_y.cast_signed(),
                right: geometry
                    .crop_x
                    .saturating_add(geometry.display_width)
                    .cast_signed(),
                bottom: geometry
                    .crop_y
                    .saturating_add(geometry.display_height)
                    .cast_signed(),
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: geometry.display_width.cast_signed(),
                bottom: geometry.display_height.cast_signed(),
            };
            // SAFETY: Valid color space and rectangle structs for `processor`; disable GPU driver
            // auto-processing (dynamic contrast/vibrance/denoise) so decoded video matches lossless
            // `SettleRefine` tiles with zero color shift.
            unsafe {
                video_ctx.VideoProcessorSetStreamColorSpace(&processor, 0, &raw const in_cs);
                video_ctx.VideoProcessorSetOutputColorSpace(&processor, &raw const out_cs);
                video_ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                video_ctx.VideoProcessorSetStreamSourceRect(
                    &processor,
                    0,
                    true,
                    Some(&raw const src_rect),
                );
                video_ctx.VideoProcessorSetStreamDestRect(
                    &processor,
                    0,
                    true,
                    Some(&raw const dst_rect),
                );
                video_ctx.VideoProcessorSetOutputTargetRect(
                    &processor,
                    true,
                    Some(&raw const dst_rect),
                );
            }

            let mut pool = Vec::with_capacity(4);
            for _ in 0..4 {
                pool.push(Self::create_bgra_slot(
                    device,
                    &video_device,
                    &enumerator,
                    geometry.display_width,
                    geometry.display_height,
                )?);
            }

            Ok(Self {
                pool,
                processor,
                enumerator,
                video_ctx,
                video_device,
                geometry,
            })
        }

        #[allow(clippy::too_many_arguments)]
        fn convert_nv12_subresource(
            &mut self,
            device: &ID3D11Device,
            context_arc: &Arc<Mutex<ID3D11DeviceContext>>,
            staging_cache: &StagingTextureCache,
            scale_cache: &GpuScaleCache,
            src_tex: &ID3D11Texture2D,
            array_slice: u32,
            adapter_luid: u64,
        ) -> HwResult<D3d11SurfaceInner> {
            let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: array_slice,
                    },
                },
            };
            let mut iv: Option<ID3D11VideoProcessorInputView> = None;
            // SAFETY: Creates input view over decoded hardware texture array slice.
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    src_tex,
                    &self.enumerator,
                    &raw const iv_desc,
                    Some(&raw mut iv),
                )
            }
            .map_err(|e| map_win_err("decoder CreateVideoProcessorInputView (NV12)", &e))?;
            let iv = iv.ok_or_else(|| {
                HwError::Surface("decoder NV12 input view returned null".to_owned())
            })?;

            // Reuse any pooled slot no longer held by downstream (`Arc::strong_count == 1`);
            // grow up to 8 slots or allocate an unpooled slot if downstream retains all of them.
            let reusable_idx = self
                .pool
                .iter()
                .position(|slot| Arc::strong_count(&slot.token) == 1);
            let slot_idx = if let Some(idx) = reusable_idx {
                Some(idx)
            } else if self.pool.len() < 8 {
                let slot = Self::create_bgra_slot(
                    device,
                    &self.video_device,
                    &self.enumerator,
                    self.geometry.display_width,
                    self.geometry.display_height,
                )?;
                self.pool.push(slot);
                Some(self.pool.len() - 1)
            } else {
                None
            };

            let transient_slot;
            let slot = if let Some(idx) = slot_idx {
                &self.pool[idx]
            } else {
                transient_slot = Self::create_bgra_slot(
                    device,
                    &self.video_device,
                    &self.enumerator,
                    self.geometry.display_width,
                    self.geometry.display_height,
                )?;
                &transient_slot
            };

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(iv)),
                ..D3D11_VIDEO_PROCESSOR_STREAM::default()
            };
            {
                let ctx = context_arc
                    .lock()
                    .map_err(|_| HwError::Surface("decoder D3D11 context mutex poisoned".into()))?;
                // SAFETY: Valid processor, output view, and enabled NV12 input stream.
                let blt_res = unsafe {
                    self.video_ctx.VideoProcessorBlt(
                        &self.processor,
                        &slot.output_view,
                        0,
                        slice::from_ref(&stream),
                    )
                };
                // SAFETY: Release `ManuallyDrop` COM ref unconditionally.
                let _ = unsafe { ManuallyDrop::take(&mut stream.pInputSurface) };
                blt_res.map_err(|e| map_win_err("decoder VideoProcessorBlt (NV12->BGRA)", &e))?;
                // SAFETY: Ensure shared texture consumers observe completed BGRA writes.
                if slot.shared_handle != 0 {
                    unsafe { ctx.Flush() };
                }
            }

            Ok(D3d11SurfaceInner::new(
                slot.texture.clone(),
                Arc::clone(context_arc),
                device.clone(),
                self.geometry.display_width,
                self.geometry.display_height,
                PixelFormat::Bgra8,
                adapter_luid,
                slot.shared_handle,
                Some(Arc::clone(staging_cache)),
                Some(Arc::clone(scale_cache)),
                slot_idx.map(|_| Arc::clone(&slot.token)),
            ))
        }
    }

    pub(super) enum MfDecodedSurface {
        Gpu(D3d11SurfaceInner),
        CpuBgra(Vec<u8>),
    }

    pub(super) struct MfDecodedRaw {
        pub(super) surface: MfDecodedSurface,
        pub(super) width: u32,
        pub(super) height: u32,
        pub(super) decode_latency_us: u64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DecoderOutputFormat {
        Nv12,
        P010,
        Argb32,
    }

    pub(super) struct MfDecoderInner {
        // Drop order: release queued GPU outputs, cached staging/scaler textures, event generator,
        // MFT, GPU VP, DXGI device manager, context, and D3D11 device BEFORE `MFShutdown()`.
        queued_outputs: VecDeque<MfDecodedRaw>,
        staging_cache: StagingTextureCache,
        scale_cache: GpuScaleCache,
        async_gen: Option<IMFMediaEventGenerator>,
        mft: IMFTransform,
        gpu_bgra: Option<GpuNv12ToBgra>,
        _dxgi_mgr: IMFDXGIDeviceManager,
        context: Arc<Mutex<ID3D11DeviceContext>>,
        device: ID3D11Device,
        _mf: MfSessionGuard,
        adapter_luid: u64,
        requested_width: u32,
        requested_height: u32,
        geometry: MfOutputGeometry,
        low_latency: bool,
        prefer_p010: bool,
        output_format: DecoderOutputFormat,
        d3d_manager_bound: bool,
        pending_need_input: u32,
        pending_have_output: u32,
        produced_any_frame: bool,
    }

    // SAFETY: Unique ownership; all mutating methods require `&mut self`, and shared D3D11
    // immediate context access is serialized with output `D3d11SurfaceInner` via `Arc<Mutex<_>>`.
    unsafe impl Send for MfDecoderInner {}

    enum PullOutcome {
        Frame(MfDecodedRaw),
        NeedMoreInput,
        StreamChanged,
    }

    impl MfDecoderInner {
        fn read_media_type_aperture(mt: &IMFMediaType, key: &GUID) -> Option<MfVideoAperture> {
            let mut blob = [0u8; 16];
            let mut written = 0u32;
            // SAFETY: Reads fixed 16-byte `MFVideoArea` attribute blob if present on `mt`.
            unsafe { mt.GetBlob(key, &mut blob, Some(&raw mut written)) }.ok()?;
            parse_mf_video_area(&blob[..usize::min(written as usize, blob.len())])
        }

        fn select_output_type(
            mft: &IMFTransform,
            prefer_gpu_yuv: bool,
            prefer_p010: bool,
            requested_w: u32,
            requested_h: u32,
        ) -> HwResult<(DecoderOutputFormat, MfOutputGeometry)> {
            // Prefer native hardware YUV (P010 for 10-bit/HDR, NV12 for 8-bit) when D3D11 GPU VP
            // is active so conversion stays 100% in VRAM; always include P010 as a fallback so
            // Main10 stream changes never fail on Windows HEVC hardware decoders.
            let order = if prefer_p010 {
                [
                    (MFVideoFormat_P010, DecoderOutputFormat::P010),
                    (MFVideoFormat_NV12, DecoderOutputFormat::Nv12),
                    (MFVideoFormat_ARGB32, DecoderOutputFormat::Argb32),
                ]
            } else if prefer_gpu_yuv {
                [
                    (MFVideoFormat_NV12, DecoderOutputFormat::Nv12),
                    (MFVideoFormat_P010, DecoderOutputFormat::P010),
                    (MFVideoFormat_ARGB32, DecoderOutputFormat::Argb32),
                ]
            } else {
                [
                    (MFVideoFormat_ARGB32, DecoderOutputFormat::Argb32),
                    (MFVideoFormat_NV12, DecoderOutputFormat::Nv12),
                    (MFVideoFormat_P010, DecoderOutputFormat::P010),
                ]
            };
            for (preferred_guid, fmt) in order {
                let mut idx = 0u32;
                loop {
                    // SAFETY: Enumerating available decoder output types.
                    let Ok(cand) = (unsafe { mft.GetOutputAvailableType(0, idx) }) else {
                        break;
                    };
                    if let Ok(sub) = unsafe { cand.GetGUID(&MF_MT_SUBTYPE) }
                        && sub == preferred_guid
                        && unsafe { mft.SetOutputType(0, &cand, 0) }.is_ok()
                    {
                        // Inspect `GetOutputCurrentType` after `SetOutputType` so driver-populated
                        // SPS conformance apertures are observed alongside `MF_MT_FRAME_SIZE`.
                        let current =
                            unsafe { mft.GetOutputCurrentType(0) }.unwrap_or(cand);
                        let (coded_w, coded_h) = unsafe { current.GetUINT64(&MF_MT_FRAME_SIZE) }
                            .ok()
                            .map_or((requested_w, requested_h), |packed| {
                                ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
                            });
                        let min_ap =
                            Self::read_media_type_aperture(&current, &MF_MT_MINIMUM_DISPLAY_APERTURE);
                        let geom_ap =
                            Self::read_media_type_aperture(&current, &MF_MT_GEOMETRIC_APERTURE);
                        let geometry = resolve_mf_output_geometry(
                            coded_w,
                            coded_h,
                            min_ap,
                            geom_ap,
                            requested_w,
                            requested_h,
                        );
                        return Ok((fmt, geometry));
                    }
                    idx = idx.saturating_add(1);
                }
            }
            Err(HwError::Codec(
                "Windows MF hardware decoder offered neither NV12, P010, nor ARGB32 output"
                    .to_owned(),
            ))
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn create(
            codec: VideoCodec,
            width: u32,
            height: u32,
            low_latency: bool,
            bit_depth: BitDepth,
            output_format: PixelFormat,
            hdr: bool,
        ) -> HwResult<Self> {
            let prefer_p010 =
                bit_depth == BitDepth::Bit10 || output_format == PixelFormat::P010 || hdr;
            ensure_thread_com_initialized();
            let mf = MfSessionGuard::startup()?;
            let (device, ctx, adapter_luid) = create_d3d11_device()?;

            let mut reset_token = 0u32;
            let mut dxgi_mgr: Option<IMFDXGIDeviceManager> = None;
            // SAFETY: Creating MF DXGI device manager for hardware decoder.
            unsafe { MFCreateDXGIDeviceManager(&raw mut reset_token, &raw mut dxgi_mgr) }
                .map_err(|e| map_win_err("MFCreateDXGIDeviceManager failed", &e))?;
            let dxgi_mgr = dxgi_mgr
                .ok_or_else(|| HwError::Codec("MFCreateDXGIDeviceManager returned null".into()))?;
            // SAFETY: Binding D3D11 device.
            unsafe { dxgi_mgr.ResetDevice(&device, reset_token) }
                .map_err(|e| map_win_err("IMFDXGIDeviceManager::ResetDevice failed", &e))?;

            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: codec_to_mf_guid(codec),
            };
            let mft = enumerate_hw_mft(MFT_CATEGORY_VIDEO_DECODER, Some(in_info), None)?;
            // Unlock async hardware decoder MFT (required for Windows HEVC & modern HW MFTs)
            // BEFORE binding D3D manager or configuring input/output types.
            let async_gen = unlock_async_mft_if_needed(&mft);

            // SAFETY: Associating DXGI device manager and enabling low-latency decode.
            let mut d3d_manager_bound = unsafe {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize)
            }
            .is_ok();

            if low_latency {
                // SAFETY: Setting `MF_LOW_LATENCY` and `CODECAPI_AVLowLatencyMode` for 0-delay decode.
                if let Ok(attrs) = unsafe { mft.GetAttributes() } {
                    let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
                }
                if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                    let ll_val = VARIANT::from(true);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &raw const ll_val)
                    };
                }
            }

            // SAFETY: Setting compressed input media type on hardware decoder MFT.
            let in_type = unsafe { MFCreateMediaType() }
                .map_err(|e| map_win_err("MFCreateMediaType (decoder input) failed", &e))?;
            let codec_guid = codec_to_mf_guid(codec);
            unsafe {
                in_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| map_win_err("SetGUID MAJOR_TYPE", &e))?;
                in_type
                    .SetGUID(&MF_MT_SUBTYPE, &raw const codec_guid)
                    .map_err(|e| map_win_err("SetGUID SUBTYPE", &e))?;
                in_type
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_pair(width, height))
                    .map_err(|e| map_win_err("SetUINT64 FRAME_SIZE", &e))?;
                mft.SetInputType(0, &in_type, 0)
                    .map_err(|e| map_win_err("decoder SetInputType failed", &e))?;
            }

            if !d3d_manager_bound {
                // Retry binding D3D11 manager after `SetInputType` (some HW decoders require this order).
                // SAFETY: Valid `IMFDXGIDeviceManager` raw interface pointer.
                d3d_manager_bound = unsafe {
                    mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize)
                }
                .is_ok();
            }

            let initial_geom = MfOutputGeometry::uncropped(width, height);
            let gpu_bgra = if d3d_manager_bound {
                GpuNv12ToBgra::new(&device, &ctx, initial_geom).ok()
            } else {
                None
            };

            let (selected_output_format, geometry) =
                Self::select_output_type(&mft, gpu_bgra.is_some(), prefer_p010, width, height)?;

            let gpu_bgra = if gpu_bgra.is_some() && geometry != initial_geom {
                GpuNv12ToBgra::new(&device, &ctx, geometry).ok()
            } else {
                gpu_bgra
            };

            // SAFETY: Notifying decoder MFT that streaming has started.
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            Ok(Self {
                queued_outputs: VecDeque::new(),
                staging_cache: Arc::new(Mutex::new(None)),
                scale_cache: Arc::new(Mutex::new(None)),
                async_gen,
                mft,
                gpu_bgra,
                _dxgi_mgr: dxgi_mgr,
                context: Arc::new(Mutex::new(ctx)),
                device,
                _mf: mf,
                adapter_luid,
                requested_width: width,
                requested_height: height,
                geometry,
                low_latency,
                prefer_p010,
                output_format: selected_output_format,
                d3d_manager_bound,
                pending_need_input: 0,
                pending_have_output: 0,
                produced_any_frame: false,
            })
        }

        pub(super) const fn uses_async_mft(&self) -> bool {
            self.async_gen.is_some()
        }

        pub(super) const fn uses_gpu_vp(&self) -> bool {
            self.gpu_bgra.is_some()
        }

        pub(super) fn has_queued_output(&self) -> bool {
            !self.queued_outputs.is_empty() || self.pending_have_output > 0
        }

        fn handle_stream_change(&mut self) -> HwResult<()> {
            let (fmt, new_geom) = Self::select_output_type(
                &self.mft,
                self.d3d_manager_bound && self.gpu_bgra.is_some(),
                self.prefer_p010,
                self.requested_width,
                self.requested_height,
            )?;
            self.output_format = fmt;
            if new_geom != self.geometry {
                self.geometry = new_geom;
                if let Ok(mut cache) = self.staging_cache.lock() {
                    *cache = None;
                }
                if let Ok(mut cache) = self.scale_cache.lock() {
                    *cache = None;
                }
                if self.d3d_manager_bound
                    && let Ok(ctx) = self.context.lock()
                {
                    self.gpu_bgra = GpuNv12ToBgra::new(&self.device, &ctx, new_geom).ok();
                }
            }
            Ok(())
        }

        fn drain_nonblocking_events(&mut self) -> HwResult<bool> {
            let Some(ref event_gen) = self.async_gen else {
                return Ok(false);
            };
            let mut saw_drain_complete = false;
            loop {
                // SAFETY: Non-blocking poll (`MF_EVENT_FLAG_NO_WAIT`) on async MFT event queue.
                let ev_res = unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) };
                match ev_res {
                    Ok(ev) => {
                        let ev_type = unsafe { ev.GetType() }
                            .map_err(|e| map_win_err("decoder IMFMediaEvent::GetType", &e))?;
                        if ev_type == METransformNeedInput.0 as u32 {
                            self.pending_need_input = self.pending_need_input.saturating_add(1);
                        } else if ev_type == METransformHaveOutput.0 as u32 {
                            self.pending_have_output = self.pending_have_output.saturating_add(1);
                        } else if ev_type == METransformDrainComplete.0 as u32 {
                            saw_drain_complete = true;
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => {
                        return Err(map_win_err("decoder GetEvent (no-wait) failed", &e));
                    }
                }
            }
            Ok(saw_drain_complete)
        }

        fn extract_dxgi_texture(sample: &IMFSample) -> Option<(ID3D11Texture2D, u32)> {
            // SAFETY: Queries buffer 0 for `IMFDXGIBuffer` and extracts its `ID3D11Texture2D`.
            let buf0 = unsafe { sample.GetBufferByIndex(0) }.ok()?;
            let dxgi_buf = buf0.cast::<IMFDXGIBuffer>().ok()?;
            let mut raw_tex: *mut c_void = ptr::null_mut();
            // SAFETY: `GetResource` writes an AddRef'd `ID3D11Texture2D` pointer into `raw_tex`.
            unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &raw mut raw_tex) }.ok()?;
            if raw_tex.is_null() {
                return None;
            }
            // SAFETY: `raw_tex` is a valid non-null AddRef'd `ID3D11Texture2D` from `GetResource`.
            let decoded_tex = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
            let subresource_idx = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
            Some((decoded_tex, subresource_idx))
        }

        fn create_shared_bgra_texture(
            &self,
            disp_w: u32,
            disp_h: u32,
        ) -> Option<(ID3D11Texture2D, usize)> {
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: disp_w,
                Height: disp_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
            };
            let mut owned: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid descriptor on `self.device`.
            let shared_ok = unsafe {
                self.device
                    .CreateTexture2D(&raw const desc, None, Some(&raw mut owned))
            }
            .is_ok();
            if !shared_ok {
                desc.MiscFlags = 0;
                // SAFETY: Fallback without `MISC_SHARED` on virtual/restricted adapters.
                unsafe {
                    self.device
                        .CreateTexture2D(&raw const desc, None, Some(&raw mut owned))
                }
                .ok()?;
            }
            let owned = owned?;
            let shared_handle = if shared_ok {
                owned
                    .cast::<IDXGIResource>()
                    .ok()
                    // SAFETY: Texture was created with `D3D11_RESOURCE_MISC_SHARED`.
                    .and_then(|res| unsafe { res.GetSharedHandle() }.ok())
                    .map_or(0, |h| h.0 as usize)
            } else {
                0
            };
            Some((owned, shared_handle))
        }

        fn try_gpu_sample_to_decoded(
            &mut self,
            sample: &IMFSample,
            start: Instant,
        ) -> Option<MfDecodedRaw> {
            let (decoded_tex, subresource_idx) = Self::extract_dxgi_texture(sample)?;
            let disp_w = self.geometry.display_width;
            let disp_h = self.geometry.display_height;
            if matches!(
                self.output_format,
                DecoderOutputFormat::Nv12 | DecoderOutputFormat::P010
            ) {
                let vp = self.gpu_bgra.as_mut()?;
                let surf = vp
                    .convert_nv12_subresource(
                        &self.device,
                        &self.context,
                        &self.staging_cache,
                        &self.scale_cache,
                        &decoded_tex,
                        subresource_idx,
                        self.adapter_luid,
                    )
                    .ok()?;
                let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
                return Some(MfDecodedRaw {
                    surface: MfDecodedSurface::Gpu(surf),
                    width: disp_w,
                    height: disp_h,
                    decode_latency_us: elapsed_us,
                });
            }

            let (owned, shared_handle) = self.create_shared_bgra_texture(disp_w, disp_h)?;
            let ctx = self.context.lock().ok()?;
            let src_box = D3D11_BOX {
                left: self.geometry.crop_x,
                top: self.geometry.crop_y,
                front: 0,
                right: self.geometry.crop_x.saturating_add(disp_w),
                bottom: self.geometry.crop_y.saturating_add(disp_h),
                back: 1,
            };
            // SAFETY: Copies aperture-cropped decoded BGRA subresource into owned GPU texture.
            unsafe {
                ctx.CopySubresourceRegion(
                    &owned,
                    0,
                    0,
                    0,
                    0,
                    &decoded_tex,
                    subresource_idx,
                    Some(&raw const src_box),
                );
                if shared_handle != 0 {
                    // Ensure cross-device `OpenSharedResource` presenters observe completed writes.
                    ctx.Flush();
                }
            }
            drop(ctx);
            let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            Some(MfDecodedRaw {
                surface: MfDecodedSurface::Gpu(D3d11SurfaceInner::new(
                    owned,
                    Arc::clone(&self.context),
                    self.device.clone(),
                    disp_w,
                    disp_h,
                    PixelFormat::Bgra8,
                    self.adapter_luid,
                    shared_handle,
                    Some(Arc::clone(&self.staging_cache)),
                    Some(Arc::clone(&self.scale_cache)),
                    None,
                )),
                width: disp_w,
                height: disp_h,
                decode_latency_us: elapsed_us,
            })
        }

        fn try_2d_buffer_to_bgra(&self, sample: &IMFSample, bgra_len: usize) -> Option<Vec<u8>> {
            // SAFETY: Locks 2D surface directly to avoid extra contiguous copy on CPU fallback.
            let buf0 = unsafe { sample.GetBufferByIndex(0) }.ok()?;
            let buf2d = buf0.cast::<IMF2DBuffer>().ok()?;
            let mut scanline0: *mut u8 = ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&raw mut scanline0, &raw mut pitch) }.ok()?;
            let conv_res = if !scanline0.is_null() && pitch > 0 {
                let stride = pitch as usize;
                let coded_h = self.geometry.coded_height as usize;
                let disp_w = self.geometry.display_width;
                let disp_h = self.geometry.display_height;
                let crop_x = self.geometry.crop_x as usize;
                let crop_y = self.geometry.crop_y as usize;
                let mut bgra = vec![0u8; bgra_len];
                match self.output_format {
                    DecoderOutputFormat::Nv12
                        if stride >= crop_x.saturating_add(disp_w as usize)
                            && crop_y.saturating_add(disp_h as usize) <= coded_h =>
                    {
                        let y_bytes = coded_h * stride;
                        let uv_bytes = coded_h.div_ceil(2) * stride;
                        // SAFETY: 2D NV12 lock covers `(coded_h + coded_h/2) * stride` readable bytes.
                        let bytes = unsafe { slice::from_raw_parts(scanline0, y_bytes + uv_bytes) };
                        let (y_p, uv_p) = bytes.split_at(y_bytes);
                        let y_off = crop_y * stride + crop_x;
                        let uv_off = (crop_y / 2) * stride + (crop_x & !1);
                        nv12_to_bgra_or_rgba_strided(
                            &y_p[y_off..],
                            stride,
                            &uv_p[uv_off..],
                            stride,
                            disp_w,
                            disp_h,
                            &mut bgra,
                            false,
                        )
                        .ok()
                        .map(|()| bgra)
                    }
                    DecoderOutputFormat::P010
                        if stride >= crop_x.saturating_add(disp_w as usize) * 2
                            && crop_y.saturating_add(disp_h as usize) <= coded_h =>
                    {
                        let y_bytes = coded_h * stride;
                        let uv_bytes = coded_h.div_ceil(2) * stride;
                        // SAFETY: 2D P010 lock covers `(coded_h + coded_h/2) * stride` readable bytes.
                        let bytes = unsafe { slice::from_raw_parts(scanline0, y_bytes + uv_bytes) };
                        let (y_p, uv_p) = bytes.split_at(y_bytes);
                        let y_off = crop_y * stride + crop_x * 2;
                        let uv_off = (crop_y / 2) * stride + (crop_x & !1) * 2;
                        p010_to_bgra_or_rgba_strided(
                            &y_p[y_off..],
                            stride,
                            &uv_p[uv_off..],
                            stride,
                            disp_w,
                            disp_h,
                            &mut bgra,
                            false,
                        )
                        .ok()
                        .map(|()| bgra)
                    }
                    DecoderOutputFormat::Argb32
                        if stride >= crop_x.saturating_add(disp_w as usize) * 4
                            && crop_y.saturating_add(disp_h as usize) <= coded_h =>
                    {
                        // SAFETY: 2D ARGB32 lock covers `coded_h * stride` readable bytes.
                        let bytes = unsafe { slice::from_raw_parts(scanline0, coded_h * stride) };
                        let start_off = crop_y * stride + crop_x * 4;
                        copy_or_swap_bgra_strided(
                            &bytes[start_off..],
                            stride,
                            disp_w as usize,
                            disp_h as usize,
                            &mut bgra,
                            false,
                        );
                        Some(bgra)
                    }
                    _ => None,
                }
            } else {
                None
            };
            // SAFETY: Always balance `Lock2D` with `Unlock2D`.
            let _ = unsafe { buf2d.Unlock2D() };
            conv_res
        }

        fn convert_contiguous_buffer_to_bgra(
            &self,
            raw: &[u8],
            bgra_len: usize,
        ) -> HwResult<Vec<u8>> {
            let (disp_w, disp_h) = (self.geometry.display_width, self.geometry.display_height);
            let (coded_w, coded_h) = (
                self.geometry.coded_width as usize,
                self.geometry.coded_height as usize,
            );
            let (crop_x, crop_y) = (self.geometry.crop_x as usize, self.geometry.crop_y as usize);
            match self.output_format {
                DecoderOutputFormat::Nv12 => {
                    let coded_uv_stride = coded_w.div_ceil(2) * 2;
                    let coded_y_bytes = coded_w * coded_h;
                    let coded_uv_bytes = coded_h.div_ceil(2) * coded_uv_stride;
                    if raw.len() >= coded_y_bytes + coded_uv_bytes {
                        let (y_p, uv_p) = raw.split_at(coded_y_bytes);
                        let y_off = crop_y * coded_w + crop_x;
                        let uv_off = (crop_y / 2) * coded_uv_stride + (crop_x & !1);
                        let mut bgra = vec![0u8; bgra_len];
                        nv12_to_bgra_or_rgba_strided(
                            &y_p[y_off..],
                            coded_w,
                            &uv_p[uv_off..],
                            coded_uv_stride,
                            disp_w,
                            disp_h,
                            &mut bgra,
                            false,
                        )
                        .map(|()| bgra)
                    } else {
                        nv12_to_bgra(raw, disp_w, disp_h)
                    }
                }
                DecoderOutputFormat::P010 => {
                    let (coded_stride, disp_stride) = (coded_w * 2, (disp_w as usize) * 2);
                    let coded_y_bytes = coded_h * coded_stride;
                    let coded_total = coded_y_bytes + coded_h.div_ceil(2) * coded_stride;
                    let disp_y_bytes = (disp_h as usize) * disp_stride;
                    let disp_total = disp_y_bytes + (disp_h as usize).div_ceil(2) * disp_stride;
                    let (y_p, uv_p, stride) = if raw.len() >= coded_total {
                        let (y, uv) = raw.split_at(coded_y_bytes);
                        let y_off = crop_y * coded_stride + crop_x * 2;
                        let uv_off = (crop_y / 2) * coded_stride + (crop_x & !1) * 2;
                        (&y[y_off..], &uv[uv_off..], coded_stride)
                    } else if raw.len() >= disp_total {
                        let (y, uv) = raw.split_at(disp_y_bytes);
                        (y, uv, disp_stride)
                    } else {
                        return Err(HwError::Surface(format!(
                            "decoded P010 buffer too short: need {disp_total}, got {}",
                            raw.len()
                        )));
                    };
                    let mut bgra = vec![0u8; bgra_len];
                    p010_to_bgra_or_rgba_strided(
                        y_p, stride, uv_p, stride, disp_w, disp_h, &mut bgra, false,
                    )
                    .map(|()| bgra)
                }
                DecoderOutputFormat::Argb32 => {
                    let coded_stride = coded_w * 4;
                    if raw.len() >= coded_h * coded_stride
                        && (coded_w != disp_w as usize || crop_x > 0 || crop_y > 0)
                    {
                        let mut bgra = vec![0u8; bgra_len];
                        copy_or_swap_bgra_strided(
                            &raw[crop_y * coded_stride + crop_x * 4..],
                            coded_stride,
                            disp_w as usize,
                            disp_h as usize,
                            &mut bgra,
                            false,
                        );
                        Ok(bgra)
                    } else if raw.len() >= bgra_len {
                        Ok(raw[..bgra_len].to_vec())
                    } else {
                        Err(HwError::Surface(format!(
                            "decoded ARGB32 buffer too short: need {bgra_len}, got {}",
                            raw.len()
                        )))
                    }
                }
            }
        }

        fn sample_to_decoded_raw(
            &mut self,
            sample: &IMFSample,
            start: Instant,
        ) -> HwResult<MfDecodedRaw> {
            // Fast path 1: zero-copy GPU `IMFDXGIBuffer` -> `GpuNv12ToBgra` -> `WinDxgiSurface`!
            if let Some(gpu_raw) = self.try_gpu_sample_to_decoded(sample, start) {
                return Ok(gpu_raw);
            }

            let disp_w = self.geometry.display_width;
            let disp_h = self.geometry.display_height;

            // Fast path 2: CPU 2D lock + parallel BT.709 NV12 -> BGRA8 conversion.
            let bgra_len = PixelFormat::bgra_byte_len(disp_w, disp_h)?;
            if let Some(bgra) = self.try_2d_buffer_to_bgra(sample, bgra_len) {
                let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
                return Ok(MfDecodedRaw {
                    surface: MfDecodedSurface::CpuBgra(bgra),
                    width: disp_w,
                    height: disp_h,
                    decode_latency_us: elapsed_us,
                });
            }

            // Last-resort contiguous CPU buffer readback.
            // SAFETY: Extracting decoded frame bytes.
            let contiguous = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| map_win_err("decoder ConvertToContiguousBuffer failed", &e))?;
            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { contiguous.Lock(&raw mut data_ptr, None, Some(&raw mut cur_len)) }
                .map_err(|e| map_win_err("decoder buffer Lock failed", &e))?;
            let bgra_res = if !data_ptr.is_null() && cur_len > 0 {
                // SAFETY: Valid readable byte range until `Unlock`.
                let raw = unsafe { slice::from_raw_parts(data_ptr, cur_len as usize) };
                self.convert_contiguous_buffer_to_bgra(raw, bgra_len)
            } else {
                Err(HwError::Surface("decoder output buffer was empty".into()))
            };
            // SAFETY: Paired unlock.
            let _ = unsafe { contiguous.Unlock() };

            let bgra = bgra_res?;
            let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            Ok(MfDecodedRaw {
                surface: MfDecodedSurface::CpuBgra(bgra),
                width: disp_w,
                height: disp_h,
                decode_latency_us: elapsed_us,
            })
        }

        fn pull_one_output(&mut self, start: Instant) -> HwResult<PullOutcome> {
            let mut out_buf = prepare_mft_output_buffer(&self.mft)?;
            let mut status = 0u32;
            // SAFETY: Polling decoded frame from hardware MFT.
            let out_res = unsafe {
                self.mft
                    .ProcessOutput(0, slice::from_mut(&mut out_buf), &raw mut status)
            };
            // SAFETY: Releasing COM wrappers taken from `ManuallyDrop`.
            let out_sample = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
            let _out_events = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

            match out_res {
                Ok(()) => {
                    let Some(sample) = out_sample else {
                        return Ok(PullOutcome::NeedMoreInput);
                    };
                    let decoded = self.sample_to_decoded_raw(&sample, start)?;
                    self.produced_any_frame = true;
                    Ok(PullOutcome::Frame(decoded))
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    Ok(PullOutcome::NeedMoreInput)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.handle_stream_change()?;
                    Ok(PullOutcome::StreamChanged)
                }
                Err(e) => Err(map_win_err("decoder ProcessOutput failed", &e)),
            }
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn decode_annex_b(
            &mut self,
            payload: &[u8],
            pts_us: u64,
        ) -> HwResult<Option<MfDecodedRaw>> {
            ensure_thread_com_initialized();
            let start = Instant::now();
            let len_u32 = u32::try_from(payload.len())
                .map_err(|_| HwError::InvalidInput("slice exceeds u32::MAX bytes".to_owned()))?;

            // For async hardware decoder MFTs (Windows HEVC / modern HW MFTs), acquire a
            // `METransformNeedInput` token before calling `ProcessInput`, draining any ready output
            // frames along the way so the MFT's output queue can never stall.
            if self.async_gen.is_some() {
                let _ = self.drain_nonblocking_events()?;
                while self.pending_need_input == 0 {
                    if self.pending_have_output > 0 {
                        self.pending_have_output -= 1;
                        if let PullOutcome::Frame(frame) = self.pull_one_output(start)? {
                            self.queued_outputs.push_back(frame);
                        }
                        let _ = self.drain_nonblocking_events()?;
                        continue;
                    }
                    let ev = {
                        let event_gen = self.async_gen.as_ref().expect("checked is_some");
                        // SAFETY: Blocking wait for async MFT readiness.
                        unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                            .map_err(|e| map_win_err("decoder GetEvent (in) failed", &e))?
                    };
                    let ev_type = unsafe { ev.GetType() }
                        .map_err(|e| map_win_err("decoder IMFMediaEvent::GetType", &e))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_need_input = self.pending_need_input.saturating_add(1);
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        self.pending_have_output = self.pending_have_output.saturating_add(1);
                    }
                }
                self.pending_need_input -= 1;
            }

            // SAFETY: Populating MF input sample with compressed Annex-B bitstream bytes.
            let sample = unsafe { MFCreateSample() }
                .map_err(|e| map_win_err("MFCreateSample failed", &e))?;
            let mem = unsafe { MFCreateMemoryBuffer(len_u32) }
                .map_err(|e| map_win_err("MFCreateMemoryBuffer failed", &e))?;
            let mut ptr_out: *mut u8 = ptr::null_mut();
            unsafe { mem.Lock(&raw mut ptr_out, None, None) }
                .map_err(|e| map_win_err("IMFMediaBuffer::Lock failed", &e))?;
            if !ptr_out.is_null() {
                // SAFETY: `mem` was allocated for `len_u32` bytes.
                unsafe { ptr::copy_nonoverlapping(payload.as_ptr(), ptr_out, payload.len()) };
            }
            unsafe {
                let _ = mem.Unlock();
                mem.SetCurrentLength(len_u32)
                    .map_err(|e| map_win_err("SetCurrentLength failed", &e))?;
                sample
                    .AddBuffer(&mem)
                    .map_err(|e| map_win_err("AddBuffer failed", &e))?;
                sample
                    .SetSampleTime(pts_us.cast_signed().saturating_mul(10))
                    .map_err(|e| map_win_err("SetSampleTime failed", &e))?;
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| map_win_err("decoder ProcessInput failed", &e))?;
            }

            if self.async_gen.is_some() {
                // Poll/wait for `METransformHaveOutput` cleanly without deadlocking if the
                // hardware decoder still needs additional input frames to prime its DPB.
                // Initial 4K/Retina IDR + `MF_E_TRANSFORM_STREAM_CHANGE` renegotiation takes
                // 6-20 ms on hardware MFTs; once steady-state, 12 ms still exits in < 1 ms on
                // fast hardware while preventing late motion frames from sitting unread on idle.
                let mut wait_budget = if !self.produced_any_frame {
                    Duration::from_millis(25)
                } else if self.low_latency {
                    Duration::from_millis(12)
                } else {
                    Duration::from_millis(16)
                };
                let mut poll_start = Instant::now();
                let mut stream_change_retries = 0u32;

                loop {
                    let _ = self.drain_nonblocking_events()?;
                    if self.pending_have_output > 0 {
                        self.pending_have_output -= 1;
                        match self.pull_one_output(start)? {
                            PullOutcome::Frame(frame) => {
                                self.queued_outputs.push_back(frame);
                                break;
                            }
                            PullOutcome::StreamChanged => {
                                // After `SetOutputType` on an async MFT, grant a fresh window for
                                // the follow-up `METransformHaveOutput` carrying the renegotiated
                                // frame so the initial IDR is never abandoned on a static screen.
                                stream_change_retries += 1;
                                poll_start = Instant::now();
                                wait_budget = Duration::from_millis(25);
                                if stream_change_retries <= 3 {
                                    continue;
                                }
                                break;
                            }
                            PullOutcome::NeedMoreInput => break,
                        }
                    }

                    if !self.queued_outputs.is_empty() {
                        break;
                    }

                    if self.pending_need_input == 0 {
                        // MFT has neither requested another input nor emitted output yet: block
                        // until it transitions state (will be either NeedInput or HaveOutput).
                        let ev = {
                            let event_gen = self.async_gen.as_ref().expect("checked is_some");
                            // SAFETY: Blocking wait on active async MFT event queue.
                            unsafe { event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                                .map_err(|e| map_win_err("decoder GetEvent (out) failed", &e))?
                        };
                        let ev_type = unsafe { ev.GetType() }
                            .map_err(|e| map_win_err("decoder IMFMediaEvent::GetType", &e))?;
                        if ev_type == METransformNeedInput.0 as u32 {
                            self.pending_need_input = self.pending_need_input.saturating_add(1);
                        } else if ev_type == METransformHaveOutput.0 as u32 {
                            self.pending_have_output = self.pending_have_output.saturating_add(1);
                        }
                        continue;
                    }

                    // MFT already offered a `NeedInput` token; allow a short window for concurrent
                    // hardware decode completion before yielding `None` to accept the next frame.
                    if poll_start.elapsed() >= wait_budget {
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }

                Ok(self.queued_outputs.pop_front())
            } else {
                // Synchronous decoder MFT path (handles `MF_E_TRANSFORM_STREAM_CHANGE` with retry).
                for _ in 0..2 {
                    match self.pull_one_output(start)? {
                        PullOutcome::Frame(frame) => return Ok(Some(frame)),
                        PullOutcome::StreamChanged => {}
                        PullOutcome::NeedMoreInput => return Ok(None),
                    }
                }
                Ok(None)
            }
        }

        pub(super) fn poll_ready_output(&mut self) -> HwResult<Option<MfDecodedRaw>> {
            if let Some(frame) = self.queued_outputs.pop_front() {
                return Ok(Some(frame));
            }
            if self.async_gen.is_none() {
                return Ok(None);
            }
            let start = Instant::now();
            let _ = self.drain_nonblocking_events()?;
            let mut stream_change_retries = 0u32;
            while self.pending_have_output > 0 {
                self.pending_have_output -= 1;
                match self.pull_one_output(start)? {
                    PullOutcome::Frame(frame) => return Ok(Some(frame)),
                    PullOutcome::StreamChanged => {
                        stream_change_retries += 1;
                        let _ = self.drain_nonblocking_events()?;
                        if stream_change_retries > 3 {
                            break;
                        }
                    }
                    PullOutcome::NeedMoreInput => break,
                }
            }
            Ok(self.queued_outputs.pop_front())
        }

        pub(super) fn flush(&mut self) -> Vec<MfDecodedRaw> {
            ensure_thread_com_initialized();
            let start = Instant::now();
            let mut drained: Vec<MfDecodedRaw> = self.queued_outputs.drain(..).collect();

            // Ask hardware decoder to emit any buffered reference frames before flushing.
            // SAFETY: Standard MFT drain command.
            let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) };

            if self.async_gen.is_some() {
                let drain_deadline = Instant::now() + Duration::from_millis(50);
                while Instant::now() < drain_deadline {
                    let saw_complete = self.drain_nonblocking_events().unwrap_or(true);
                    while self.pending_have_output > 0 {
                        self.pending_have_output -= 1;
                        match self.pull_one_output(start) {
                            Ok(PullOutcome::Frame(f)) => drained.push(f),
                            Ok(PullOutcome::StreamChanged) => {}
                            Ok(PullOutcome::NeedMoreInput) | Err(_) => break,
                        }
                    }
                    if saw_complete {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            } else {
                for _ in 0..16 {
                    match self.pull_one_output(start) {
                        Ok(PullOutcome::Frame(f)) => drained.push(f),
                        Ok(PullOutcome::StreamChanged) => {}
                        Ok(PullOutcome::NeedMoreInput) | Err(_) => break,
                    }
                }
            }

            self.pending_need_input = 0;
            self.pending_have_output = 0;
            self.produced_any_frame = false;
            // SAFETY: Standard MFT flush command; restart async decoder MFTs so they resume
            // emitting `METransformNeedInput` on the next access unit.
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                if self.async_gen.is_some() {
                    let _ = self
                        .mft
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                }
            }
            drained
        }
    }
}

/// Zero-copy Windows D3D11 / DXGI GPU surface implementing [`FrameSurface`].
pub struct WinDxgiSurface {
    inner: ffi::D3d11SurfaceInner,
}

/// Alias for [`WinDxgiSurface`] emphasizing its underlying D3D11 GPU texture backing.
pub type WinD3D11Surface = WinDxgiSurface;

impl WinDxgiSurface {
    /// Direct single-pass readback converting the GPU surface (`BGRA8` / `NV12` / `P010`) straight
    /// into tightly-packed opaque RGBA8 without allocating an intermediate BGRA buffer.
    pub fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
        self.inner.read_rgba_into(dst)
    }

    /// Packed adapter LUID `(high << 32) | low` of the D3D11 device owning this texture.
    pub const fn adapter_luid(&self) -> u64 {
        self.inner.adapter_luid()
    }

    /// Cross-device DXGI shared handle (`0` when this texture is device-local only).
    pub const fn shared_handle(&self) -> usize {
        self.inner.shared_handle()
    }

    /// Crate-internal monotonic surface instance sequence for presentation deduplication
    /// (distinct across recycled pooled textures sharing the same COM pointer or DXGI handle).
    pub(crate) const fn surface_seq(&self) -> u64 {
        self.inner.surface_seq()
    }

    /// Crate-internal borrow of the underlying D3D11 GPU texture for zero-copy `DirectComposition`
    /// presentation and D3D11 compute shader compositing.
    pub(crate) fn d3d11_texture(&self) -> &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D {
        self.inner.texture()
    }

    /// Crate-internal borrow of the D3D11 device that owns [`Self::d3d11_texture`].
    pub(crate) fn d3d11_device(&self) -> &windows::Win32::Graphics::Direct3D11::ID3D11Device {
        self.inner.device()
    }

    /// Crate-internal constructor wrapping a composed GPU `ID3D11Texture2D` (e.g. output from
    /// `WinD3D11HybridCasComposer`) into a zero-copy [`WinDxgiSurface`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_d3d11_texture(
        texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        context: Arc<std::sync::Mutex<windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext>>,
        device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        adapter_luid: u64,
        shared_handle: usize,
        pool_token: Option<Arc<()>>,
    ) -> Self {
        Self {
            inner: ffi::D3d11SurfaceInner::new(
                texture,
                context,
                device,
                width,
                height,
                pixel_format,
                adapter_luid,
                shared_handle,
                None,
                None,
                pool_token,
            ),
        }
    }
}

impl fmt::Debug for WinDxgiSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinDxgiSurface")
            .field("width", &self.inner.width())
            .field("height", &self.inner.height())
            .field("pixel_format", &self.inner.pixel_format())
            .field("adapter_luid", &self.inner.adapter_luid())
            .finish()
    }
}

impl FrameSurface for WinDxgiSurface {
    fn width(&self) -> u32 {
        self.inner.width()
    }

    fn height(&self) -> u32 {
        self.inner.height()
    }

    fn pixel_format(&self) -> PixelFormat {
        self.inner.pixel_format()
    }

    fn native_handle(&self) -> NativeSurfaceHandle {
        NativeSurfaceHandle::WindowsDxgi {
            adapter_luid: self.inner.adapter_luid(),
            shared_handle: self.inner.shared_handle(),
        }
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
        self.inner.read_bgra_into(dst)
    }

    fn read_bgra_rects_into(&self, dst: &mut [u8], rects: &[DirtyRect]) -> HwResult<()> {
        self.inner.read_bgra_rects_into(dst, rects)
    }

    fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
        self.inner.read_rgba_into(dst)
    }

    fn read_rgba_scaled_into(&self, dst_w: u32, dst_h: u32, dst: &mut [u8]) -> HwResult<bool> {
        self.inner.read_rgba_scaled_into(dst_w, dst_h, dst)
    }

    fn read_rgba_scaled_guarantees_opaque(&self) -> bool {
        // All D3D11 readback paths (`copy_or_swap_bgra_stripe` with `swap_rb = true`,
        // `nv12_to_rgb32_stripe`, and `p010_to_bgra_or_rgba_strided`) unconditionally write
        // opaque alpha `0xFF` into every RGBA pixel.
        true
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Windows DXGI Desktop Duplication capture source delivering GPU textures + `DirtyRects` + `MoveRects`,
/// with automatic Secure Desktop (`Winlogon` / UAC) & display-mode transition recovery.
pub struct WinDxgiCaptureSource {
    config: CaptureConfig,
    inner: Option<ffi::DxgiCaptureInner>,
    desktop_sync: ffi::CaptureDesktopSync,
    started: bool,
    has_started_before: bool,
    recover_after: Option<Instant>,
    next_frame_id: u64,
}

impl fmt::Debug for WinDxgiCaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinDxgiCaptureSource")
            .field("config", &self.config)
            .field("running", &self.started)
            .field("attached", &self.inner.is_some())
            .field("next_frame_id", &self.next_frame_id)
            .finish_non_exhaustive()
    }
}

impl WinDxgiCaptureSource {
    /// Creates a new DXGI Desktop Duplication source (call [`VideoCaptureSource::start`] to attach).
    pub fn new(config: CaptureConfig) -> HwResult<Self> {
        config.validate()?;
        Ok(Self {
            config,
            inner: None,
            desktop_sync: ffi::CaptureDesktopSync::new(),
            started: false,
            has_started_before: false,
            recover_after: None,
            next_frame_id: 0,
        })
    }

    fn try_reattach(&mut self) -> bool {
        let _ = self.desktop_sync.sync_to_input_desktop();
        if let Ok(inner) = ffi::DxgiCaptureInner::start_with_handover(
            self.config.display_index,
            crate::dxgi_lease::DXGI_REATTACH_HANDOVER_BUDGET,
        ) {
            self.inner = Some(inner);
            self.recover_after = None;
            true
        } else {
            self.recover_after = Some(Instant::now() + Duration::from_millis(120));
            false
        }
    }
}

impl VideoCaptureSource for WinDxgiCaptureSource {
    fn start(&mut self) -> HwResult<()> {
        if self.started && self.inner.is_some() {
            return Ok(());
        }
        let budget = if self.has_started_before {
            crate::dxgi_lease::DXGI_REATTACH_HANDOVER_BUDGET
        } else {
            crate::dxgi_lease::DXGI_INITIAL_START_HANDOVER_BUDGET
        };
        self.has_started_before = true;
        let _ = self.desktop_sync.sync_to_input_desktop();
        let inner = ffi::DxgiCaptureInner::start_with_handover(self.config.display_index, budget)?;
        self.inner = Some(inner);
        self.started = true;
        self.recover_after = None;
        self.next_frame_id = 0;
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.inner.take();
        self.started = false;
        self.recover_after = None;
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
        if !self.started {
            return Err(HwError::Capture(
                "WinDxgiCaptureSource is not started".to_owned(),
            ));
        }
        if self.inner.is_none() {
            if self
                .recover_after
                .is_some_and(|deadline| Instant::now() < deadline)
            {
                std::thread::sleep(timeout.min(Duration::from_millis(16)));
                return Err(HwError::Timeout(
                    "DXGI desktop transition settling (UAC/Lock Screen)".to_owned(),
                ));
            }
            if !self.try_reattach() {
                std::thread::sleep(timeout.min(Duration::from_millis(16)));
                return Err(HwError::Timeout(
                    "DXGI waiting for active desktop after UAC/Lock Screen switch".to_owned(),
                ));
            }
        }

        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let raw = match self
            .inner
            .as_mut()
            .expect("reattached above")
            .next_frame(timeout_ms)
        {
            Ok(raw) => raw,
            Err(HwError::Capture(msg)) if msg.contains("access lost") => {
                // Desktop switched (e.g. UAC Secure Desktop, Lock Screen, display mode change):
                // drop stale duplication, switch thread desktop if permitted, and reattach cleanly.
                self.inner.take();
                let _ = self.try_reattach();
                return Err(HwError::Timeout(
                    "DXGI duplication reattaching after desktop/mode switch".to_owned(),
                ));
            }
            Err(err) => return Err(err),
        };
        let width = raw.surface.width();
        let height = raw.surface.height();
        let pixel_format = raw.surface.pixel_format();
        let surface = Arc::new(WinDxgiSurface { inner: raw.surface });
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.saturating_add(1);

        Ok(CapturedFrame {
            frame_id,
            capture_ts_us: monotonic_now_us(),
            width,
            height,
            pixel_format,
            dirty_rects: raw.dirty_rects,
            move_rects: raw.move_rects,
            surface,
            is_idle: raw.is_idle,
        })
    }

    fn is_running(&self) -> bool {
        self.started
    }
}

enum WinEncoderBackend {
    DirectNvenc(Box<win_nvenc::DirectNvencBackend>),
    MediaFoundation(Box<ffi::MfEncoderInner>),
}

/// Windows Direct NVENC (`nvEncodeAPI64.dll`) + Media Foundation D3D11 low-latency hardware video encoder.
///
/// Automatically selects zero-copy Direct NVENC on NVIDIA GPUs (with multi-slice, LTR/RFI, 4:4:4,
/// and 10-bit support) and transparently falls back to Media Foundation (`GpuBgraToNv12` + async
/// hardware MFT) on AMD, Intel, VM, or driver-mismatch hosts.
pub struct WinMfVideoEncoder {
    config: EncodeConfig,
    backend: WinEncoderBackend,
    color_profile: win_nvenc::NvencColorProfile,
    nvenc_fallback_reason: Option<String>,
    force_next_keyframe: bool,
    frames_since_keyframe: u32,
    cached_param_sets: Option<ParameterSets>,
    scratch_bgra: Vec<u8>,
}

impl fmt::Debug for WinMfVideoEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("WinMfVideoEncoder");
        s.field("backend_kind", &self.backend_kind())
            .field("config", &self.config)
            .field("uses_gpu_nv12", &self.uses_gpu_nv12_pipeline())
            .field("color_profile", &self.color_profile)
            .field("force_next_keyframe", &self.force_next_keyframe)
            .field("has_cached_param_sets", &self.cached_param_sets.is_some());
        match &self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => {
                s.field("nvenc", nvenc);
                if let Some(ref reason) = self.nvenc_fallback_reason {
                    s.field("nvenc_fallback_reason", reason);
                }
            }
            WinEncoderBackend::MediaFoundation(mf) => {
                s.field("gpu_nv12_diag", &mf.gpu_nv12_diag())
                    .field("ltr_enabled", &mf.supports_ltr())
                    .field("nvenc_fallback_reason", &self.nvenc_fallback_reason);
            }
        }
        s.finish_non_exhaustive()
    }
}

impl WinMfVideoEncoder {
    /// Creates a new Windows hardware video encoder, preferring Direct NVENC (`nvEncodeAPI64.dll`)
    /// with transparent fallback to the Media Foundation D3D11 hardware MFT backend.
    ///
    /// Automatically honors `config.chroma_format`, `config.bit_depth`, and `config.hdr` via
    /// Direct NVENC (falling back cleanly to 4:2:0 8-bit Direct NVENC or Media Foundation if the
    /// host GPU does not support the requested color profile).
    fn create_backend(
        config: &EncodeConfig,
    ) -> HwResult<(WinEncoderBackend, win_nvenc::NvencColorProfile, Option<String>)> {
        let requested_profile = win_nvenc::NvencColorProfile {
            chroma_444: config.chroma_format == ChromaFormat::Yuv444,
            bit_depth_10: config.bit_depth == BitDepth::Bit10,
            hdr: config.hdr,
        };
        let default_profile = win_nvenc::NvencColorProfile::default();
        match win_nvenc::DirectNvencBackend::try_new(config, requested_profile) {
            Ok(nvenc) => Ok((
                WinEncoderBackend::DirectNvenc(Box::new(nvenc)),
                requested_profile,
                None,
            )),
            Err(nvenc_err) if requested_profile != default_profile => {
                match win_nvenc::DirectNvencBackend::try_new(config, default_profile) {
                    Ok(nvenc) => Ok((
                        WinEncoderBackend::DirectNvenc(Box::new(nvenc)),
                        default_profile,
                        Some(format!(
                            "requested NVENC color profile {requested_profile:?} unsupported ({nvenc_err}); fell back to 4:2:0 8-bit Direct NVENC"
                        )),
                    )),
                    Err(fallback_err) => {
                        let mf = ffi::MfEncoderInner::create(
                            config.codec,
                            config.width,
                            config.height,
                            config.fps,
                            config.bitrate_bps,
                            config.low_latency,
                            config.max_keyframe_interval,
                        )?;
                        Ok((
                            WinEncoderBackend::MediaFoundation(Box::new(mf)),
                            default_profile,
                            Some(format!("{nvenc_err}; 4:2:0 fallback: {fallback_err}")),
                        ))
                    }
                }
            }
            Err(nvenc_err) => {
                let mf = ffi::MfEncoderInner::create(
                    config.codec,
                    config.width,
                    config.height,
                    config.fps,
                    config.bitrate_bps,
                    config.low_latency,
                    config.max_keyframe_interval,
                )?;
                Ok((
                    WinEncoderBackend::MediaFoundation(Box::new(mf)),
                    default_profile,
                    Some(nvenc_err.to_string()),
                ))
            }
        }
    }

    pub fn new(mut config: EncodeConfig) -> HwResult<Self> {
        config.validate()?;
        let (backend, color_profile, nvenc_fallback_reason) = Self::create_backend(&config)?;
        config.chroma_format = if color_profile.chroma_444 {
            ChromaFormat::Yuv444
        } else {
            ChromaFormat::Yuv420
        };
        config.bit_depth = if color_profile.bit_depth_10 {
            BitDepth::Bit10
        } else {
            BitDepth::Bit8
        };
        config.hdr = color_profile.hdr && color_profile.bit_depth_10;
        Ok(Self {
            config,
            backend,
            color_profile,
            nvenc_fallback_reason,
            force_next_keyframe: true,
            frames_since_keyframe: 0,
            cached_param_sets: None,
            scratch_bgra: Vec::new(),
        })
    }

    /// Active Windows hardware encoder backend identifier:
    /// `"nvenc_direct"`, `"mf_gpu_nv12"`, or `"mf_cpu"`.
    pub const fn backend_kind(&self) -> &'static str {
        match &self.backend {
            WinEncoderBackend::DirectNvenc(_) => "nvenc_direct",
            WinEncoderBackend::MediaFoundation(mf) => {
                if mf.uses_gpu_nv12() {
                    "mf_gpu_nv12"
                } else {
                    "mf_cpu"
                }
            }
        }
    }

    /// Returns `true` when zero-copy VRAM -> GPU NVENC / D3D11 `VideoProcessor` pipeline is active
    /// (`"nvenc_direct"` or `"mf_gpu_nv12"`).
    pub const fn uses_gpu_nv12(&self) -> bool {
        self.uses_gpu_nv12_pipeline()
    }

    /// Returns `true` when zero-copy VRAM -> GPU NVENC / D3D11 `VideoProcessor` pipeline is active.
    pub const fn uses_gpu_nv12_pipeline(&self) -> bool {
        match &self.backend {
            WinEncoderBackend::DirectNvenc(_) => true,
            WinEncoderBackend::MediaFoundation(mf) => mf.uses_gpu_nv12(),
        }
    }

    /// Returns the effective chroma subsampling format active on this encoder session.
    pub const fn effective_chroma_format(&self) -> ChromaFormat {
        if self.color_profile.chroma_444 {
            ChromaFormat::Yuv444
        } else {
            ChromaFormat::Yuv420
        }
    }

    /// Returns the effective component bit depth active on this encoder session.
    pub const fn effective_bit_depth(&self) -> BitDepth {
        if self.color_profile.bit_depth_10 {
            BitDepth::Bit10
        } else {
            BitDepth::Bit8
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_nvenc_with_verified_recovery(
        nvenc: &mut win_nvenc::DirectNvencBackend,
        d3d_surface: Option<&ffi::D3d11SurfaceInner>,
        cpu_bgra: Option<&[u8]>,
        capture_ts_us: u64,
        was_forced: bool,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Option<win_nvenc::NvencEncodedUnit>> {
        let Some(unit) = nvenc.encode_texture_or_bgra(
            d3d_surface,
            cpu_bgra,
            capture_ts_us,
            was_forced,
            mark_ltr_slot,
            recover_ltr_slot,
        )?
        else {
            return Ok(None);
        };
        if unit.recovery_verified {
            return Ok(Some(unit));
        }
        // Hardware failed to confirm requested recovery/forced IDR (emitted non-IDR or unverified
        // LTR recovery). Immediately force a verified strict IDR instead of emitting an unverified
        // recovery frame.
        let retry = nvenc.encode_texture_or_bgra(
            d3d_surface,
            cpu_bgra,
            capture_ts_us.saturating_add(1),
            true,
            None,
            None,
        )?;
        Ok(retry.filter(|idr_unit| idr_unit.is_idr))
    }

    fn encode_mf_with_verified_recovery(
        mf: &mut ffi::MfEncoderInner,
        d3d_surface: Option<&ffi::D3d11SurfaceInner>,
        cpu_bgra: Option<&[u8]>,
        was_forced: bool,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Option<ffi::MfEncodedUnit>> {
        let Some(unit) = mf.encode_texture_or_bgra(
            d3d_surface,
            cpu_bgra,
            was_forced,
            mark_ltr_slot,
            recover_ltr_slot,
        )?
        else {
            return Ok(None);
        };
        if unit.recovery_verified {
            return Ok(Some(unit));
        }
        // MFT emitted a non-IDR frame without confirming our requested LTR anchor in
        // `MFSampleExtension_LongTermReferenceFrameInfo`. Native LTR is now disabled and anchors
        // cleared; immediately force a verified IDR so we never emit an unverified P-frame.
        let retry = mf.encode_texture_or_bgra(d3d_surface, cpu_bgra, true, None, None)?;
        Ok(retry.filter(|idr_unit| idr_unit.actual_is_idr))
    }

    fn validate_frame_dimensions(&self, frame: &CapturedFrame) -> HwResult<()> {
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
        Ok(())
    }

    /// Internal hook for `HardwareVideoEncoder::encode_frame_with_ltr` (wired by integrator):
    /// supports true NVENC/MFT LTR slot marking and recovery with clean IDR fallback when LTR
    /// is unavailable or unconfirmed.
    pub fn encode_with_ltr_internal(
        &mut self,
        frame: &CapturedFrame,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Vec<EncodedSlice>> {
        self.validate_frame_dimensions(frame)?;

        if self.config.max_keyframe_interval > 0
            && self.frames_since_keyframe >= self.config.max_keyframe_interval
        {
            self.force_next_keyframe = true;
        }
        let was_forced = self.force_next_keyframe;

        let dxgi_surf = frame.surface.as_any().downcast_ref::<WinDxgiSurface>();
        let cpu_bgra: Option<&[u8]> = if dxgi_surf.is_some() {
            None
        } else {
            let needed = PixelFormat::bgra_byte_len(frame.width, frame.height)?;
            if self.scratch_bgra.len() != needed {
                self.scratch_bgra.resize(needed, 0);
            }
            frame.surface.read_bgra_into(&mut self.scratch_bgra)?;
            Some(&self.scratch_bgra)
        };

        let (payload, encode_latency_us, effective_forced, is_ltr_marked) = match &mut self.backend
        {
            WinEncoderBackend::DirectNvenc(nvenc) => {
                let Some(unit) = Self::encode_nvenc_with_verified_recovery(
                    nvenc,
                    dxgi_surf.map(|s| &s.inner),
                    cpu_bgra,
                    frame.capture_ts_us,
                    was_forced,
                    mark_ltr_slot,
                    recover_ltr_slot,
                )?
                else {
                    if nvenc.requires_verified_idr() {
                        self.force_next_keyframe = true;
                    }
                    return Ok(Vec::new());
                };
                (
                    unit.payload,
                    unit.encode_latency_us,
                    unit.is_idr,
                    unit.is_ltr_marked,
                )
            }
            WinEncoderBackend::MediaFoundation(mf) => {
                let Some(unit) = Self::encode_mf_with_verified_recovery(
                    mf,
                    dxgi_surf.map(|s| &s.inner),
                    cpu_bgra,
                    was_forced,
                    mark_ltr_slot,
                    recover_ltr_slot,
                )?
                else {
                    if mf.requires_verified_idr() {
                        self.force_next_keyframe = true;
                    }
                    return Ok(Vec::new());
                };
                (
                    unit.payload,
                    unit.encode_latency_us,
                    unit.actual_is_idr,
                    unit.is_ltr_marked,
                )
            }
        };

        let (is_keyframe, slices) = win_nvenc::package_annex_b_slices(
            self.config.codec,
            payload,
            &mut self.cached_param_sets,
            effective_forced,
            self.config.slice_count,
            frame.frame_id,
            frame.capture_ts_us,
            encode_latency_us,
            is_ltr_marked,
        );
        self.force_next_keyframe = match &self.backend {
            WinEncoderBackend::MediaFoundation(mf) => mf.requires_verified_idr(),
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.requires_verified_idr(),
        };
        if is_keyframe {
            self.frames_since_keyframe = 0;
        } else {
            self.frames_since_keyframe = self.frames_since_keyframe.saturating_add(1);
        }
        Ok(slices)
    }

    /// Direct timestamp-based Reference Frame Invalidation hook for Direct NVENC sessions.
    pub fn invalidate_ref_frame_internal(&mut self, timestamp_us: u64) -> HwResult<()> {
        match &mut self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.invalidate_ref_frame(timestamp_us),
            WinEncoderBackend::MediaFoundation(_) => {
                self.force_next_keyframe = true;
                Err(HwError::Unsupported(
                    "reference frame invalidation requires Direct NVENC; scheduled IDR fallback"
                        .to_owned(),
                ))
            }
        }
    }

    /// Internal hook to switch the encoder into YUV 4:4:4 (`chromaFormatIDC = 3`), 10-bit
    /// (`P010` / `pixelBitDepthMinus8 = 2`), and/or HDR Rec.2020 PQ mode via Direct NVENC.
    ///
    /// Atomically preserves the existing session untouched if the host GPU does not support the
    /// requested profile.
    pub fn enable_chroma_444_or_10bit_internal(
        &mut self,
        chroma_444: bool,
        bit_depth_10: bool,
        hdr: bool,
    ) -> HwResult<()> {
        let requested = win_nvenc::NvencColorProfile {
            chroma_444,
            bit_depth_10,
            hdr,
        };
        if let WinEncoderBackend::DirectNvenc(ref nvenc) = self.backend
            && nvenc.color_profile() == requested
        {
            return Ok(());
        }
        let upgraded = win_nvenc::DirectNvencBackend::try_new(&self.config, requested)?;
        self.backend = WinEncoderBackend::DirectNvenc(Box::new(upgraded));
        self.color_profile = requested;
        self.config.chroma_format = if chroma_444 {
            ChromaFormat::Yuv444
        } else {
            ChromaFormat::Yuv420
        };
        self.config.bit_depth = if bit_depth_10 {
            BitDepth::Bit10
        } else {
            BitDepth::Bit8
        };
        self.config.hdr = hdr;
        self.nvenc_fallback_reason = None;
        self.cached_param_sets = None;
        self.force_next_keyframe = true;
        self.frames_since_keyframe = 0;
        Ok(())
    }
}

impl HardwareVideoEncoder for WinMfVideoEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        true
    }

    fn effective_chroma_format(&self) -> ChromaFormat {
        WinMfVideoEncoder::effective_chroma_format(self)
    }

    fn effective_bit_depth(&self) -> BitDepth {
        WinMfVideoEncoder::effective_bit_depth(self)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
        if bitrate_bps < 100_000 {
            return Err(HwError::InvalidConfig(format!(
                "bitrate_bps must be >= 100_000, got {bitrate_bps}"
            )));
        }
        match &mut self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.set_bitrate(bitrate_bps)?,
            WinEncoderBackend::MediaFoundation(mf) => mf.set_bitrate(bitrate_bps)?,
        }
        self.config.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn force_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    fn supports_native_ltr(&self) -> bool {
        match &self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.supports_ltr(),
            WinEncoderBackend::MediaFoundation(mf) => mf.supports_ltr(),
        }
    }

    fn max_ltr_slots(&self) -> usize {
        match &self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.max_ltr_slots(),
            WinEncoderBackend::MediaFoundation(mf) => mf.max_ltr_slots(),
        }
    }

    fn request_intra_refresh(&mut self, refresh_frames: u32) -> bool {
        match &mut self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.request_intra_refresh(refresh_frames),
            WinEncoderBackend::MediaFoundation(_) => false,
        }
    }

    fn reconfigure_resolution(&mut self, width: u32, height: u32) -> HwResult<()> {
        if width == self.config.width && height == self.config.height {
            return Ok(());
        }
        let mut next_config = self.config.clone();
        next_config.width = width;
        next_config.height = height;
        next_config.validate()?;

        // Recreate the Direct NVENC or Media Foundation encoder transform cleanly at the new
        // dimensions before swapping so any error preserves the active session untouched.
        let (backend, color_profile, nvenc_fallback_reason) = Self::create_backend(&next_config)?;
        let new_hdr = color_profile.hdr && color_profile.bit_depth_10;
        if color_profile.chroma_444 != self.color_profile.chroma_444
            || color_profile.bit_depth_10 != self.color_profile.bit_depth_10
            || new_hdr != self.config.hdr
        {
            return Err(HwError::Codec(format!(
                "Windows encoder resize to {width}x{height} changed negotiated contract: (444={}, 10bit={}, hdr={}) -> (444={}, 10bit={}, hdr={})",
                self.color_profile.chroma_444,
                self.color_profile.bit_depth_10,
                self.config.hdr,
                color_profile.chroma_444,
                color_profile.bit_depth_10,
                new_hdr,
            )));
        }
        next_config.chroma_format = if color_profile.chroma_444 {
            ChromaFormat::Yuv444
        } else {
            ChromaFormat::Yuv420
        };
        next_config.bit_depth = if color_profile.bit_depth_10 {
            BitDepth::Bit10
        } else {
            BitDepth::Bit8
        };
        next_config.hdr = new_hdr;
        match &mut self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.flush(),
            WinEncoderBackend::MediaFoundation(mf) => mf.flush(),
        }
        self.config = next_config;
        self.backend = backend;
        self.color_profile = color_profile;
        self.nvenc_fallback_reason = nvenc_fallback_reason;
        self.force_next_keyframe = true;
        self.frames_since_keyframe = 0;
        self.cached_param_sets = None;
        self.scratch_bgra.clear();
        Ok(())
    }

    fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>> {
        self.encode_with_ltr_internal(frame, None, None)
    }

    fn encode_frame_with_ltr(
        &mut self,
        frame: &CapturedFrame,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Vec<EncodedSlice>> {
        self.encode_with_ltr_internal(frame, mark_ltr_slot, recover_ltr_slot)
    }

    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        match &mut self.backend {
            WinEncoderBackend::DirectNvenc(nvenc) => nvenc.flush(),
            WinEncoderBackend::MediaFoundation(mf) => mf.flush(),
        }
        self.force_next_keyframe = true;
        Ok(Vec::new())
    }
}

/// Order-safe multi-slice Annex-B access-unit reassembler for [`WinMfVideoDecoder`].
#[derive(Default)]
struct MultiSliceAuReassembler {
    frame_id: Option<u64>,
    expected_slices: u8,
    received_slices: u8,
    slots: Vec<Option<Vec<u8>>>,
    assembled: Vec<u8>,
}

impl MultiSliceAuReassembler {
    fn clear(&mut self) {
        self.frame_id = None;
        self.expected_slices = 0;
        self.received_slices = 0;
        self.slots.clear();
        self.assembled.clear();
    }

    /// Inserts one slice of a multi-slice frame into its `slice_id` slot.
    ///
    /// Returns `Ok(Some(&[u8]))` only once all `0..slice_count` slices for `frame_id` have
    /// arrived, concatenated in exact slice order `0..slice_count`. Out-of-order arrivals are
    /// reordered transparently; missing slices never trigger an incomplete decode.
    fn push(
        &mut self,
        frame_id: u64,
        slice_id: u8,
        slice_count: u8,
        payload: &[u8],
    ) -> HwResult<Option<&[u8]>> {
        if slice_count == 0 || slice_id >= slice_count {
            return Err(HwError::InvalidInput(format!(
                "invalid slice header: slice_id={slice_id} for slice_count={slice_count}"
            )));
        }

        if self.frame_id != Some(frame_id) || self.expected_slices != slice_count {
            self.frame_id = Some(frame_id);
            self.expected_slices = slice_count;
            self.received_slices = 0;
            self.slots.clear();
            self.slots.resize_with(usize::from(slice_count), || None);
        }

        let slot = &mut self.slots[usize::from(slice_id)];
        if slot.is_none() {
            self.received_slices = self.received_slices.saturating_add(1);
        }
        *slot = Some(payload.to_vec());

        if self.received_slices < slice_count {
            return Ok(None);
        }

        self.assembled.clear();
        for part in self.slots.iter().flatten() {
            self.assembled.extend_from_slice(part);
        }
        self.frame_id = None;
        self.expected_slices = 0;
        self.received_slices = 0;
        self.slots.clear();
        Ok(Some(&self.assembled))
    }
}

/// Windows Media Foundation + D3D11 async low-latency hardware video decoder.
pub struct WinMfVideoDecoder {
    config: DecodeConfig,
    inner: ffi::MfDecoderInner,
    /// Order-safe access-unit reassembler used only when `slice.slice_count > 1`.
    au_reassembler: MultiSliceAuReassembler,
    /// FIFO correlation queue pairing submitted access units with decoded frames across async DPB delay.
    in_flight_meta: VecDeque<(u64, u64)>,
    last_frame_id: u64,
    last_capture_ts_us: u64,
}

impl fmt::Debug for WinMfVideoDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinMfVideoDecoder")
            .field("config", &self.config)
            .field("uses_async_mft", &self.inner.uses_async_mft())
            .field("uses_gpu_vp", &self.inner.uses_gpu_vp())
            .finish_non_exhaustive()
    }
}

impl WinMfVideoDecoder {
    /// Creates a new Windows Media Foundation async/sync hardware decoder MFT with D3D11 GPU
    /// `NV12 -> BGRA8` output acceleration.
    pub fn new(config: DecodeConfig) -> HwResult<Self> {
        config.validate()?;
        let inner = ffi::MfDecoderInner::create(
            config.codec,
            config.width,
            config.height,
            config.low_latency,
            config.bit_depth,
            config.output_format,
            config.hdr,
        )?;
        Ok(Self {
            config,
            inner,
            au_reassembler: MultiSliceAuReassembler::default(),
            in_flight_meta: VecDeque::with_capacity(8),
            last_frame_id: 0,
            last_capture_ts_us: 0,
        })
    }

    fn record_in_flight(&mut self, frame_id: u64, capture_ts_us: u64) {
        if self.in_flight_meta.len() >= 32 {
            let _ = self.in_flight_meta.pop_front();
        }
        self.in_flight_meta.push_back((frame_id, capture_ts_us));
    }

    fn take_output_meta(&mut self) -> (u64, u64) {
        self.in_flight_meta
            .pop_front()
            .unwrap_or((self.last_frame_id, self.last_capture_ts_us))
    }

    fn wrap_decoded_raw(
        decoded: ffi::MfDecodedRaw,
        frame_id: u64,
        capture_ts_us: u64,
    ) -> HwResult<DecodedFrame> {
        let surface: Arc<dyn FrameSurface> = match decoded.surface {
            ffi::MfDecodedSurface::Gpu(gpu) => Arc::new(WinDxgiSurface { inner: gpu }),
            ffi::MfDecodedSurface::CpuBgra(bgra) => Arc::new(CpuFrameSurface::from_bgra(
                decoded.width,
                decoded.height,
                bgra,
            )?),
        };
        Ok(DecodedFrame {
            frame_id,
            capture_ts_us,
            decode_done_ts_us: monotonic_now_us(),
            decode_latency_us: decoded.decode_latency_us,
            width: decoded.width,
            height: decoded.height,
            pixel_format: PixelFormat::Bgra8,
            surface,
        })
    }
}

impl HardwareVideoDecoder for WinMfVideoDecoder {
    fn config(&self) -> &DecodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        true
    }

    fn decode_slice(&mut self, slice: &EncodedSlice) -> HwResult<Option<DecodedFrame>> {
        if slice.codec != self.config.codec {
            return Err(HwError::InvalidInput(format!(
                "slice codec {:?} does not match decoder codec {:?}",
                slice.codec, self.config.codec
            )));
        }
        if slice.slice_count == 0 || slice.slice_id >= slice.slice_count {
            return Err(HwError::InvalidInput(format!(
                "invalid slice index: slice_id={} for slice_count={}",
                slice.slice_id, slice.slice_count
            )));
        }

        self.last_frame_id = slice.frame_id;
        self.last_capture_ts_us = slice.capture_ts_us;

        let decoded = if slice.slice_count == 1 {
            self.au_reassembler.clear();
            let res = self
                .inner
                .decode_annex_b(&slice.payload, slice.capture_ts_us)?;
            self.record_in_flight(slice.frame_id, slice.capture_ts_us);
            res
        } else {
            let Some(assembled) = self.au_reassembler.push(
                slice.frame_id,
                slice.slice_id,
                slice.slice_count,
                &slice.payload,
            )?
            else {
                return Ok(None);
            };
            let res = self.inner.decode_annex_b(assembled, slice.capture_ts_us)?;
            self.record_in_flight(slice.frame_id, slice.capture_ts_us);
            res
        };

        let Some(decoded) = decoded else {
            return Ok(None);
        };
        let (frame_id, capture_ts_us) = self.take_output_meta();
        Self::wrap_decoded_raw(decoded, frame_id, capture_ts_us).map(Some)
    }

    fn poll_output(&mut self) -> HwResult<Option<DecodedFrame>> {
        if self.in_flight_meta.is_empty() && !self.inner.has_queued_output() {
            return Ok(None);
        }
        let Some(decoded) = self.inner.poll_ready_output()? else {
            return Ok(None);
        };
        let (frame_id, capture_ts_us) = self.take_output_meta();
        Self::wrap_decoded_raw(decoded, frame_id, capture_ts_us).map(Some)
    }

    fn flush(&mut self) -> HwResult<Vec<DecodedFrame>> {
        self.au_reassembler.clear();
        let drained = self.inner.flush();
        let mut frames = Vec::with_capacity(drained.len());
        for raw in drained {
            let (frame_id, capture_ts_us) = self.take_output_meta();
            frames.push(Self::wrap_decoded_raw(raw, frame_id, capture_ts_us)?);
        }
        self.in_flight_meta.clear();
        Ok(frames)
    }
}

pub(crate) fn has_hardware_video_decoder(codec: VideoCodec) -> bool {
    static H264: OnceLock<bool> = OnceLock::new();
    static HEVC: OnceLock<bool> = OnceLock::new();
    static AV1: OnceLock<bool> = OnceLock::new();
    match codec {
        VideoCodec::H264 => *H264.get_or_init(|| ffi::probe_hw_video_decoder(VideoCodec::H264)),
        VideoCodec::Hevc => *HEVC.get_or_init(|| ffi::probe_hw_video_decoder(VideoCodec::Hevc)),
        VideoCodec::Av1 => *AV1.get_or_init(|| ffi::probe_hw_video_decoder(VideoCodec::Av1)),
    }
}

pub(crate) fn has_hardware_video_encoder(codec: VideoCodec) -> bool {
    static H264: OnceLock<bool> = OnceLock::new();
    static HEVC: OnceLock<bool> = OnceLock::new();
    static AV1: OnceLock<bool> = OnceLock::new();
    match codec {
        VideoCodec::H264 => *H264.get_or_init(|| ffi::probe_hw_video_encoder(VideoCodec::H264)),
        VideoCodec::Hevc => *HEVC.get_or_init(|| ffi::probe_hw_video_encoder(VideoCodec::Hevc)),
        VideoCodec::Av1 => *AV1.get_or_init(|| ffi::probe_hw_video_encoder(VideoCodec::Av1)),
    }
}

pub(crate) fn has_hardware_hevc_444_encoder() -> bool {
    static HEVC_444: OnceLock<bool> = OnceLock::new();
    *HEVC_444.get_or_init(|| {
        const PROBE_W: u32 = 256;
        const PROBE_H: u32 = 144;
        let mut cfg = EncodeConfig::low_latency(PROBE_W, PROBE_H, 60, VideoCodec::Hevc);
        cfg.chroma_format = ChromaFormat::Yuv444;
        cfg.bit_depth = BitDepth::Bit8;
        cfg.bitrate_bps = 4_000_000;
        let Ok(mut enc) = WinMfVideoEncoder::new(cfg) else {
            return false;
        };
        if enc.effective_chroma_format() != ChromaFormat::Yuv444 {
            return false;
        }
        let bgra = vec![0x80u8; (PROBE_W * PROBE_H * 4) as usize];
        let Ok(surf) = CpuFrameSurface::from_bgra(PROBE_W, PROBE_H, bgra) else {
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
        enc.encode_frame(&frame).is_ok_and(|slices| {
            slices.first().is_some_and(|slice| {
                slice
                    .parameter_sets
                    .as_ref()
                    .and_then(|ps| crate::nalu::hevc_sps_chroma_format_idc(&ps.sps))
                    == Some(3)
            })
        })
    })
}

#[allow(unsafe_code)]
pub(crate) fn main_display_refresh_hz() -> u32 {
    use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
    use windows_core::PCWSTR;

    // SAFETY: `DEVMODEW` is a plain Win32 POD struct initialized with its exact byte size.
    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    // SAFETY: Null device name queries the primary display's current mode.
    let ok = unsafe { EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &raw mut dm) };
    if ok.as_bool() && dm.dmDisplayFrequency >= 24 {
        dm.dmDisplayFrequency.clamp(24, 240)
    } else {
        60
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_slice_reassembler_reorders_and_rejects_invalid_or_incomplete() {
        let mut r = MultiSliceAuReassembler::default();
        assert!(r.push(1, 0, 0, &[1]).is_err());
        assert!(r.push(1, 4, 4, &[1]).is_err());

        // Out-of-order slices (2, 0, 3, 1) reassemble strictly as 0, 1, 2, 3.
        assert!(r.push(10, 2, 4, b"CC").expect("s2").is_none());
        assert!(r.push(10, 0, 4, b"AA").expect("s0").is_none());
        assert!(r.push(10, 3, 4, b"DD").expect("s3").is_none());
        // Duplicate slice_id 3 must not prematurely trigger decode.
        assert!(r.push(10, 3, 4, b"DD").expect("s3 dup").is_none());
        let complete = r.push(10, 1, 4, b"BB").expect("s1").expect("assembled");
        assert_eq!(complete, b"AABBCCDD");

        // Dropped slice 0 followed by slice 1..3 must NOT emit an incomplete frame.
        assert!(r.push(11, 1, 4, b"1").expect("f11 s1").is_none());
        assert!(r.push(11, 2, 4, b"2").expect("f11 s2").is_none());
        assert!(r.push(11, 3, 4, b"3").expect("f11 s3").is_none());
        // New frame resets incomplete frame 11 cleanly.
        assert!(r.push(12, 0, 2, b"X").expect("f12 s0").is_none());
        assert_eq!(
            r.push(12, 1, 2, b"Y").expect("f12 s1").expect("f12 done"),
            b"XY"
        );
    }
}
