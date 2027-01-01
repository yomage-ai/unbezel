//! Zero-copy hardware capture, encode, decode, and GPU surface abstraction for Unbezel Stream.
//!
//! # Backends
//! - **macOS** (`mac`): Real `ScreenCaptureKit` (`SCStream`) continuous capture with dirty rects,
//!   `VideoToolbox` low-latency hardware HEVC/H.264 encoder (`VTCompressionSession`) and decoder
//!   (`VTDecompressionSession`), and zero-copy `CVPixelBuffer` / `IOSurface` surface handles.
//! - **Windows** (`win`): DXGI Desktop Duplication (`DirtyRects` + `MoveRects`), D3D11 GPU
//!   surface bridge, and Media Foundation hardware encoder/decoder MFTs.
//! - **Synthetic** (`synthetic`): Cross-platform zero-permission deterministic capture and codec
//!   for CI, unit tests, and hardware encoder validation.
//!
//! All `unsafe` FFI code is strictly confined to private `ffi` submodules inside `mac` and `win`;
//! the entire public API is 100% safe Rust.

#[cfg(any(test, target_os = "macos"))]
mod clock_domain;
pub mod error;
pub(crate) mod mf_geometry;
pub(crate) mod mf_ltr;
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

pub use error::{HwError, HwResult};
#[cfg(target_os = "macos")]
pub use mac::{MacDisplayLinkVblank, MacMetalSurfacePresenter, MacVideoLayerHost};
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
    EncodeConfig, EncodedSlice, FrameSurface, GpuComposeTiming, GpuPresentTiming, MoveRect,
    NativeSurfaceHandle, ParameterSets, PixelFormat, VideoCodec, monotonic_now_us,
};
#[cfg(target_os = "windows")]
pub use win::{WinD3D11Surface, WinDxgiSurface};
pub use win_present::{HybridOverlayInput, WinCasUniforms, WinColorSpace, WinPresentLayout};
#[cfg(target_os = "windows")]
pub use win_present::{WinD3D11HybridCasComposer, WinVideoLayerHost};

/// Probes whether a native hardware video decoder for `codec` is actually available on this host.
///
/// On Windows, queries Media Foundation (`MFTEnumEx`) once per codec and caches the result so
/// systems without optional codec extensions (e.g. Microsoft HEVC Video Extensions) never
/// advertise an unsupported decoder during USP negotiation.
pub fn has_hardware_video_decoder(codec: VideoCodec) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(codec, VideoCodec::Hevc | VideoCodec::H264)
    }
    #[cfg(target_os = "windows")]
    {
        win::has_hardware_video_decoder(codec)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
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
    #[cfg(not(target_os = "macos"))]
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
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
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
    not(any(target_os = "macos", target_os = "windows")),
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
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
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
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err(HwError::Unsupported(
            "no native audio renderer on this OS; use NullAudioRenderSink".to_owned(),
        ))
    }
}
