//! Windows hardware capture (DXGI Desktop Duplication with `DirtyRects` + `MoveRects`),
//! D3D11 GPU surface bridge, and Media Foundation low-latency hardware encoder/decoder backend.
//!
//! All `unsafe` COM/DXGI/D3D11/Media Foundation calls are strictly isolated inside the private
//! `ffi` submodule; the public API is 100% safe Rust.

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::error::{HwError, HwResult};
use crate::nalu::parse_annex_b_to_avcc;
use crate::traits::{HardwareVideoDecoder, HardwareVideoEncoder, VideoCaptureSource};
use crate::types::{
    BitstreamFormat, CaptureConfig, CapturedFrame, CpuFrameSurface, DecodeConfig, DecodedFrame,
    EncodeConfig, EncodedSlice, FrameSurface, NativeSurfaceHandle, PixelFormat, VideoCodec,
    monotonic_now_us,
};

#[allow(unsafe_code)]
mod ffi {
    use std::mem::{ManuallyDrop, size_of};
    use std::ptr;
    use std::slice;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use windows::Win32::Foundation::{HMODULE, RECT};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        DXGI_OUTDUPL_MOVE_RECT, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    };
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncVideoForceKeyFrame,
        CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer,
        IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
        MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
        MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
        MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
        MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateDXGIDeviceManager,
        MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
        MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER,
        MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
        MFVideoFormat_ARGB32, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
        MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    };
    use windows::Win32::System::Com::{
        COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows_core::{GUID, Interface};

    use crate::error::{HwError, HwResult};
    use crate::types::{DirtyRect, MoveRect, PixelFormat, VideoCodec};

    fn map_win_err(ctx: &str, err: &windows_core::Error) -> HwError {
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

    fn ensure_thread_com_initialized() {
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

    fn create_d3d11_device() -> HwResult<(ID3D11Device, ID3D11DeviceContext, u64)> {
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

    pub(super) struct D3d11SurfaceInner {
        texture: ID3D11Texture2D,
        context: Arc<Mutex<ID3D11DeviceContext>>,
        device: ID3D11Device,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        adapter_luid: u64,
    }

    // SAFETY: D3D11 devices and immutable textures are free-threaded; all operations on the single
    // shared immediate `ID3D11DeviceContext` are serialized through `Arc<Mutex<ID3D11DeviceContext>>`.
    unsafe impl Send for D3d11SurfaceInner {}
    // SAFETY: Same invariant — immediate context operations across capture & surfaces share one mutex.
    unsafe impl Sync for D3d11SurfaceInner {}

    impl D3d11SurfaceInner {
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

        pub(super) fn texture(&self) -> &ID3D11Texture2D {
            &self.texture
        }

        pub(super) fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
            let needed = PixelFormat::bgra_byte_len(self.width, self.height)?;
            if dst.len() < needed {
                return Err(HwError::InvalidInput(format!(
                    "destination buffer too small: need {needed}, got {}",
                    dst.len()
                )));
            }

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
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
            // SAFETY: Valid descriptor and output pointer on live D3D11 device.
            unsafe {
                self.device
                    .CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))
            }
            .map_err(|e| map_win_err("CreateTexture2D staging failed", &e))?;
            let staging = staging
                .ok_or_else(|| HwError::Surface("staging texture creation returned null".into()))?;

            let ctx = self
                .context
                .lock()
                .map_err(|_| HwError::Surface("D3D11 context mutex poisoned".to_owned()))?;
            // SAFETY: Both textures are created on `self.device` with matching dimensions/format.
            unsafe { ctx.CopyResource(&staging, &self.texture) };

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `staging` has `D3D11_USAGE_STAGING` + `D3D11_CPU_ACCESS_READ`.
            unsafe { ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) }
                .map_err(|e| map_win_err("ID3D11DeviceContext::Map failed", &e))?;

            let row_bytes = (self.width as usize) * 4;
            let src_pitch = mapped.RowPitch as usize;
            let copy_res = if mapped.pData.is_null() || src_pitch < row_bytes {
                Err(HwError::Surface(
                    "mapped D3D11 staging texture returned invalid pointer or pitch".to_owned(),
                ))
            } else {
                for y in 0..(self.height as usize) {
                    // SAFETY: `mapped.pData` is valid for `height * src_pitch` readable bytes until `Unmap`.
                    let src_row = unsafe {
                        slice::from_raw_parts(
                            mapped.pData.cast::<u8>().add(y * src_pitch),
                            row_bytes,
                        )
                    };
                    let dst_off = y * row_bytes;
                    dst[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
                }
                Ok(())
            };

            // SAFETY: Always unmap paired with `Map`.
            unsafe { ctx.Unmap(&staging, 0) };
            copy_res
        }
    }

    pub(super) struct DxgiCaptureInner {
        // Drop order: duplication -> context -> device (children before parent device).
        duplication: IDXGIOutputDuplication,
        context: Arc<Mutex<ID3D11DeviceContext>>,
        device: ID3D11Device,
        adapter_luid: u64,
        dirty_buf: Vec<RECT>,
        move_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    }

    // SAFETY: Unique ownership (`&mut self`); shared immediate context is mutex-guarded via `Arc<Mutex<_>>`.
    unsafe impl Send for DxgiCaptureInner {}

    pub(super) struct DxgiCapturedRaw {
        pub(super) surface: D3d11SurfaceInner,
        pub(super) dirty_rects: Vec<DirtyRect>,
        pub(super) move_rects: Vec<MoveRect>,
        pub(super) is_idle: bool,
    }

    impl DxgiCaptureInner {
        pub(super) fn start(display_index: u32) -> HwResult<Self> {
            ensure_thread_com_initialized();
            let (device, context, adapter_luid) = create_d3d11_device()?;

            let dxgi_dev: IDXGIDevice = device
                .cast()
                .map_err(|e| map_win_err("ID3D11Device -> IDXGIDevice failed", &e))?;
            // SAFETY: Valid COM pointer.
            let adapter = unsafe { dxgi_dev.GetAdapter() }
                .map_err(|e| map_win_err("IDXGIDevice::GetAdapter failed", &e))?;
            // SAFETY: Enumerating output by index on valid adapter.
            let output = unsafe { adapter.EnumOutputs(display_index) }
                .map_err(|e| map_win_err("IDXGIAdapter::EnumOutputs failed", &e))?;
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| map_win_err("IDXGIOutput -> IDXGIOutput1 failed", &e))?;
            // SAFETY: `device` belongs to `adapter` that owns `output1`.
            let duplication = unsafe { output1.DuplicateOutput(&device) }
                .map_err(|e| map_win_err("IDXGIOutput1::DuplicateOutput failed", &e))?;

            Ok(Self {
                duplication,
                context: Arc::new(Mutex::new(context)),
                device,
                adapter_luid,
                dirty_buf: Vec::with_capacity(64),
                move_buf: Vec::with_capacity(32),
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
            }

            (dirty_rects, move_rects)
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

            // Copy desktop frame into an owned GPU texture so `ReleaseFrame()` can run immediately.
            let copy_desc = D3D11_TEXTURE2D_DESC {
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
                MiscFlags: 0,
            };
            let mut owned_tex: Option<ID3D11Texture2D> = None;
            // SAFETY: Valid texture descriptor on `self.device`.
            unsafe {
                self.device
                    .CreateTexture2D(&raw const copy_desc, None, Some(&raw mut owned_tex))
            }
            .map_err(|e| map_win_err("CreateTexture2D GPU copy failed", &e))?;
            let owned_tex = owned_tex
                .ok_or_else(|| HwError::Surface("CreateTexture2D returned null texture".into()))?;
            {
                let ctx = self
                    .context
                    .lock()
                    .map_err(|_| HwError::Surface("D3D11 context mutex poisoned".to_owned()))?;
                // SAFETY: Both textures live on `self.device` with identical dimensions/format;
                // immediate context access is serialized with all `D3d11SurfaceInner` readbacks.
                unsafe { ctx.CopyResource(&owned_tex, &desktop_tex) };
            }

            let is_idle =
                info.AccumulatedFrames == 0 && dirty_rects.is_empty() && move_rects.is_empty();

            Ok(DxgiCapturedRaw {
                surface: D3d11SurfaceInner {
                    texture: owned_tex,
                    context: Arc::clone(&self.context),
                    device: self.device.clone(),
                    width: src_desc.Width,
                    height: src_desc.Height,
                    pixel_format: PixelFormat::Bgra8,
                    adapter_luid: self.adapter_luid,
                },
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
        // BT.709 limited-range integer matrix (matches Apple VideoToolbox NV12).
        for row in 0..h {
            let src_row = &bgra[row * w * 4..(row + 1) * w * 4];
            let y_row = &mut y_plane[row * w..(row + 1) * w];
            for (y_out, px) in y_row.iter_mut().zip(src_row.as_chunks::<4>().0) {
                let b = i32::from(px[0]);
                let g = i32::from(px[1]);
                let r = i32::from(px[2]);
                let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                *y_out = y.clamp(16, 235) as u8;
            }
        }
        for row2 in 0..(h / 2) {
            let r0 = &bgra[(row2 * 2) * w * 4..(row2 * 2 + 1) * w * 4];
            let r1 = &bgra[(row2 * 2 + 1) * w * 4..(row2 * 2 + 2) * w * 4];
            let uv_row = &mut uv_plane[row2 * w..(row2 + 1) * w];
            for col2 in 0..(w / 2) {
                let p0 = (col2 * 2) * 4;
                let p1 = p0 + 4;
                let b = (i32::from(r0[p0])
                    + i32::from(r0[p1])
                    + i32::from(r1[p0])
                    + i32::from(r1[p1])
                    + 2)
                    >> 2;
                let g = (i32::from(r0[p0 + 1])
                    + i32::from(r0[p1 + 1])
                    + i32::from(r1[p0 + 1])
                    + i32::from(r1[p1 + 1])
                    + 2)
                    >> 2;
                let r = (i32::from(r0[p0 + 2])
                    + i32::from(r0[p1 + 2])
                    + i32::from(r1[p0 + 2])
                    + i32::from(r1[p1 + 2])
                    + 2)
                    >> 2;
                let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                uv_row[col2 * 2] = u.clamp(16, 240) as u8;
                uv_row[col2 * 2 + 1] = v.clamp(16, 240) as u8;
            }
        }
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

    fn nv12_to_bgra(nv12: &[u8], width: u32, height: u32) -> HwResult<Vec<u8>> {
        let width_px = width as usize;
        let height_px = height as usize;
        let y_len = width_px
            .checked_mul(height_px)
            .ok_or_else(|| HwError::Surface("NV12 plane dimensions overflow".to_owned()))?;
        let uv_h = height_px.div_ceil(2);
        let uv_stride = width_px.div_ceil(2) * 2;
        let needed = y_len
            .checked_add(uv_h * uv_stride)
            .ok_or_else(|| HwError::Surface("NV12 buffer length overflow".to_owned()))?;
        if nv12.len() < needed {
            return Err(HwError::Surface(format!(
                "decoded NV12 buffer too short: need {needed}, got {}",
                nv12.len()
            )));
        }

        let bgra_len = PixelFormat::bgra_byte_len(width, height)?;
        let mut bgra = vec![0u8; bgra_len];
        let y_plane = &nv12[..y_len];
        let uv_plane = &nv12[y_len..];

        // BT.709 video-range Q10 fixed-point NV12 -> BGRA8 conversion.
        for row in 0..height_px {
            let y_row = &y_plane[row * width_px..(row + 1) * width_px];
            let uv_row = &uv_plane[(row >> 1) * uv_stride..];
            let out_row = &mut bgra[row * width_px * 4..(row + 1) * width_px * 4];
            for col in 0..width_px {
                let cx = col >> 1;
                let luma = i32::from(y_row[col]) - 16;
                let cb = i32::from(uv_row[cx * 2]) - 128;
                let cr = i32::from(uv_row[cx * 2 + 1]) - 128;
                let y_scaled = 1192 * luma + 512;
                let red = (y_scaled + 1836 * cr) >> 10;
                let green = (y_scaled - 218 * cb - 546 * cr) >> 10;
                let blue = (y_scaled + 2163 * cb) >> 10;
                out_row[col * 4] = clamp_u8(blue);
                out_row[col * 4 + 1] = clamp_u8(green);
                out_row[col * 4 + 2] = clamp_u8(red);
                out_row[col * 4 + 3] = 255;
            }
        }
        Ok(bgra)
    }

    pub(super) struct MfEncoderInner {
        // Drop order: release event generator, MFT, DXGI device manager, and D3D11 device BEFORE `MFShutdown()`.
        async_gen: Option<IMFMediaEventGenerator>,
        mft: IMFTransform,
        _dxgi_mgr: IMFDXGIDeviceManager,
        _device: ID3D11Device,
        _mf: MfSessionGuard,
        width: u32,
        height: u32,
        fps: u32,
        frame_index: u64,
        input_is_nv12: bool,
        pending_need_input: u32,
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

        pub(super) fn create(
            codec: VideoCodec,
            width: u32,
            height: u32,
            fps: u32,
            bitrate_bps: u32,
            low_latency: bool,
        ) -> HwResult<Self> {
            ensure_thread_com_initialized();
            let mf = MfSessionGuard::startup()?;
            let (device, _ctx, _luid) = create_d3d11_device()?;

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
            let _ = unsafe {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize)
            };

            if low_latency {
                // SAFETY: Setting `MF_LOW_LATENCY` and `CODECAPI_AVLowLatencyMode` on the MFT.
                if let Ok(attrs) = unsafe { mft.GetAttributes() } {
                    let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
                }
                if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                    let val = VARIANT::from(true);
                    let _ =
                        unsafe { codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &raw const val) };
                    let br_val = VARIANT::from(bitrate_bps);
                    let _ = unsafe {
                        codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &raw const br_val)
                    };
                }
            }

            let input_is_nv12 =
                Self::configure_mft_types(&mft, codec, width, height, fps, bitrate_bps)?;

            // SAFETY: Notifying MFT that streaming is starting.
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            Ok(Self {
                async_gen,
                mft,
                _dxgi_mgr: dxgi_mgr,
                _device: device,
                _mf: mf,
                width,
                height,
                fps,
                frame_index: 0,
                input_is_nv12,
                pending_need_input: 0,
                bgra_scratch: Vec::new(),
                nv12_scratch: Vec::new(),
            })
        }

        pub(super) fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
            if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                let val = VARIANT::from(bitrate_bps);
                // SAFETY: Sets runtime average bitrate through standard `ICodecAPI`.
                if unsafe { codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &raw const val) }
                    .is_ok()
                {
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

        pub(super) fn request_keyframe(&mut self) {
            if let Ok(codec_api) = self.mft.cast::<ICodecAPI>() {
                let val = VARIANT::from(1u32);
                // SAFETY: Requests an immediate IDR frame via `CODECAPI_AVEncVideoForceKeyFrame`.
                let _ = unsafe {
                    codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &raw const val)
                };
            }
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn encode_texture_or_bgra(
            &mut self,
            d3d_surface: Option<&D3d11SurfaceInner>,
            bgra: Option<&[u8]>,
        ) -> HwResult<Option<(Vec<u8>, u64)>> {
            let start = Instant::now();
            // SAFETY: Creating MF sample and attaching either zero-copy DXGI surface or memory buffer.
            let sample: IMFSample = unsafe { MFCreateSample() }
                .map_err(|e| map_win_err("MFCreateSample failed", &e))?;

            let buf: IMFMediaBuffer = if !self.input_is_nv12
                && let Some(surf) = d3d_surface
            {
                // SAFETY: Wraps the live BGRA D3D11 texture directly when MFT expects ARGB32.
                unsafe {
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, surf.texture(), 0, false)
                }
                .map_err(|e| map_win_err("MFCreateDXGISurfaceBuffer failed", &e))?
            } else {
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

                let len_u32 = u32::try_from(upload_bytes.len()).map_err(|_| {
                    HwError::InvalidInput("frame exceeds u32::MAX bytes".to_owned())
                })?;
                // SAFETY: Allocates MF memory buffer, locks it, copies pixels, and unlocks.
                let mem = unsafe { MFCreateMemoryBuffer(len_u32) }
                    .map_err(|e| map_win_err("MFCreateMemoryBuffer failed", &e))?;
                let mut ptr_out: *mut u8 = ptr::null_mut();
                unsafe { mem.Lock(&raw mut ptr_out, None, None) }
                    .map_err(|e| map_win_err("IMFMediaBuffer::Lock failed", &e))?;
                if !ptr_out.is_null() {
                    // SAFETY: Buffer was allocated for `len_u32` bytes.
                    unsafe {
                        ptr::copy_nonoverlapping(
                            upload_bytes.as_ptr(),
                            ptr_out,
                            upload_bytes.len(),
                        );
                    }
                }
                unsafe {
                    let _ = mem.Unlock();
                    mem.SetCurrentLength(len_u32)
                        .map_err(|e| map_win_err("SetCurrentLength failed", &e))?;
                }
                mem
            };

            let frame_dur_100ns = 10_000_000i64 / i64::from(self.fps.max(1));
            let pts_100ns = self
                .frame_index
                .cast_signed()
                .saturating_mul(frame_dur_100ns);
            self.frame_index = self.frame_index.saturating_add(1);

            // For async hardware MFTs (NVIDIA NVENC / AMD AMF / Intel QSV), wait for an
            // `METransformNeedInput` token before calling `ProcessInput`.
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

            // SAFETY: Adding buffer and timing metadata to MF sample and feeding MFT.
            unsafe {
                sample
                    .AddBuffer(&buf)
                    .map_err(|e| map_win_err("IMFSample::AddBuffer failed", &e))?;
                sample
                    .SetSampleTime(pts_100ns)
                    .map_err(|e| map_win_err("IMFSample::SetSampleTime failed", &e))?;
                sample
                    .SetSampleDuration(frame_dur_100ns)
                    .map_err(|e| map_win_err("IMFSample::SetSampleDuration failed", &e))?;
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| map_win_err("IMFTransform::ProcessInput failed", &e))?;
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

            let _ = (self.width, self.height);
            let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            Ok(Some((bytes, elapsed_us)))
        }

        pub(super) fn flush(&mut self) {
            self.pending_need_input = 0;
            // SAFETY: Standard MFT flush command.
            let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        }
    }

    pub(super) struct MfDecodedRaw {
        pub(super) bgra: Vec<u8>,
        pub(super) width: u32,
        pub(super) height: u32,
        pub(super) decode_latency_us: u64,
    }

    pub(super) struct MfDecoderInner {
        // Drop order: release MFT, DXGI device manager, and D3D11 device BEFORE `MFShutdown()`.
        mft: IMFTransform,
        _dxgi_mgr: IMFDXGIDeviceManager,
        _device: ID3D11Device,
        _mf: MfSessionGuard,
        width: u32,
        height: u32,
        output_is_nv12: bool,
    }

    // SAFETY: Unique ownership; all mutating methods require `&mut self`.
    unsafe impl Send for MfDecoderInner {}

    impl MfDecoderInner {
        fn select_output_type(mft: &IMFTransform) -> HwResult<bool> {
            // Prefer ARGB32 (packed BGRA8) when natively offered; fall back to NV12 with
            // explicit BT.709 software conversion on CPU readback.
            for (preferred_guid, is_nv12) in
                [(MFVideoFormat_ARGB32, false), (MFVideoFormat_NV12, true)]
            {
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
                        return Ok(is_nv12);
                    }
                    idx = idx.saturating_add(1);
                }
            }
            Err(HwError::Codec(
                "Windows MF hardware decoder offered neither ARGB32 nor NV12 output".to_owned(),
            ))
        }

        pub(super) fn create(
            codec: VideoCodec,
            width: u32,
            height: u32,
            low_latency: bool,
        ) -> HwResult<Self> {
            ensure_thread_com_initialized();
            let mf = MfSessionGuard::startup()?;
            let (device, _ctx, _luid) = create_d3d11_device()?;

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

            // SAFETY: Associating DXGI device manager and enabling low-latency decode.
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_mgr.as_raw() as usize);
                if low_latency && let Ok(attrs) = mft.GetAttributes() {
                    let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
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

            let output_is_nv12 = Self::select_output_type(&mft)?;

            // SAFETY: Notifying decoder MFT that streaming has started.
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            Ok(Self {
                mft,
                _dxgi_mgr: dxgi_mgr,
                _device: device,
                _mf: mf,
                width,
                height,
                output_is_nv12,
            })
        }

        pub(super) fn decode_annex_b(
            &mut self,
            payload: &[u8],
            pts_us: u64,
        ) -> HwResult<Option<MfDecodedRaw>> {
            let start = Instant::now();
            let len_u32 = u32::try_from(payload.len())
                .map_err(|_| HwError::InvalidInput("slice exceeds u32::MAX bytes".to_owned()))?;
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
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output_is_nv12 = Self::select_output_type(&self.mft)?;
                    return Ok(None);
                }
                Err(e) => return Err(map_win_err("decoder ProcessOutput failed", &e)),
            }

            let Some(sample) = out_sample else {
                return Ok(None);
            };
            // SAFETY: Extracting decoded frame bytes.
            let contiguous = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| map_win_err("decoder ConvertToContiguousBuffer failed", &e))?;
            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { contiguous.Lock(&raw mut data_ptr, None, Some(&raw mut cur_len)) }
                .map_err(|e| map_win_err("decoder buffer Lock failed", &e))?;
            let raw = if !data_ptr.is_null() && cur_len > 0 {
                // SAFETY: Valid readable byte range until `Unlock`.
                unsafe { slice::from_raw_parts(data_ptr, cur_len as usize) }.to_vec()
            } else {
                Vec::new()
            };
            // SAFETY: Paired unlock.
            let _ = unsafe { contiguous.Unlock() };

            let bgra = if self.output_is_nv12 {
                nv12_to_bgra(&raw, self.width, self.height)?
            } else {
                let bgra_len = PixelFormat::bgra_byte_len(self.width, self.height)?;
                if raw.len() < bgra_len {
                    return Err(HwError::Surface(format!(
                        "decoded ARGB32 buffer too short: need {bgra_len}, got {}",
                        raw.len()
                    )));
                }
                raw[..bgra_len].to_vec()
            };

            let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
            Ok(Some(MfDecodedRaw {
                bgra,
                width: self.width,
                height: self.height,
                decode_latency_us: elapsed_us,
            }))
        }

        pub(super) fn flush(&mut self) {
            // SAFETY: Standard MFT flush command.
            let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        }
    }
}

