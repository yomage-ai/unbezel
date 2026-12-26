use std::any::Any;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use crate::error::{HwError, HwResult};

/// Monotonic microsecond clock anchored to process start of streaming telemetry.
pub fn monotonic_now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let origin = EPOCH.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Hardware video codec identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// H.265 / HEVC (preferred on Apple Silicon & modern GPUs).
    Hevc,
    /// H.264 / AVC (universal fallback).
    H264,
    /// AV1 (supported on newer hardware decoders/encoders).
    Av1,
}

impl VideoCodec {
    /// Short human-readable codec name for logs and benchmarks.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hevc => "HEVC",
            Self::H264 => "H.264",
            Self::Av1 => "AV1",
        }
    }
}

/// Surface pixel layout for capture, encoder input, and decoder output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 8-bit 4:4:4 packed BGRA (`[B, G, R, A]`, 4 bytes/pixel).
    Bgra8,
    /// 8-bit 4:2:0 bi-planar Y + interleaved UV (`VideoToolbox` `420v`, DXGI `NV12`).
    Nv12,
    /// 10-bit 4:2:0 bi-planar MSB-aligned Y + interleaved UV (`VideoToolbox` `x420`, DXGI `P010`).
    P010,
}

impl PixelFormat {
    /// Returns the expected packed BGRA8 buffer byte length for `width x height`,
    /// checking for arithmetic overflow.
    pub fn bgra_byte_len(width: u32, height: u32) -> HwResult<usize> {
        let pixels = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .ok_or_else(|| HwError::InvalidConfig("frame dimensions overflow usize".to_owned()))?;
        pixels
            .checked_mul(4)
            .ok_or_else(|| HwError::InvalidConfig("BGRA buffer size overflows usize".to_owned()))
    }
}

/// Wire framing convention of an [`EncodedSlice`] payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitstreamFormat {
    /// Start-code delimited NAL units (`0x00 0x00 0x00 0x01`).
    AnnexB,
    /// Length-prefixed NAL units (AVCC/HVCC 4-byte big-endian length prefix).
    Avcc,
}

/// Axis-aligned dirty rectangle in surface pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DirtyRect {
    /// Creates a new dirty rectangle.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns `true` when the rectangle covers zero pixels.
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Pixel area covered by the rectangle.
    pub const fn area(self) -> u64 {
        (self.width as u64) * (self.height as u64)
    }

    /// Clamps the rectangle to fit within `frame_width x frame_height`.
    pub fn clamp_to(self, frame_width: u32, frame_height: u32) -> Option<Self> {
        if self.is_empty() || self.x >= frame_width || self.y >= frame_height {
            return None;
        }
        let max_w = frame_width - self.x;
        let max_h = frame_height - self.y;
        let width = self.width.min(max_w);
        let height = self.height.min(max_h);
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self {
            x: self.x,
            y: self.y,
            width,
            height,
        })
    }
}

/// OS-provided or detector-provided block move hint (matches DXGI `DXGI_OUTDUPL_MOVE_RECT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MoveRect {
    pub src_x: u32,
    pub src_y: u32,
    pub dst_x: u32,
    pub dst_y: u32,
    pub width: u32,
    pub height: u32,
}

impl MoveRect {
    /// Creates a new move rectangle.
    pub const fn new(
        src_x: u32,
        src_y: u32,
        dst_x: u32,
        dst_y: u32,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            src_x,
            src_y,
            dst_x,
            dst_y,
            width,
            height,
        }
    }

    /// Returns `true` when the rectangle covers zero pixels.
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Raw codec parameter sets (without Annex-B start codes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterSets {
    /// HEVC Video Parameter Set (NAL type 32). `None` for H.264.
    pub vps: Option<Vec<u8>>,
    /// Sequence Parameter Set (HEVC NAL type 33 / H.264 NAL type 7).
    pub sps: Vec<u8>,
    /// Picture Parameter Set (HEVC NAL type 34 / H.264 NAL type 8).
    pub pps: Vec<u8>,
}

impl ParameterSets {
    /// Serializes parameter sets into an Annex-B byte buffer prefixed by `00 00 00 01`.
    pub fn to_annex_b(&self) -> Vec<u8> {
        let cap =
            self.vps.as_ref().map_or(0, |v| v.len() + 4) + self.sps.len() + 4 + self.pps.len() + 4;
        let mut out = Vec::with_capacity(cap);
        if let Some(vps) = &self.vps {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(vps);
        }
        if !self.sps.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&self.sps);
        }
        if !self.pps.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&self.pps);
        }
        out
    }
}

