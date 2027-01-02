//! Zero-copy hardware capture, encode, decode, and GPU surface abstraction for Unbezel Stream.
//!
//! # Backends
//! - **macOS** (`mac`): Real `ScreenCaptureKit` (`SCStream`) continuous capture with dirty rects,
//!   `VideoToolbox` low-latency hardware HEVC/H.264 encoder (`VTCompressionSession`) and decoder
//!   (`VTDecompressionSession`), and zero-copy `CVPixelBuffer` / `IOSurface` surface handles.
//! - **Windows** (`win`): DXGI Desktop Duplication (`DirtyRects` + `MoveRects`), D3D11 GPU
//!   surface bridge, and Media Foundation hardware encoder/decoder MFTs.
//! - **iOS** (`ios`): `VideoToolbox` hardware H.264/HEVC/Main10/4:4:4 decoder, `CAMetalLayer`
//!   single-pass Hybrid + CAS + Zoom/Loupe/Cursor presenter with synchronous `detach_sync`,
//!   `AudioQueue` lock-free 48 kHz audio sink, and 120 Hz `ProMotion` `CADisplayLink` `VSync`.
//! - **Android** (`android`, `android_gles`, `android_audio`, `android_vsync`): NDK `AMediaCodec`
//!   hardware decoder, `ANativeWindow` + EGL/GLES3 single-pass Hybrid (`samplerExternalOES` +
//!   `R8UI` tile mask + CAS + Zoom/Loupe/Cursor + offscreen FBO/PBO readback), `AAudio` low-latency
//!   output sink, and `AChoreographer_postFrameCallback64` `VSync`.
//! - **Synthetic** (`synthetic`): Cross-platform zero-permission deterministic capture and codec
//!   for CI, unit tests, and hardware encoder validation.
//!
//! All `unsafe` FFI code is strictly confined to private `ffi` submodules; the entire public API
//! is 100% safe Rust.

#[cfg(any(test, target_os = "macos"))]
mod clock_domain;
pub(crate) mod dxgi_lease;
pub mod error;
pub(crate) mod mf_geometry;
pub(crate) mod mf_ltr;
pub mod mobile;
pub mod nalu;
pub mod present;
pub mod synthetic;
pub mod traits;
pub mod types;
pub mod win_present;

#[cfg(target_os = "macos")]
pub mod mac;

#[cfg(target_os = "windows")]
pub mod win;

#[cfg(target_os = "windows")]
pub mod win_av;

#[cfg(target_os = "windows")]
mod win_gpu_priority;

#[cfg(target_os = "windows")]
mod win_shared;

#[cfg(target_os = "ios")]
pub mod ios;

#[cfg(target_os = "android")]
pub mod android;

#[cfg(target_os = "android")]
pub mod android_audio;

#[cfg(target_os = "android")]
pub mod android_gles;

#[cfg(target_os = "android")]
pub mod android_vsync;