/// Zero-copy Windows D3D11 / DXGI GPU surface implementing [`FrameSurface`].
pub struct WinDxgiSurface {
    inner: ffi::D3d11SurfaceInner,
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
            shared_handle: 0,
        }
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
        self.inner.read_bgra_into(dst)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Windows DXGI Desktop Duplication capture source delivering GPU textures + `DirtyRects` + `MoveRects`.
pub struct WinDxgiCaptureSource {
    config: CaptureConfig,
    inner: Option<ffi::DxgiCaptureInner>,
    next_frame_id: u64,
}

impl fmt::Debug for WinDxgiCaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinDxgiCaptureSource")
            .field("config", &self.config)
            .field("running", &self.inner.is_some())
            .field("next_frame_id", &self.next_frame_id)
            .finish()
    }
}

impl WinDxgiCaptureSource {
    /// Creates a new DXGI Desktop Duplication source (call [`VideoCaptureSource::start`] to attach).
    pub fn new(config: CaptureConfig) -> HwResult<Self> {
        config.validate()?;
        Ok(Self {
            config,
            inner: None,
            next_frame_id: 0,
        })
    }
}

impl VideoCaptureSource for WinDxgiCaptureSource {
    fn start(&mut self) -> HwResult<()> {
        if self.inner.is_some() {
            return Ok(());
        }
        let inner = ffi::DxgiCaptureInner::start(self.config.display_index)?;
        self.inner = Some(inner);
        self.next_frame_id = 0;
        Ok(())
    }

