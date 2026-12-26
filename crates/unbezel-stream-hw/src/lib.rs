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

pub mod error;
pub mod nalu;
pub mod synthetic;
pub mod traits;
pub mod types;

#[cfg(target_os = "macos")]
pub mod mac;

#[cfg(target_os = "windows")]
pub mod win;

pub use error::{HwError, HwResult};
#[cfg(target_os = "macos")]
pub use mac::MacMetalSurfacePresenter;
pub use synthetic::{SyntheticCaptureSource, SyntheticVideoDecoder, SyntheticVideoEncoder};
pub use traits::{HardwareVideoDecoder, HardwareVideoEncoder, VideoCaptureSource};
pub use types::{
    BitDepth, BitstreamFormat, CaptureConfig, CapturedFrame, ChromaFormat, CpuFrameSurface,
    DecodeConfig, DecodedFrame, DirtyRect, EncodeConfig, EncodedSlice, FrameSurface,
    GpuComposeTiming, GpuPresentTiming, MoveRect, NativeSurfaceHandle, ParameterSets, PixelFormat,
    VideoCodec, monotonic_now_us,
};

/// Creates the preferred native hardware video encoder for the current host OS.
pub fn create_hardware_encoder(config: EncodeConfig) -> HwResult<Box<dyn HardwareVideoEncoder>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(mac::MacVideoToolboxEncoder::new(config)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(win::WinMfVideoEncoder::new(config)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = config;
        Err(HwError::Unsupported(
            "no native hardware video encoder backend on this OS; use SyntheticVideoEncoder"
                .to_owned(),
        ))
    }
}

/// Creates the preferred native hardware video decoder for the current host OS.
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