#[cfg(target_os = "android")]
pub use android::{
    AndroidMediaCodecDecoder, AndroidOesReadbackHook, AndroidSurface, AndroidSurfaceBacking,
};
#[cfg(target_os = "android")]
pub use android_audio::AndroidAudioRenderSink;
#[cfg(target_os = "android")]
pub use android_gles::AndroidGlesPresenter;
#[cfg(target_os = "android")]
pub use android_vsync::AndroidChoreographerVsync;
pub use dxgi_lease::with_capture_cancel_hook;
pub use error::{HwError, HwResult};
#[cfg(target_os = "ios")]
pub use ios::{
    IosAudioRenderSink, IosDisplayLinkVblank, IosMetalPresenter, IosSurface, IosVideoToolboxDecoder,
};
#[cfg(target_os = "macos")]
pub use mac::{MacDisplayLinkVblank, MacMetalSurfacePresenter, MacVideoLayerHost};
pub use mobile::{
    AUDIO_CHANNELS, AUDIO_MAX_QUEUED_SAMPLES, AUDIO_SAMPLE_RATE_HZ, AudioSpscRing,
    CursorUploadAction, CursorUploadCache, DirtyUploadPlan, HeadlessMobilePresenter,
    MobileGpuPresenter, MobileSurfacePresenter, PlatformVsyncTracker, VsyncClockBridge,
    plan_dirty_rect_upload,
};
pub use present::{NativeVideoSurfaceCapabilities, NativeVideoSurfaceHost};
pub use synthetic::{
    NullAudioRenderSink, SyntheticAudioCaptureSource, SyntheticCaptureSource,
    SyntheticCursorSource, SyntheticVideoDecoder, SyntheticVideoEncoder,
};
pub use traits::{
    AudioCaptureSource, AudioRenderSink, CursorCaptureSource, HardwareVideoDecoder,
    HardwareVideoEncoder, VideoCaptureSource,
};
pub use types::{
    AudioChunkMeta, BitDepth, BitstreamFormat, CaptureConfig, CapturedFrame, ChromaFormat,
    CpuFrameSurface, CursorCaptureConfig, CursorSnapshot, DecodeConfig, DecodedFrame, DirtyRect,
    EncodeConfig, EncodedSlice, FrameSurface, GpuComposeTiming, GpuPresentTiming,
    HardwareCapabilities, HardwareCursorOverlay, MobileNativeSurface, MoveRect,
    NativeSurfaceHandle, ParameterSets, PixelFormat, VIEWPORT_DEFAULT_MAGNIFIER_ZOOM,
    VIEWPORT_MAX_MAGNIFIER_ZOOM, VIEWPORT_MAX_ZOOM, VIEWPORT_MIN_MAGNIFIER_ZOOM, VIEWPORT_MIN_ZOOM,
    VideoCodec, ViewportProjection, ViewportTransform, VsyncSample, monotonic_now_us,
};
#[cfg(target_os = "windows")]
pub use win::{WinD3D11Surface, WinDxgiSurface};
pub use win_present::{HybridOverlayInput, WinCasUniforms, WinColorSpace, WinPresentLayout};
#[cfg(target_os = "windows")]
pub use win_present::{WinD3D11HybridCasComposer, WinVideoLayerHost};

/// Probes comprehensive hardware video codec, GPU hybrid presentation, low-latency audio, and
/// display refresh capabilities on the current OS (cached after first probe).
pub fn hardware_capabilities() -> HardwareCapabilities {
    #[cfg(target_os = "macos")]
    {
        HardwareCapabilities {
            backend_name: "macOS VideoToolbox + Metal",
            h264_decode: true,
            hevc_decode: true,
            hevc_main10_decode: true,
            hevc_444_decode: mac::has_hardware_hevc_444_decoder(),
            h264_encode: true,
            hevc_encode: true,
            hevc_444_encode: mac::has_hardware_hevc_444_encoder(),
            low_latency_audio: true,
            gpu_hybrid_cas: true,
            hardware_cursor_overlay: true,
            max_decode_width: 7680,
            max_decode_height: 4320,
            display_refresh_hz: mac::main_display_refresh_hz(),
        }
    }
    #[cfg(target_os = "windows")]
    {
        let h264_dec = win::has_hardware_video_decoder(VideoCodec::H264);
        let hevc_dec = win::has_hardware_video_decoder(VideoCodec::Hevc);
        let gpu_present = NativeVideoSurfaceHost::is_supported();
        HardwareCapabilities {
            backend_name: "Windows Media Foundation + D3D11",
            h264_decode: h264_dec,
            hevc_decode: hevc_dec,
            hevc_main10_decode: hevc_dec,
            hevc_444_decode: false,
            h264_encode: win::has_hardware_video_encoder(VideoCodec::H264),
            hevc_encode: win::has_hardware_video_encoder(VideoCodec::Hevc),
            hevc_444_encode: win::has_hardware_hevc_444_encoder(),
            low_latency_audio: true,
            gpu_hybrid_cas: gpu_present,
            hardware_cursor_overlay: gpu_present,
            max_decode_width: if h264_dec || hevc_dec { 7680 } else { 0 },
            max_decode_height: if h264_dec || hevc_dec { 4320 } else { 0 },
            display_refresh_hz: win::main_display_refresh_hz(),
        }
    }
    #[cfg(target_os = "ios")]
    {
        ios::probe_hardware_capabilities()
    }
    #[cfg(target_os = "android")]
    {
        android::probe_hardware_capabilities()
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "ios",
        target_os = "android"
    )))]
    {
        HardwareCapabilities {
            backend_name: "software / synthetic",
            h264_decode: false,
            hevc_decode: false,
            hevc_main10_decode: false,
            hevc_444_decode: false,
            h264_encode: false,
            hevc_encode: false,
            hevc_444_encode: false,
            low_latency_audio: false,
            gpu_hybrid_cas: false,
            hardware_cursor_overlay: false,
            max_decode_width: 0,
            max_decode_height: 0,
            display_refresh_hz: 60,
        }
    }
}