    fn stop(&mut self) -> HwResult<()> {
        self.inner.take();
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
        let Some(inner) = self.inner.as_mut() else {
            return Err(HwError::Capture(
                "WinDxgiCaptureSource is not started".to_owned(),
            ));
        };
        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let raw = inner.next_frame(timeout_ms)?;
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
        self.inner.is_some()
    }
}

/// Windows Media Foundation + D3D11 low-latency hardware video encoder.
pub struct WinMfVideoEncoder {
    config: EncodeConfig,
    inner: ffi::MfEncoderInner,
    force_next_keyframe: bool,
    scratch_bgra: Vec<u8>,
}

impl fmt::Debug for WinMfVideoEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinMfVideoEncoder")
            .field("config", &self.config)
            .field("force_next_keyframe", &self.force_next_keyframe)
            .finish_non_exhaustive()
    }
}

impl WinMfVideoEncoder {
    /// Creates a new Windows Media Foundation hardware MFT encoder.
    pub fn new(config: EncodeConfig) -> HwResult<Self> {
        config.validate()?;
        let inner = ffi::MfEncoderInner::create(
            config.codec,
            config.width,
            config.height,
            config.fps,
            config.bitrate_bps,
            config.low_latency,
        )?;
        Ok(Self {
            config,
            inner,
            force_next_keyframe: true,
            scratch_bgra: Vec::new(),
        })
    }
}