/// Configuration for a [`crate::VideoCaptureSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureConfig {
    /// Zero-based display index (`0` = primary display).
    pub display_index: u32,
    /// Optional target output width in pixels (`None` = native display width).
    pub width: Option<u32>,
    /// Optional target output height in pixels (`None` = native display height).
    pub height: Option<u32>,
    /// Target capture frame rate in frames per second.
    pub fps: u32,
    /// Desired surface pixel format.
    pub pixel_format: PixelFormat,
    /// Whether the OS hardware cursor is composited into the captured surface.
    pub show_cursor: bool,
    /// Number of in-flight surfaces buffered between capture callback and consumer.
    pub queue_depth: u32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            display_index: 0,
            width: None,
            height: None,
            fps: 60,
            pixel_format: PixelFormat::Bgra8,
            show_cursor: false,
            queue_depth: 3,
        }
    }
}

impl CaptureConfig {
    /// Validates capture configuration invariants.
    pub fn validate(&self) -> HwResult<()> {
        if self.fps == 0 || self.fps > 480 {
            return Err(HwError::InvalidConfig(format!(
                "fps must be in 1..=480, got {}",
                self.fps
            )));
        }
        if self.queue_depth == 0 || self.queue_depth > 16 {
            return Err(HwError::InvalidConfig(format!(
                "queue_depth must be in 1..=16, got {}",
                self.queue_depth
            )));
        }
        if matches!(self.width, Some(0)) || matches!(self.height, Some(0)) {
            return Err(HwError::InvalidConfig(
                "capture width and height must be non-zero when specified".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Configuration for a [`crate::HardwareVideoEncoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub codec: VideoCodec,
    pub slice_count: u8,
    pub intra_refresh: bool,
    pub low_latency: bool,
    pub max_keyframe_interval: u32,
}

impl EncodeConfig {
    /// Builds a low-latency real-time streaming preset for the requested resolution and codec.
    pub const fn low_latency(width: u32, height: u32, fps: u32, codec: VideoCodec) -> Self {
        Self {
            width,
            height,
            fps,
            bitrate_bps: 12_000_000,
            codec,
            slice_count: 1,
            intra_refresh: false,
            low_latency: true,
            max_keyframe_interval: 120,
        }
    }

    /// Validates encoder parameters before initializing a hardware session.
    pub fn validate(&self) -> HwResult<()> {
        if self.width < 16 || self.height < 16 || self.width > 16_384 || self.height > 16_384 {
            return Err(HwError::InvalidConfig(format!(
                "encoder dimensions must be in 16..=16384, got {}x{}",
                self.width, self.height
            )));
        }
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(HwError::InvalidConfig(format!(
                "encoder dimensions must be even, got {}x{}",
                self.width, self.height
            )));
        }
        if self.fps == 0 || self.fps > 480 {
            return Err(HwError::InvalidConfig(format!(
                "encoder fps must be in 1..=480, got {}",
                self.fps
            )));
        }
        if self.bitrate_bps < 100_000 {
            return Err(HwError::InvalidConfig(format!(
                "encoder bitrate_bps must be >= 100_000, got {}",
                self.bitrate_bps
            )));
        }
        if self.slice_count == 0 {
            return Err(HwError::InvalidConfig(
                "slice_count must be >= 1".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Configuration for a [`crate::HardwareVideoDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeConfig {
    pub codec: VideoCodec,
    pub output_format: PixelFormat,
    pub low_latency: bool,
    pub width: u32,
    pub height: u32,
}

impl DecodeConfig {
    /// Builds a low-latency decoder preset matching the given codec and dimensions.
    pub const fn low_latency(width: u32, height: u32, codec: VideoCodec) -> Self {
        Self {
            codec,
            output_format: PixelFormat::Nv12,
            low_latency: true,
            width,
            height,
        }
    }

    /// Validates decoder configuration parameters.
    pub fn validate(&self) -> HwResult<()> {
        if self.width < 16 || self.height < 16 || self.width > 16_384 || self.height > 16_384 {
            return Err(HwError::InvalidConfig(format!(
                "decoder dimensions must be in 16..=16384, got {}x{}",
                self.width, self.height
            )));
        }
        Ok(())
    }
}

/// Platform-neutral descriptor of a zero-copy GPU or CPU surface backing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSurfaceHandle {
    /// Host-memory CPU buffer (synthetic backend or CPU readback copy).
    CpuBuffer,
    /// macOS `IOSurface`-backed `CVPixelBuffer` (for zero-copy `CAMetalLayer` / `MTLTexture` binding).
    MacOs {
        /// Global `IOSurfaceID` (`IOSurfaceGetID`), or `0` if not backed by an `IOSurface`.
        iosurface_id: u32,
        /// `true` when retained by an active `CVPixelBuffer`.
        has_cv_pixel_buffer: bool,
    },
    /// Windows DXGI / D3D11 shared GPU texture surface.
    WindowsDxgi {
        /// Adapter LUID packed as `(high << 32) | low`.
        adapter_luid: u64,
        /// Shared NT / DXGI resource handle value (`0` if unshared staging surface).
        shared_handle: usize,
    },
}

/// Thread-safe handle to a captured or decoded frame surface.
///
/// Implementations on macOS retain an `IOSurface`-backed `CVPixelBuffer` (allowing zero-copy
/// handoff into `VTCompressionSession` and `CAMetalLayer` / Metal textures). Implementations on
/// Windows wrap a D3D11/DXGI GPU texture. Synthetic/CPU implementations wrap a BGRA8 byte buffer.
pub trait FrameSurface: Send + Sync + fmt::Debug {
    /// Surface width in pixels.
    fn width(&self) -> u32;

    /// Surface height in pixels.
    fn height(&self) -> u32;

    /// Native pixel format of the underlying surface.
    fn pixel_format(&self) -> PixelFormat;

    /// Native zero-copy handle descriptor for renderer / encoder interop.
    fn native_handle(&self) -> NativeSurfaceHandle;

    /// Returns the macOS `IOSurfaceID` when backed by a live `IOSurface`, if available.
    fn iosurface_id(&self) -> Option<u32> {
        match self.native_handle() {
            NativeSurfaceHandle::MacOs { iosurface_id, .. } if iosurface_id != 0 => {
                Some(iosurface_id)
            }
            _ => None,
        }
    }

    /// Returns `true` when backed by GPU / unified zero-copy memory (`IOSurface` / D3D11 texture).
    fn is_zero_copy_gpu(&self) -> bool {
        !matches!(self.native_handle(), NativeSurfaceHandle::CpuBuffer)
    }

    /// Copies the surface pixels into `dst` as tightly-packed BGRA8 (`width * height * 4` bytes),
    /// performing color conversion from NV12/P010 when required.
    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()>;

    /// Convenience helper allocating and returning a tightly-packed BGRA8 frame buffer.
    fn read_bgra(&self) -> HwResult<Vec<u8>> {
        let len = PixelFormat::bgra_byte_len(self.width(), self.height())?;
        let mut buf = vec![0u8; len];
        self.read_bgra_into(&mut buf)?;
        Ok(buf)
    }

    /// Downcast hook enabling zero-copy backend interop (e.g. `MacSurface` -> `VTCompressionSession`).
    fn as_any(&self) -> &dyn Any;
}

/// CPU-backed BGRA8 surface implementing [`FrameSurface`].
#[derive(Clone)]
pub struct CpuFrameSurface {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl fmt::Debug for CpuFrameSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpuFrameSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.bgra.len())
            .finish()
    }
}

impl CpuFrameSurface {
    /// Creates a new CPU-backed BGRA8 surface after verifying exact buffer sizing.
    pub fn from_bgra(width: u32, height: u32, bgra: Vec<u8>) -> HwResult<Self> {
        if width == 0 || height == 0 {
            return Err(HwError::InvalidInput(
                "surface dimensions must be non-zero".to_owned(),
            ));
        }
        let expected = PixelFormat::bgra_byte_len(width, height)?;
        if bgra.len() != expected {
            return Err(HwError::InvalidInput(format!(
                "expected {expected} BGRA bytes for {width}x{height}, got {}",
                bgra.len()
            )));
        }
        Ok(Self {
            width,
            height,
            bgra,
        })
    }

    /// Direct immutable borrow of the packed BGRA8 pixel buffer.
    pub fn bgra_pixels(&self) -> &[u8] {
        &self.bgra
    }
}

impl FrameSurface for CpuFrameSurface {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn pixel_format(&self) -> PixelFormat {
        PixelFormat::Bgra8
    }

    fn native_handle(&self) -> NativeSurfaceHandle {
        NativeSurfaceHandle::CpuBuffer
    }

    fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
        if dst.len() < self.bgra.len() {
            return Err(HwError::InvalidInput(format!(
                "destination buffer too small: need {}, got {}",
                self.bgra.len(),
                dst.len()
            )));
        }
        dst[..self.bgra.len()].copy_from_slice(&self.bgra);
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Single captured desktop frame with OS damage metadata and zero-copy surface handle.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub frame_id: u64,
    pub capture_ts_us: u64,
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    pub dirty_rects: Vec<DirtyRect>,
    pub move_rects: Vec<MoveRect>,
    pub surface: Arc<dyn FrameSurface>,
    pub is_idle: bool,
}

/// Encoded compressed video slice (or full frame when `slice_count == 1`).
#[derive(Debug, Clone)]
pub struct EncodedSlice {
    pub frame_id: u64,
    pub slice_id: u8,
    pub slice_count: u8,
    pub codec: VideoCodec,
    pub format: BitstreamFormat,
    pub is_keyframe: bool,
    pub is_ltr: bool,
    pub capture_ts_us: u64,
    pub encode_done_ts_us: u64,
    pub encode_latency_us: u64,
    pub payload: Vec<u8>,
    pub parameter_sets: Option<ParameterSets>,
}

/// Decoded output frame backed by a zero-copy GPU or CPU surface.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub frame_id: u64,
    pub capture_ts_us: u64,
    pub decode_done_ts_us: u64,
    pub decode_latency_us: u64,
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    pub surface: Arc<dyn FrameSurface>,
}