/// Probes whether a native hardware video decoder for `codec` is actually available on this host.
///
/// On Windows, queries Media Foundation (`MFTEnumEx`) once per codec. On iOS, queries
/// `VideoToolbox` (`VTIsHardwareDecodeSupported`). On Android, probes `libmediandk.so`
/// (`AMediaCodec_createDecoderByType` + component name classification).
pub fn has_hardware_video_decoder(codec: VideoCodec) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(codec, VideoCodec::Hevc | VideoCodec::H264)
    }
    #[cfg(target_os = "windows")]
    {
        win::has_hardware_video_decoder(codec)
    }
    #[cfg(target_os = "ios")]
    {
        ios::has_hardware_video_decoder(codec)
    }
    #[cfg(target_os = "android")]
    {
        android::has_hardware_video_decoder(codec)
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "ios",
        target_os = "android"
    )))]
    {
        let _ = codec;
        false
    }
}

/// Probes whether a native hardware video encoder for `codec` is available on this host.
///
/// Cached per codec after the first probe so capability advertisement stays zero-cost.
pub fn has_hardware_video_encoder(codec: VideoCodec) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(codec, VideoCodec::Hevc | VideoCodec::H264)
    }
    #[cfg(target_os = "windows")]
    {
        win::has_hardware_video_encoder(codec)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = codec;
        false
    }
}

/// Probes whether a native hardware HEVC 4:4:4 encoder is actually available on this host.
///
/// Cached after the first probe so capability negotiation stays zero-cost.
pub fn has_hardware_hevc_444_encoder() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::has_hardware_hevc_444_encoder()
    }
    #[cfg(target_os = "windows")]
    {
        win::has_hardware_hevc_444_encoder()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Probes whether a native hardware HEVC 4:4:4 decoder is actually available on this host.
///
/// Cached after the first probe so capability negotiation only advertises `Yuv444` when hardware
/// decoding is genuinely supported without falling back to software or failing mid-stream.
pub fn has_hardware_hevc_444_decoder() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::has_hardware_hevc_444_decoder()
    }
    #[cfg(target_os = "ios")]
    {
        ios::has_hardware_hevc_444_decoder()
    }
    #[cfg(target_os = "android")]
    {
        android::has_hardware_hevc_444_decoder()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        false
    }
}

/// Returns the host's primary display nominal refresh rate in Hz (default `60`, clamped `24..=240`).
pub fn local_display_refresh_hz() -> u32 {
    #[cfg(target_os = "macos")]
    {
        mac::main_display_refresh_hz()
    }
    #[cfg(target_os = "windows")]
    {
        win::main_display_refresh_hz()
    }
    #[cfg(target_os = "ios")]
    {
        ios::display_refresh_hz()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "ios")))]
    {
        60
    }
}

/// Creates the preferred native hardware video encoder for the current host OS.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(clippy::needless_pass_by_value)
)]
pub fn create_hardware_encoder(config: EncodeConfig) -> HwResult<Box<dyn HardwareVideoEncoder>> {
    create_hardware_encoder_with_ltr(config, false)
}