impl HardwareVideoEncoder for WinMfVideoEncoder {
    fn config(&self) -> &EncodeConfig {
        &self.config
    }

    fn is_hardware_accelerated(&self) -> bool {
        true
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()> {
        if bitrate_bps < 100_000 {
            return Err(HwError::InvalidConfig(format!(
                "bitrate_bps must be >= 100_000, got {bitrate_bps}"
            )));
        }
        self.inner.set_bitrate(bitrate_bps)?;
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

        if self.force_next_keyframe {
            self.inner.request_keyframe();
        }

        let encoded =
            if let Some(dxgi_surf) = frame.surface.as_any().downcast_ref::<WinDxgiSurface>() {
                self.inner
                    .encode_texture_or_bgra(Some(&dxgi_surf.inner), None)?
            } else {
                let needed = PixelFormat::bgra_byte_len(frame.width, frame.height)?;
                if self.scratch_bgra.len() != needed {
                    self.scratch_bgra.resize(needed, 0);
                }
                frame.surface.read_bgra_into(&mut self.scratch_bgra)?;
                self.inner
                    .encode_texture_or_bgra(None, Some(&self.scratch_bgra))?
            };

        let Some((payload, encode_latency_us)) = encoded else {
            return Ok(Vec::new());
        };

        let (is_keyframe, parameter_sets) = if self.config.codec != VideoCodec::Av1
            && let Ok(parsed) = parse_annex_b_to_avcc(self.config.codec, &payload)
        {
            (parsed.is_keyframe, parsed.parameter_sets)
        } else {
            (self.force_next_keyframe, None)
        };
        self.force_next_keyframe = false;

        Ok(vec![EncodedSlice {
            frame_id: frame.frame_id,
            slice_id: 0,
            slice_count: 1,
            codec: self.config.codec,
            format: BitstreamFormat::AnnexB,
            is_keyframe,
            is_ltr: is_keyframe,
            capture_ts_us: frame.capture_ts_us,
            encode_done_ts_us: monotonic_now_us(),
            encode_latency_us,
            payload,
            parameter_sets,
        }])
    }

    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>> {
        self.inner.flush();
        Ok(Vec::new())
    }
}

/// Windows Media Foundation + D3D11 low-latency hardware video decoder.
pub struct WinMfVideoDecoder {
    config: DecodeConfig,
    inner: ffi::MfDecoderInner,
}

impl fmt::Debug for WinMfVideoDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinMfVideoDecoder")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl WinMfVideoDecoder {
    /// Creates a new Windows Media Foundation hardware decoder MFT.
    pub fn new(config: DecodeConfig) -> HwResult<Self> {
        config.validate()?;
        let inner = ffi::MfDecoderInner::create(
            config.codec,
            config.width,
            config.height,
            config.low_latency,
        )?;
        Ok(Self { config, inner })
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

        let Some(decoded) = self
            .inner
            .decode_annex_b(&slice.payload, slice.capture_ts_us)?
        else {
            return Ok(None);
        };

        let surface = Arc::new(CpuFrameSurface::from_bgra(
            decoded.width,
            decoded.height,
            decoded.bgra,
        )?);
        Ok(Some(DecodedFrame {
            frame_id: slice.frame_id,
            capture_ts_us: slice.capture_ts_us,
            decode_done_ts_us: monotonic_now_us(),
            decode_latency_us: decoded.decode_latency_us,
            width: decoded.width,
            height: decoded.height,
            pixel_format: PixelFormat::Bgra8,
            surface,
        }))
    }

    fn flush(&mut self) -> HwResult<Vec<DecodedFrame>> {
        self.inner.flush();
        Ok(Vec::new())
    }
}