/// Creates the preferred native hardware video encoder for the current host OS, optionally
/// enabling hardware Long-Term Reference (`LTR`) up front so session creation does not have to
/// tear down and rebuild on frame 0.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(clippy::needless_pass_by_value)
)]
pub fn create_hardware_encoder_with_ltr(
    config: EncodeConfig,
    enable_ltr: bool,
) -> HwResult<Box<dyn HardwareVideoEncoder>> {
    #[cfg(target_os = "macos")]
    {
        let enc = if enable_ltr {
            mac::MacVideoToolboxEncoder::new_with_hardware_ltr(config)?
        } else {
            mac::MacVideoToolboxEncoder::new(config)?
        };
        Ok(Box::new(enc))
    }
    #[cfg(target_os = "windows")]
    {
        let _ = enable_ltr;
        Ok(Box::new(win::WinMfVideoEncoder::new(config)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (config, enable_ltr);
        Err(HwError::Unsupported(
            "no native hardware video encoder backend on this OS; use SyntheticVideoEncoder"
                .to_owned(),
        ))
    }
}

/// Creates the preferred native hardware video decoder for the current host OS.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "ios",
        target_os = "android"
    )),
    allow(clippy::needless_pass_by_value)
)]
pub fn create_hardware_decoder(config: DecodeConfig) -> HwResult<Box<dyn HardwareVideoDecoder>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(mac::MacVideoToolboxDecoder::new(config)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(win::WinMfVideoDecoder::new(config)?))
    }
    #[cfg(target_os = "ios")]
    {
        Ok(Box::new(ios::IosVideoToolboxDecoder::new(config)?))
    }
    #[cfg(target_os = "android")]
    {
        Ok(Box::new(android::AndroidMediaCodecDecoder::new(config)?))
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "ios",
        target_os = "android"
    )))]
    {
        let _ = config;
        Err(HwError::Unsupported(
            "no native hardware video decoder backend on this OS; use SyntheticVideoDecoder"
                .to_owned(),
        ))
    }
}

/// Creates the preferred native continuous screen capture source for the current host OS.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(clippy::needless_pass_by_value)
)]
pub fn create_hardware_capture(config: CaptureConfig) -> HwResult<Box<dyn VideoCaptureSource>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(mac::MacSckCaptureSource::new(config)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(win::WinDxgiCaptureSource::new(config)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = config;
        Err(HwError::Unsupported(
            "no native hardware capture backend on this OS; use SyntheticCaptureSource".to_owned(),
        ))
    }
}

/// Creates the preferred native OS hardware cursor capture source for the current host OS.
pub fn create_hardware_cursor_capture(
    config: CursorCaptureConfig,
) -> HwResult<Box<dyn CursorCaptureSource>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(mac::MacCursorCaptureSource::new(config)))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(win_av::WinCursorCaptureSource::new(config)))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = config;
        Err(HwError::Unsupported(
            "no native cursor capture backend on this OS; use SyntheticCursorSource".to_owned(),
        ))
    }
}

/// Creates a standalone native OS system-audio loopback capture source when audio is captured
/// separately from video (Windows WASAPI loopback). On macOS, synchronized system audio is
/// captured inside [`VideoCaptureSource::drain_audio_pcm`] via `ScreenCaptureKit`.
pub fn create_hardware_audio_capture() -> HwResult<Box<dyn AudioCaptureSource>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(win_av::WinWasapiLoopbackCapture::new()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(HwError::Unsupported(
            "standalone audio loopback capture is handled inside ScreenCaptureKit on macOS"
                .to_owned(),
        ))
    }
}

/// Creates the preferred native low-latency `48 kHz` stereo audio output sink for the current OS.
pub fn create_hardware_audio_renderer() -> HwResult<Box<dyn AudioRenderSink>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(mac::MacAudioRenderSink::new()))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(win_av::WinWasapiAudioRenderer::new()))
    }
    #[cfg(target_os = "ios")]
    {
        Ok(Box::new(ios::IosAudioRenderSink::new()))
    }
    #[cfg(target_os = "android")]
    {
        Ok(Box::new(android_audio::AndroidAudioRenderSink::new()))
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "ios",
        target_os = "android"
    )))]
    {
        Err(HwError::Unsupported(
            "no native audio renderer on this OS; use NullAudioRenderSink".to_owned(),
        ))
    }
}

/// Name, scheduling mode and priority class of the GPU capturing this screen, for diagnostics.
/// `None` while nothing is captured, and on platforms without GPU priority classes.
#[must_use]
pub fn capture_gpu_summary() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        win_gpu_priority::summary()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}
